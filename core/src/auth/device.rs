//! Device code sign-in, for SSH sessions. Some tenants block it with
//! Conditional Access; browser sign-in is the default elsewhere.

use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{Auth, OAuthError, SignInPrompt, TokenFailure, TokenResponse, snippet};
use crate::{Error, Result};

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

#[derive(Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default = "default_interval")]
    interval: u64,
    #[serde(default)]
    message: String,
}

fn default_interval() -> u64 {
    5
}

pub(super) async fn sign_in<F>(auth: &Auth, on_prompt: &F) -> Result<TokenResponse>
where
    F: Fn(SignInPrompt<'_>) + Send + Sync,
{
    let response = auth
        .http
        .post(&auth.endpoints.device_code)
        .form(&[
            ("client_id", auth.client_id.as_str()),
            ("scope", auth.scopes),
        ])
        .send()
        .await?;
    let status = response.status();
    let body = response.bytes().await?;
    if !status.is_success() {
        return Err(Error::SignIn(
            match serde_json::from_slice::<OAuthError>(&body) {
                Ok(e) => e.summary(),
                Err(_) => format!("device code endpoint returned {status}: {}", snippet(&body)),
            },
        ));
    }
    let code: DeviceCodeResponse =
        serde_json::from_slice(&body).map_err(|source| Error::Decode {
            what: "the device code endpoint".into(),
            source,
        })?;
    let message = if code.message.is_empty() {
        format!(
            "To sign in, open {} and enter the code {}",
            code.verification_uri, code.user_code
        )
    } else {
        code.message.clone()
    };
    on_prompt(SignInPrompt::DeviceCode {
        message: &message,
        user_code: &code.user_code,
        verification_uri: &code.verification_uri,
    });

    let deadline = Instant::now() + Duration::from_secs(code.expires_in);
    let mut interval = Duration::from_secs(code.interval.max(1));
    let form = [
        ("client_id", auth.client_id.as_str()),
        ("grant_type", GRANT_TYPE),
        ("device_code", &code.device_code),
    ];
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now() > deadline {
            return Err(Error::SignIn(
                "the code expired before sign-in finished".into(),
            ));
        }
        match auth.token_request(&form).await {
            Ok(response) => return Ok(response),
            Err(TokenFailure::OAuth(e)) => match e.error.as_str() {
                "authorization_pending" => {}
                "slow_down" => interval += Duration::from_secs(5),
                "authorization_declined" => {
                    return Err(Error::SignIn("sign-in was declined".into()));
                }
                "expired_token" => {
                    return Err(Error::SignIn(
                        "the code expired before sign-in finished".into(),
                    ));
                }
                _ => return Err(Error::SignIn(e.summary())),
            },
            Err(TokenFailure::Other(e)) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::auth::{Auth, Endpoints, SecretStore, SignInMethod, SignInPrompt};
    use crate::test_server::{Reply, TestServer};

    #[tokio::test(start_paused = true)]
    async fn polls_until_approved() {
        let polls = std::sync::atomic::AtomicUsize::new(0);
        let server = TestServer::start(move |req| match req.path.as_str() {
            "/devicecode" => Reply::json(
                200,
                r#"{"user_code":"ABCD-EFGH","device_code":"dc-1","verification_uri":"https://microsoft.com/devicelogin","expires_in":900,"interval":5,"message":"To sign in, use a web browser to open the page https://microsoft.com/devicelogin and enter the code ABCD-EFGH to authenticate."}"#,
            ),
            "/token" => {
                assert!(req.body.contains("device_code=dc-1"));
                match polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => Reply::json(400, r#"{"error":"authorization_pending"}"#),
                    1 => Reply::json(400, r#"{"error":"slow_down"}"#),
                    _ => Reply::json(
                        200,
                        r#"{"token_type":"Bearer","scope":"User.Read","expires_in":3599,"access_token":"at","refresh_token":"rt"}"#,
                    ),
                }
            }
            other => panic!("unexpected {other}"),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretStore::file_only(&dir.path().join("refresh-token"));
        let auth = Auth::new(
            reqwest::Client::new(),
            Endpoints::under(&server.url("")),
            "client-1",
            secrets,
        );

        let shown = Mutex::new(None);
        auth.sign_in(SignInMethod::DeviceCode, |prompt| {
            if let SignInPrompt::DeviceCode { user_code, .. } = prompt {
                *shown.lock().unwrap() = Some(user_code.to_owned());
            }
        })
        .await
        .unwrap();
        assert_eq!(shown.into_inner().unwrap().as_deref(), Some("ABCD-EFGH"));
        assert_eq!(auth.secrets().load().await.unwrap().as_deref(), Some("rt"));
        assert_eq!(auth.access_token().await.unwrap(), "at");
    }

    #[tokio::test(start_paused = true)]
    async fn declined() {
        let server = TestServer::start(|req| match req.path.as_str() {
            "/devicecode" => Reply::json(
                200,
                r#"{"user_code":"X","device_code":"d","verification_uri":"https://microsoft.com/devicelogin","expires_in":900,"interval":1}"#,
            ),
            _ => Reply::json(400, r#"{"error":"authorization_declined"}"#),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretStore::file_only(&dir.path().join("refresh-token"));
        let auth = Auth::new(
            reqwest::Client::new(),
            Endpoints::under(&server.url("")),
            "c",
            secrets,
        );
        let err = auth
            .sign_in(SignInMethod::DeviceCode, |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "sign-in failed: sign-in was declined");
    }

    #[tokio::test]
    async fn blocked_by_conditional_access() {
        let server = TestServer::start(|_| {
            Reply::json(400, r#"{"error":"invalid_request","error_description":"AADSTS53003: Access has been blocked by Conditional Access policies.\r\nTrace ID: x"}"#)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretStore::file_only(&dir.path().join("refresh-token"));
        let auth = Auth::new(
            reqwest::Client::new(),
            Endpoints::under(&server.url("")),
            "c",
            secrets,
        );
        let err = auth
            .sign_in(SignInMethod::DeviceCode, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Conditional Access"), "{err}");
    }
}
