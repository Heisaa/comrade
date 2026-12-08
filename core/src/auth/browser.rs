//! Browser sign-in: authorization code with PKCE and a loopback redirect.
//!
//! comrade listens on `http://localhost:{random port}`; Entra ignores the
//! port for localhost redirect URIs registered under "Mobile and desktop
//! applications".

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::{Error, Result, random};

/// How long to wait for the browser to come back.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn new() -> Self {
        // 32 random bytes are 43 base64url characters, the RFC 7636 minimum.
        let verifier = random::token(32);
        let challenge = challenge_for(&verifier);
        Self {
            verifier,
            challenge,
        }
    }
}

pub(crate) fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The redirect listener. `localhost` may resolve to `::1` or `127.0.0.1`
/// depending on the browser, so listen on both when IPv6 is available.
pub(crate) struct Loopback {
    v4: TcpListener,
    v6: Option<TcpListener>,
    port: u16,
}

impl Loopback {
    pub async fn bind() -> Result<Self> {
        // Find a port free on both families; give up on IPv6 after a few tries.
        for _ in 0..5 {
            let v4 = TcpListener::bind(("127.0.0.1", 0)).await?;
            let port = v4.local_addr()?.port();
            match TcpListener::bind(("::1", port)).await {
                Ok(v6) => {
                    return Ok(Self {
                        v4,
                        v6: Some(v6),
                        port,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
                Err(_) => return Ok(Self { v4, v6: None, port }),
            }
        }
        let v4 = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = v4.local_addr()?.port();
        Ok(Self { v4, v6: None, port })
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    /// Wait for the redirect carrying `state`, answer the browser, and return
    /// the authorization code.
    pub async fn wait_for_code(self, state: &str) -> Result<String> {
        tokio::time::timeout(TIMEOUT, self.accept_loop(state))
            .await
            .map_err(|_| Error::SignIn("timed out waiting for the browser".into()))?
    }

    async fn accept_loop(&self, state: &str) -> Result<String> {
        loop {
            let (mut stream, _) = match &self.v6 {
                Some(v6) => tokio::select! {
                    r = self.v4.accept() => r?,
                    r = v6.accept() => r?,
                },
                None => self.v4.accept().await?,
            };
            let Ok(Ok(head)) =
                tokio::time::timeout(Duration::from_secs(10), read_head(&mut stream)).await
            else {
                continue;
            };
            match parse_callback(&head, state) {
                Callback::Code(code) => {
                    respond(
                        &mut stream,
                        200,
                        "Signed in to comrade. You can close this tab.",
                    )
                    .await;
                    return Ok(code);
                }
                Callback::Error { error, description } => {
                    let first_line = description.lines().next().unwrap_or("").to_owned();
                    respond(
                        &mut stream,
                        200,
                        &format!("Sign-in failed: {error}. {first_line}"),
                    )
                    .await;
                    return Err(Error::SignIn(format!("{error}: {description}")));
                }
                Callback::WrongState => {
                    respond(&mut stream, 400, "Unexpected sign-in response.").await
                }
                Callback::NotOurs => respond(&mut stream, 404, "Not found.").await,
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Callback {
    Code(String),
    Error {
        error: String,
        description: String,
    },
    /// A redirect for some other sign-in attempt, or a forged one.
    WrongState,
    /// `/favicon.ico` and anything else.
    NotOurs,
}

/// Parse `GET /?code=…&state=… HTTP/1.1`.
pub(crate) fn parse_callback(head: &str, expected_state: &str) -> Callback {
    let request_line = head.lines().next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Callback::NotOurs;
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/" {
        return Callback::NotOurs;
    }
    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut description = String::new();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match &*k {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => description = v.into_owned(),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Callback::WrongState;
    }
    match (code, error) {
        (_, Some(error)) => Callback::Error { error, description },
        (Some(code), None) if !code.is_empty() => Callback::Code(code),
        _ => Callback::NotOurs,
    }
}

async fn read_head(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn respond(stream: &mut TcpStream, status: u16, message: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>comrade</title>\
         <body style=\"font-family:sans-serif;margin:3em\"><p>{}</p></body>",
        html_escape(message)
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc7636_test_vector() {
        assert_eq!(
            challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn pkce_verifier_is_valid() {
        let p = Pkce::new();
        assert!((43..=128).contains(&p.verifier.len()));
        assert_eq!(p.challenge, challenge_for(&p.verifier));
    }

    #[test]
    fn parses_code() {
        let head = "GET /?code=0.AXo-abc%2Bdef&state=s123&session_state=x HTTP/1.1\r\nHost: localhost:5000\r\n\r\n";
        assert_eq!(
            parse_callback(head, "s123"),
            Callback::Code("0.AXo-abc+def".into())
        );
    }

    #[test]
    fn parses_error() {
        let head = "GET /?error=access_denied&error_description=AADSTS65004%3A+User+declined+to+consent.&state=s123 HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_callback(head, "s123"),
            Callback::Error {
                error: "access_denied".into(),
                description: "AADSTS65004: User declined to consent.".into()
            }
        );
    }

    #[test]
    fn ignores_other_requests() {
        assert_eq!(
            parse_callback("GET /favicon.ico HTTP/1.1\r\n\r\n", "s"),
            Callback::NotOurs
        );
        assert_eq!(
            parse_callback("POST /?code=x&state=s HTTP/1.1\r\n\r\n", "s"),
            Callback::NotOurs
        );
        assert_eq!(parse_callback("", "s"), Callback::NotOurs);
        assert_eq!(
            parse_callback("GET /?code=x&state=other HTTP/1.1\r\n\r\n", "s"),
            Callback::WrongState
        );
        assert_eq!(
            parse_callback("GET /?code=x HTTP/1.1\r\n\r\n", "s"),
            Callback::WrongState
        );
    }

    #[tokio::test]
    async fn loopback_round_trip() {
        let lb = Loopback::bind().await.unwrap();
        let port = lb.port;
        assert_eq!(lb.redirect_uri(), format!("http://localhost:{port}"));
        let browser = tokio::spawn(async move {
            // A favicon request first, as browsers do.
            for target in ["/favicon.ico", "/?code=abc&state=st"] {
                let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                s.write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                let mut out = String::new();
                s.read_to_string(&mut out).await.unwrap();
                if target.starts_with("/?") {
                    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
                    assert!(out.contains("Signed in"));
                } else {
                    assert!(out.starts_with("HTTP/1.1 404"), "{out}");
                }
            }
        });
        assert_eq!(lb.wait_for_code("st").await.unwrap(), "abc");
        browser.await.unwrap();
    }
}
