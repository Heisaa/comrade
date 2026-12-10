//! Sign-in and tokens.
//!
//! - Browser sign-in (authorization code + PKCE) is the default; device code
//!   is for SSH sessions and machines without a display.
//! - The access token stays in memory and is renewed five minutes before it
//!   expires. Entra rotates the refresh token on every renewal, and each new
//!   one is saved before the access token is used.
//! - Renewals are serialized, so two callers never spend the same refresh
//!   token.

mod browser;
mod device;
pub mod secrets;

use std::time::{Duration, Instant};

use serde::Deserialize;

pub use secrets::SecretStore;

use crate::{Error, Result, random};

/// Delegated Graph scopes. Bare names mean Microsoft Graph.
pub const SCOPES: &str = "offline_access User.Read Chat.ReadWrite ChatMessage.Send User.ReadBasic.All Presence.ReadWrite";

/// [`SCOPES`] without setting your presence (`presence = false`), and what
/// a sign-in from before comrade set it was granted.
pub const BASE_SCOPES: &str =
    "offline_access User.Read Chat.ReadWrite ChatMessage.Send User.ReadBasic.All";

/// Showing you as Available and setting your status.
pub const PRESENCE_SCOPE: &str = "Presence.ReadWrite";

/// Renew the access token this long before it expires.
const REFRESH_MARGIN: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct Endpoints {
    pub authorize: String,
    pub token: String,
    pub device_code: String,
}

impl Endpoints {
    pub fn entra(tenant_id: &str) -> Self {
        Self::under(&format!(
            "https://login.microsoftonline.com/{tenant_id}/oauth2/v2.0"
        ))
    }

    /// `{base}/authorize`, `{base}/token`, `{base}/devicecode`.
    pub fn under(base: &str) -> Self {
        Self {
            authorize: format!("{base}/authorize"),
            token: format!("{base}/token"),
            device_code: format!("{base}/devicecode"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInMethod {
    Browser,
    DeviceCode,
}

impl SignInMethod {
    /// Device code over SSH or without a graphical session; the browser
    /// otherwise.
    pub fn for_this_session() -> Self {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        if set("SSH_CONNECTION") || set("SSH_TTY") || !(set("DISPLAY") || set("WAYLAND_DISPLAY")) {
            SignInMethod::DeviceCode
        } else {
            SignInMethod::Browser
        }
    }
}

/// What the UI should show during sign-in.
#[derive(Debug)]
pub enum SignInPrompt<'a> {
    /// The sign-in page, and whether a browser was opened at it.
    Browser { url: &'a str, opened: bool },
    /// Entra's instructions, such as "To sign in, use a web browser to open
    /// the page https://microsoft.com/devicelogin and enter the code …".
    DeviceCode {
        message: &'a str,
        user_code: &'a str,
        verification_uri: &'a str,
    },
}

pub struct Auth {
    http: reqwest::Client,
    endpoints: Endpoints,
    client_id: String,
    /// What a sign-in asks for: [`SCOPES`] or [`BASE_SCOPES`].
    scopes: &'static str,
    /// The stored sign-in wasn't granted all of `scopes`, so renewals ask
    /// for [`BASE_SCOPES`] until you sign in again.
    base_only: std::sync::atomic::AtomicBool,
    secrets: SecretStore,
    cached: tokio::sync::Mutex<Option<AccessToken>>,
    granted_scopes: std::sync::Mutex<Option<String>>,
}

struct AccessToken {
    secret: String,
    expires_at: Instant,
}

/// Successful token response. No `Debug`, so it can't end up in a log.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    scope: String,
}

/// OAuth error response, e.g. `invalid_grant` with an AADSTS description.
#[derive(Debug, Deserialize)]
struct OAuthError {
    error: String,
    #[serde(default)]
    error_description: String,
    suberror: Option<String>,
}

impl OAuthError {
    /// The first line of the description; Entra appends trace and
    /// correlation IDs on later lines.
    fn summary(&self) -> String {
        let first = self.error_description.lines().next().unwrap_or("");
        // Sometimes the IDs share the first line instead.
        let first = first.split(" Trace ID:").next().unwrap_or("").trim();
        if first.is_empty() {
            self.error.clone()
        } else {
            format!("{}: {first}", self.error)
        }
    }

    /// A renewal asked for a permission you haven't consented to yet.
    fn lacks_consent(&self) -> bool {
        self.error == "consent_required"
            || self.suberror.as_deref() == Some("consent_required")
            || self.error_description.contains("AADSTS65001")
    }

    /// Errors that only a new interactive sign-in fixes.
    fn needs_sign_in(&self) -> bool {
        matches!(
            self.error.as_str(),
            "invalid_grant" | "interaction_required" | "login_required" | "consent_required"
        )
    }
}

enum TokenFailure {
    OAuth(OAuthError),
    Other(Error),
}

impl Auth {
    pub fn new(
        http: reqwest::Client,
        endpoints: Endpoints,
        client_id: &str,
        secrets: SecretStore,
    ) -> Self {
        Self {
            http,
            endpoints,
            client_id: client_id.to_owned(),
            scopes: SCOPES,
            base_only: std::sync::atomic::AtomicBool::new(false),
            secrets,
            cached: tokio::sync::Mutex::new(None),
            granted_scopes: std::sync::Mutex::new(None),
        }
    }

    /// Ask for [`PRESENCE_SCOPE`] too (the default), or not
    /// (`presence = false` in the config).
    pub fn with_presence(mut self, presence: bool) -> Self {
        self.scopes = if presence { SCOPES } else { BASE_SCOPES };
        self
    }

    /// The scopes a sign-in asks for.
    pub fn scopes(&self) -> &'static str {
        self.scopes
    }

    /// The app registration's Application (client) ID.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Whether the last token response granted `scope`; `None` before the
    /// first one.
    pub fn has_scope(&self, scope: &str) -> Option<bool> {
        let granted = self.granted_scopes()?;
        Some(granted.split_whitespace().any(|s| {
            s.rsplit('/')
                .next()
                .unwrap_or(s)
                .eq_ignore_ascii_case(scope)
        }))
    }

    pub fn secrets(&self) -> &SecretStore {
        &self.secrets
    }

    /// Whether a refresh token is stored. It may still turn out to be
    /// expired or revoked.
    pub async fn has_stored_sign_in(&self) -> Result<bool> {
        Ok(self.secrets.load().await?.is_some())
    }

    /// The scopes Entra granted in the last token response, space-separated.
    pub fn granted_scopes(&self) -> Option<String> {
        self.granted_scopes.lock().expect("poisoned").clone()
    }

    /// Run an interactive sign-in and store the refresh token.
    pub async fn sign_in<F>(&self, method: SignInMethod, on_prompt: F) -> Result<()>
    where
        F: Fn(SignInPrompt<'_>) + Send + Sync,
    {
        let response = match method {
            SignInMethod::Browser => self.sign_in_browser(&on_prompt).await?,
            SignInMethod::DeviceCode => device::sign_in(self, &on_prompt).await?,
        };
        let mut cached = self.cached.lock().await;
        self.accept(&mut cached, response).await?;
        // You were asked for every scope this time.
        self.base_only
            .store(false, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    async fn sign_in_browser<F>(&self, on_prompt: &F) -> Result<TokenResponse>
    where
        F: Fn(SignInPrompt<'_>) + Send + Sync,
    {
        let pkce = browser::Pkce::new();
        let state = random::token(16);
        let loopback = browser::Loopback::bind().await?;
        let redirect_uri = loopback.redirect_uri();
        let url = url::Url::parse_with_params(
            &self.endpoints.authorize,
            [
                ("client_id", self.client_id.as_str()),
                ("response_type", "code"),
                ("redirect_uri", &redirect_uri),
                ("response_mode", "query"),
                ("scope", self.scopes),
                ("state", &state),
                ("code_challenge", &pkce.challenge),
                ("code_challenge_method", "S256"),
            ],
        )
        .map_err(|e| Error::Config(format!("bad authorize endpoint: {e}")))?;
        let url = url.to_string();
        let opened = webbrowser::open(&url).is_ok();
        on_prompt(SignInPrompt::Browser { url: &url, opened });

        let code = loopback.wait_for_code(&state).await?;
        let form = [
            ("client_id", self.client_id.as_str()),
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect_uri),
            ("code_verifier", &pkce.verifier),
            ("scope", self.scopes),
        ];
        match self.token_request(&form).await {
            Ok(response) => Ok(response),
            Err(TokenFailure::OAuth(e)) => Err(Error::SignIn(e.summary())),
            Err(TokenFailure::Other(e)) => Err(e),
        }
    }

    /// A valid access token, renewed first if it expires within five
    /// minutes.
    pub async fn access_token(&self) -> Result<String> {
        let mut cached = self.cached.lock().await;
        if let Some(token) = cached.as_ref()
            && token.expires_at > Instant::now() + REFRESH_MARGIN
        {
            return Ok(token.secret.clone());
        }
        let refresh_token = self
            .secrets
            .load()
            .await?
            .ok_or_else(|| Error::AuthRequired("not signed in".into()))?;
        use std::sync::atomic::Ordering;
        let renew = |scopes| {
            let form = [
                ("client_id", self.client_id.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
                ("scope", scopes),
            ];
            async move { self.token_request(&form).await }
        };
        let base_only = self.base_only.load(Ordering::Relaxed);
        let mut result = renew(if base_only { BASE_SCOPES } else { self.scopes }).await;
        // Signed in before comrade asked for a new permission: renew what
        // was granted, and leave the new one for the next sign-in.
        if let Err(TokenFailure::OAuth(e)) = &result
            && e.lacks_consent()
            && !base_only
            && self.scopes != BASE_SCOPES
        {
            tracing::info!(
                "the stored sign-in lacks a newer permission; renewing without it: {}",
                e.summary()
            );
            self.base_only.store(true, Ordering::Relaxed);
            result = renew(BASE_SCOPES).await;
        }
        match result {
            Ok(response) => self.accept(&mut cached, response).await,
            Err(TokenFailure::OAuth(e)) if e.needs_sign_in() => {
                tracing::warn!(error = %e.summary(), "refresh token rejected");
                Err(Error::AuthRequired(e.summary()))
            }
            Err(TokenFailure::OAuth(e)) => Err(Error::SignIn(e.summary())),
            Err(TokenFailure::Other(e)) => Err(e),
        }
    }

    /// Drop `token` after Graph answered 401, so the next call renews it.
    /// A no-op if another caller has renewed it already.
    pub async fn invalidate(&self, token: &str) {
        let mut cached = self.cached.lock().await;
        if cached.as_ref().is_some_and(|t| t.secret == token) {
            *cached = None;
        }
    }

    /// Forget the tokens on this machine. Entra has no revocation endpoint
    /// for public clients; the refresh token simply goes unused.
    pub async fn sign_out(&self) -> Result<()> {
        *self.cached.lock().await = None;
        self.secrets.delete().await
    }

    /// Save the rotated refresh token, then cache the access token.
    async fn accept(
        &self,
        cached: &mut Option<AccessToken>,
        response: TokenResponse,
    ) -> Result<String> {
        match &response.refresh_token {
            Some(refresh_token) => self.secrets.save(refresh_token).await?,
            None => {
                tracing::warn!("token response had no refresh token; is offline_access granted?")
            }
        }
        *self.granted_scopes.lock().expect("poisoned") = Some(response.scope);
        *cached = Some(AccessToken {
            secret: response.access_token.clone(),
            expires_at: Instant::now() + Duration::from_secs(response.expires_in),
        });
        Ok(response.access_token)
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<TokenResponse, TokenFailure> {
        let response = self
            .http
            .post(&self.endpoints.token)
            .form(form)
            .send()
            .await
            .map_err(|e| TokenFailure::Other(e.into()))?;
        parse_token_response(response).await
    }
}

async fn parse_token_response(response: reqwest::Response) -> Result<TokenResponse, TokenFailure> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|e| TokenFailure::Other(e.into()))?;
    if status.is_success() {
        return serde_json::from_slice(&body).map_err(|source| {
            TokenFailure::Other(Error::Decode {
                what: "the token endpoint".into(),
                source,
            })
        });
    }
    match serde_json::from_slice::<OAuthError>(&body) {
        Ok(e) => Err(TokenFailure::OAuth(e)),
        Err(_) => Err(TokenFailure::Other(Error::SignIn(format!(
            "token endpoint returned {status}: {}",
            snippet(&body)
        )))),
    }
}

/// What to do about a sign-in or Graph error, for the errors a new setup
/// is likely to hit.
pub fn hint(err: &Error) -> Option<&'static str> {
    let text = err.to_string();
    let has = |code: &str| text.contains(code);
    if has("AADSTS7000218") {
        Some(
            "In the app registration, open Authentication and turn on \"Allow public client flows\".",
        )
    } else if has("AADSTS50011") {
        Some(
            "In the app registration, open Authentication and add the \"Mobile and desktop applications\" platform with redirect URI http://localhost.",
        )
    } else if has("AADSTS65001") || has("AADSTS90094") || has("AADSTS90008") {
        Some(
            "The tenant needs an admin to grant consent for comrade's permissions. Ask IT to grant admin consent on the app registration's API permissions page.",
        )
    } else if has("AADSTS700016") || has("AADSTS90002") {
        Some(
            "Entra doesn't know this app in this tenant. Check the client and tenant IDs; `comrade init` changes them.",
        )
    } else if has("AADSTS50020") {
        Some(
            "This account isn't in the app's tenant. Sign in with your work account, or check tenant_id.",
        )
    } else if has("AADSTS53003") || has("AADSTS53000") || has("AADSTS53001") {
        Some(
            "Conditional Access blocked this sign-in. Try the other method (--device-code, or a browser on this machine), or ask IT which devices are allowed.",
        )
    } else if has("AADSTS50173") || has("AADSTS700082") || has("AADSTS70043") {
        Some("The stored sign-in expired. Run `comrade login`.")
    } else if matches!(err, Error::AuthRequired(_)) {
        Some("Run `comrade login`.")
    } else if matches!(err, Error::Graph { status: 403, .. }) {
        Some(
            "Graph refused the call. Check that the app has the delegated permissions in docs/PLAN.md and that consent was granted.",
        )
    } else {
        None
    }
}

/// The start of a response body, for error messages.
pub(crate) fn snippet(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    match text.char_indices().nth(200) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer};

    fn token_json(access: &str, refresh: &str) -> String {
        format!(
            r#"{{"token_type":"Bearer","scope":"Chat.ReadWrite User.Read","expires_in":3599,"ext_expires_in":3599,"access_token":"{access}","refresh_token":"{refresh}"}}"#
        )
    }

    async fn auth_with(server: &TestServer, dir: &tempfile::TempDir) -> Auth {
        let secrets = SecretStore::file_only(&dir.path().join("refresh-token"));
        Auth::new(
            reqwest::Client::new(),
            Endpoints::under(&server.url("")),
            "client-1",
            secrets,
        )
    }

    #[tokio::test]
    async fn not_signed_in() {
        let server = TestServer::start(|_| Reply::status(500)).await;
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_with(&server, &dir).await;
        assert!(!auth.has_stored_sign_in().await.unwrap());
        assert!(matches!(
            auth.access_token().await,
            Err(Error::AuthRequired(_))
        ));
        assert_eq!(server.requests().len(), 0);
    }

    #[tokio::test]
    async fn refresh_saves_rotated_token_and_caches_access_token() {
        let server = TestServer::start(|req| {
            assert_eq!(req.path, "/token");
            Reply::json(200, &token_json("at-2", "rt-2"))
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_with(&server, &dir).await;
        auth.secrets().save("rt-1").await.unwrap();

        assert_eq!(auth.access_token().await.unwrap(), "at-2");
        assert_eq!(auth.access_token().await.unwrap(), "at-2", "cached");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        let form: Vec<(String, String)> = url::form_urlencoded::parse(requests[0].body.as_bytes())
            .into_owned()
            .collect();
        assert!(form.contains(&("grant_type".into(), "refresh_token".into())));
        assert!(form.contains(&("refresh_token".into(), "rt-1".into())));
        assert!(form.contains(&("client_id".into(), "client-1".into())));
        assert!(
            form.iter()
                .any(|(k, v)| k == "scope" && v.contains("offline_access"))
        );

        // The rotated token is what a restarted comrade finds.
        let restarted = auth_with(&server, &dir).await;
        assert_eq!(
            restarted.secrets().load().await.unwrap().as_deref(),
            Some("rt-2")
        );
        assert_eq!(
            auth.granted_scopes().as_deref(),
            Some("Chat.ReadWrite User.Read")
        );
    }

    #[tokio::test]
    async fn renews_without_a_newer_permission_until_you_sign_in_again() {
        let server = TestServer::start(|req| {
            let form: Vec<(String, String)> = url::form_urlencoded::parse(req.body.as_bytes())
                .into_owned()
                .collect();
            let scope = &form.iter().find(|(k, _)| k == "scope").unwrap().1;
            if scope.contains(PRESENCE_SCOPE) {
                Reply::json(
                    400,
                    r#"{"error":"invalid_grant","error_description":"AADSTS65001: The user or administrator has not consented to use the application with ID 'x'. Trace ID: 1","suberror":"consent_required"}"#,
                )
            } else {
                Reply::json(200, &token_json("at", "rt-2"))
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_with(&server, &dir).await;
        auth.secrets().save("rt-1").await.unwrap();
        assert_eq!(auth.access_token().await.unwrap(), "at");
        assert_eq!(auth.has_scope(PRESENCE_SCOPE), Some(false));
        assert_eq!(auth.has_scope("chat.readwrite"), Some(true));
        // The next renewal doesn't try the new permission again.
        auth.invalidate("at").await;
        auth.access_token().await.unwrap();
        assert_eq!(server.requests().len(), 3);

        // Without presence, it's never asked for.
        let server = TestServer::start(|req| {
            assert!(!req.body.contains("Presence"), "{}", req.body);
            Reply::json(200, &token_json("at", "rt-3"))
        })
        .await;
        let auth = auth_with(&server, &dir).await.with_presence(false);
        assert_eq!(auth.scopes(), BASE_SCOPES);
        auth.access_token().await.unwrap();
    }

    #[tokio::test]
    async fn invalidate_forces_a_refresh() {
        let n = std::sync::atomic::AtomicUsize::new(0);
        let server = TestServer::start(move |_| {
            let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Reply::json(200, &token_json(&format!("at-{i}"), &format!("rt-{i}")))
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_with(&server, &dir).await;
        auth.secrets().save("rt-start").await.unwrap();

        let first = auth.access_token().await.unwrap();
        auth.invalidate("some-other-token").await;
        assert_eq!(auth.access_token().await.unwrap(), first);
        auth.invalidate(&first).await;
        assert_ne!(auth.access_token().await.unwrap(), first);
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn concurrent_callers_refresh_once() {
        let server = TestServer::start(|_| Reply::json(200, &token_json("at", "rt-new"))).await;
        let dir = tempfile::tempdir().unwrap();
        let auth = std::sync::Arc::new(auth_with(&server, &dir).await);
        auth.secrets().save("rt-old").await.unwrap();
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let auth = auth.clone();
                tokio::spawn(async move { auth.access_token().await.unwrap() })
            })
            .collect();
        for t in tasks {
            assert_eq!(t.await.unwrap(), "at");
        }
        assert_eq!(
            server.requests().len(),
            1,
            "the refresh token was spent once"
        );
    }

    #[tokio::test]
    async fn rejected_refresh_token_means_sign_in() {
        let server = TestServer::start(|_| {
            Reply::json(
                400,
                r#"{"error":"invalid_grant","error_description":"AADSTS700082: The refresh token has expired due to inactivity.\r\nTrace ID: x\r\nCorrelation ID: y","error_codes":[700082]}"#,
            )
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_with(&server, &dir).await;
        auth.secrets().save("rt-old").await.unwrap();
        match auth.access_token().await {
            Err(Error::AuthRequired(why)) => {
                assert_eq!(
                    why,
                    "invalid_grant: AADSTS700082: The refresh token has expired due to inactivity."
                )
            }
            other => panic!("{:?}", other.map(|_| "token")),
        }
    }

    #[tokio::test]
    async fn other_oauth_errors_are_not_sign_in_prompts() {
        let server = TestServer::start(|_| {
            Reply::json(400, r#"{"error":"invalid_client","error_description":"AADSTS7000218: The request body must contain client_assertion or client_secret."}"#)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_with(&server, &dir).await;
        auth.secrets().save("rt").await.unwrap();
        let err = auth.access_token().await.err().unwrap();
        assert!(
            matches!(err, Error::SignIn(ref m) if m.contains("AADSTS7000218")),
            "{err}"
        );
    }

    #[test]
    fn summary_drops_trace_ids() {
        let e = OAuthError {
            error: "unauthorized_client".into(),
            error_description: "AADSTS700016: Application with identifier 'x' was not found. Trace ID: 2e5c Correlation ID: e8b7 Timestamp: 2026-12-08 09:53:33Z".into(),
            suberror: None,
        };
        assert_eq!(
            e.summary(),
            "unauthorized_client: AADSTS700016: Application with identifier 'x' was not found."
        );
    }

    #[test]
    fn hints_for_common_setup_errors() {
        let e = Error::SignIn(
            "invalid_client: AADSTS7000218: The request body must contain client_assertion".into(),
        );
        assert!(hint(&e).unwrap().contains("Allow public client flows"));
        let e = Error::SignIn(
            "invalid_request: AADSTS50011: The redirect URI 'http://localhost:4123' does not match"
                .into(),
        );
        assert!(hint(&e).unwrap().contains("http://localhost"));
        assert!(
            hint(&Error::AuthRequired("not signed in".into()))
                .unwrap()
                .contains("comrade login")
        );
        assert!(hint(&Error::StoreClosed).is_none());
    }

    #[test]
    fn snippet_truncates() {
        assert_eq!(snippet(b"  short  "), "short");
        assert_eq!(snippet("é".repeat(300).as_bytes()).chars().count(), 201);
    }
}
