//! Google Nest Partner Connections OAuth 2.0 flow and ephemeral `127.0.0.1` callback server.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use rand::TryRng;
use rand::rngs::SysRng;
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use url::Url;

/// Google SDM OAuth scope.
pub const SDM_OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/sdm.service";
/// Base URL for Google Nest Partner Connections Manager.
pub const PARTNER_CONNECTIONS_BASE: &str = "https://nestservices.google.com/partnerconnections";

/// Google's ordinary OAuth 2.0 sign-in page.
pub const GOOGLE_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";

/// Errors returned during OAuth setup, callback listening, or token exchange.
#[derive(Debug, Clone, Error)]
pub enum OAuthError {
    #[error("Sign-in cancelled")]
    Cancelled,

    #[error("Failed to bind local OAuth callback server on 127.0.0.1:{port}: {reason}")]
    BindFailed { port: u16, reason: String },

    #[error("Google sign-in returned an error: {0}")]
    ProviderError(String),

    #[error("Failed to build Partner Connections URL: {0}")]
    InvalidUrl(String),

    #[error("Token exchange failed: {0}")]
    TokenExchangeFailed(String),

    #[error("Entropy source unavailable: {0}")]
    EntropyFailed(String),
}

/// Redacted OAuth token bundle returned from `POST /token`.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthTokenBundle {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for OAuthTokenBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthTokenBundle")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Generate a cryptographically random 32-byte URL-safe CSRF `state` nonce.
pub fn generate_csrf_state() -> Result<String, OAuthError> {
    let mut bytes = [0u8; 32];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| OAuthError::EntropyFailed(e.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Build the official Google Nest Partner Connections Manager authorization URL, where the user
/// also picks which thermostats to share.
pub fn build_authorization_url(
    project_id: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
) -> Result<String, OAuthError> {
    let project_id = project_id.trim();
    if project_id.is_empty() {
        return Err(OAuthError::InvalidUrl("Project ID is required".to_string()));
    }
    let base = format!("{PARTNER_CONNECTIONS_BASE}/{project_id}/auth");
    consent_url(&base, client_id, redirect_uri, state)
}

/// Build Google's ordinary sign-in URL, for someone who has already picked their thermostats.
pub fn build_renewal_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
) -> Result<String, OAuthError> {
    consent_url(GOOGLE_AUTH_ENDPOINT, client_id, redirect_uri, state)
}

fn consent_url(
    base: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
) -> Result<String, OAuthError> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        return Err(OAuthError::InvalidUrl(
            "OAuth Client ID is required".to_string(),
        ));
    }
    let mut url = Url::parse(base).map_err(|e| OAuthError::InvalidUrl(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("scope", SDM_OAUTH_SCOPE)
        .append_pair("state", state);

    Ok(url.into())
}

/// Bind an ephemeral localhost-only TCP listener strictly on `127.0.0.1:<port>` (never `0.0.0.0`).
pub async fn bind_callback_listener(port: u16) -> Result<(TcpListener, SocketAddr), OAuthError> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| OAuthError::BindFailed {
            port,
            reason: e.to_string(),
        })?;
    let bound = listener.local_addr().map_err(|e| OAuthError::BindFailed {
        port,
        reason: e.to_string(),
    })?;
    info!("Bound ephemeral OAuth callback server on http://{bound}/callback");
    Ok((listener, bound))
}

/// Wait on a bound `127.0.0.1` listener for the Google OAuth `/callback`, shutting down
/// immediately on completion or when `cancel` is triggered.
pub async fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_state: String,
    cancel: CancellationToken,
) -> Result<String, OAuthError> {
    let result = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                debug!("OAuth callback listener cancelled; closing socket");
                break Err(OAuthError::Cancelled);
            }
            accept_res = listener.accept() => {
                let (stream, peer) = match accept_res {
                    Ok(conn) => conn,
                    Err(e) => {
                        warn!("OAuth listener accept error: {e}");
                        continue;
                    }
                };
                debug!("OAuth callback connection from {peer}");
                match handle_callback_connection(stream, &expected_state).await {
                    ConnectionOutcome::Authorized(code) => break Ok(code),
                    ConnectionOutcome::ProviderError(msg) => break Err(OAuthError::ProviderError(msg)),
                    ConnectionOutcome::IgnoredOrRejected => continue,
                }
            }
        }
    };

    // Explicitly drop the TcpListener so the local port is released immediately.
    drop(listener);
    debug!("Ephemeral OAuth callback listener shut down");
    result
}

/// Exchange an OAuth authorization code for `access_token` + `refresh_token`.
pub async fn exchange_auth_code(
    token_endpoint: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
) -> Result<OAuthTokenBundle, OAuthError> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent(concat!("omarchy-thermostat/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| OAuthError::TokenExchangeFailed(e.to_string()))?;

    let form = [
        ("client_id", client_id.trim()),
        ("client_secret", client_secret.trim()),
        ("code", code.trim()),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect_uri),
    ];

    let resp = http
        .post(token_endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|e| OAuthError::TokenExchangeFailed(format!("Network error: {e}")))?;

    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| OAuthError::TokenExchangeFailed(e.to_string()))?;

    if !status.is_success() {
        let msg = serde_json::from_str::<OAuthTokenError>(&body)
            .map(|e| {
                e.error_description
                    .map(|d| format!("{}: {d}", e.error))
                    .unwrap_or(e.error)
            })
            .unwrap_or_else(|_| format!("HTTP {}", status.as_u16()));
        return Err(OAuthError::TokenExchangeFailed(msg));
    }

    let parsed: TokenExchangeResponse = serde_json::from_str(&body)
        .map_err(|e| OAuthError::TokenExchangeFailed(format!("Invalid token JSON: {e}")))?;

    let expires_at = Utc::now() + Duration::seconds(parsed.expires_in.max(60));
    Ok(OAuthTokenBundle {
        access_token: parsed.access_token,
        refresh_token: parsed.refresh_token,
        expires_at,
    })
}

enum ConnectionOutcome {
    Authorized(String),
    ProviderError(String),
    IgnoredOrRejected,
}

async fn handle_callback_connection(
    mut stream: TcpStream,
    expected_state: &str,
) -> ConnectionOutcome {
    let mut buf = vec![0u8; 8192];
    let n = match tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
        .await
    {
        Ok(Ok(n)) if n > 0 => n,
        _ => return ConnectionOutcome::IgnoredOrRejected,
    };

    let req_text = String::from_utf8_lossy(&buf[..n]);
    let first_line = req_text.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");

    if method != "GET" {
        let _ = write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            &render_status_page(
                "Method Not Allowed",
                "Only GET callbacks are accepted.",
                false,
            ),
        )
        .await;
        return ConnectionOutcome::IgnoredOrRejected;
    }

    let parsed_url = match Url::parse(&format!("http://127.0.0.1{raw_target}")) {
        Ok(u) => u,
        Err(_) => {
            let _ = write_http_response(
                &mut stream,
                "400 Bad Request",
                &render_status_page("Invalid Request", "Malformed callback URL.", false),
            )
            .await;
            return ConnectionOutcome::IgnoredOrRejected;
        }
    };

    if parsed_url.path() != "/callback" {
        let _ = write_http_response(
            &mut stream,
            "404 Not Found",
            &render_status_page("Not Found", "Waiting for Google OAuth callback.", false),
        )
        .await;
        return ConnectionOutcome::IgnoredOrRejected;
    }

    let params: HashMap<String, String> = parsed_url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if let Some(err_code) = params.get("error") {
        let detail = params
            .get("error_description")
            .cloned()
            .unwrap_or_else(|| err_code.clone());
        let _ = write_http_response(
            &mut stream,
            "400 Bad Request",
            &render_status_page(
                "Authorization Declined",
                "Google did not grant access. Run the sign-in again to retry.",
                false,
            ),
        )
        .await;
        return ConnectionOutcome::ProviderError(detail);
    }

    let received_state = params.get("state").map(String::as_str).unwrap_or("");
    if !constant_time_eq(received_state.as_bytes(), expected_state.as_bytes()) {
        warn!("Rejected OAuth callback with mismatched CSRF state");
        let _ = write_http_response(
            &mut stream,
            "400 Bad Request",
            &render_status_page(
                "Invalid Security State",
                "The OAuth state token did not match this sign-in session. Please sign in again.",
                false,
            ),
        )
        .await;
        return ConnectionOutcome::IgnoredOrRejected;
    }

    let Some(code) = params
        .get("code")
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
    else {
        let _ = write_http_response(
            &mut stream,
            "400 Bad Request",
            &render_status_page(
                "Missing Authorization Code",
                "No authorization code was returned by Google. Please sign in again.",
                false,
            ),
        )
        .await;
        return ConnectionOutcome::IgnoredOrRejected;
    };

    let _ = write_http_response(
        &mut stream,
        "200 OK",
        &render_status_page(
            "Connected to your Nest",
            "Signed in. You can close this browser tab.",
            true,
        ),
    )
    .await;

    ConnectionOutcome::Authorized(code.to_string())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    html_body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\
         \r\n\
         {html_body}",
        html_body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn render_status_page(title: &str, message: &str, success: bool) -> String {
    let accent = if success { "#4CC36B" } else { "#E86A28" };
    let badge = if success { "✓" } else { "!" };
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>{title}</title>
<style>
  body {{
    margin: 0;
    min-height: 100vh;
    display: grid;
    place-items: center;
    background: #0E1014;
    color: #F4F6FA;
    font-family: -apple-system, BlinkMacSystemFont, "Inter", "Segoe UI", sans-serif;
  }}
  .card {{
    max-width: 420px;
    padding: 36px 32px;
    background: #161A22;
    border: 1px solid #252B36;
    border-radius: 20px;
    text-align: center;
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.55);
  }}
  .icon {{
    width: 56px;
    height: 56px;
    margin: 0 auto 20px;
    border-radius: 50%;
    background: rgba(255, 255, 255, 0.05);
    border: 2px solid {accent};
    color: {accent};
    font-size: 28px;
    font-weight: 700;
    line-height: 52px;
  }}
  h1 {{ margin: 0 0 12px; font-size: 22px; font-weight: 600; }}
  p {{ margin: 0; color: #8E98A8; font-size: 15px; line-height: 1.5; }}
</style>
</head>
<body>
  <div class="card">
    <div class="icon">{badge}</div>
    <h1>{title}</h1>
    <p>{message}</p>
  </div>
</body>
</html>"#
    )
}

#[derive(Deserialize)]
struct TokenExchangeResponse {
    access_token: String,
    expires_in: i64,
    #[serde(default)]
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct OAuthTokenError {
    error: String,
    error_description: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_url_contains_all_required_partner_connection_params() {
        let state = generate_csrf_state().unwrap();
        assert!(state.len() >= 40);

        let url_str = build_authorization_url(
            "proj-uuid-123",
            "client-id.apps.googleusercontent.com",
            "http://127.0.0.1:8484/callback",
            &state,
        )
        .unwrap();

        let parsed = Url::parse(&url_str).unwrap();
        assert_eq!(parsed.host_str(), Some("nestservices.google.com"));
        assert_eq!(parsed.path(), "/partnerconnections/proj-uuid-123/auth");

        let query: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            query.get("redirect_uri").map(String::as_str),
            Some("http://127.0.0.1:8484/callback")
        );
        assert_eq!(
            query.get("access_type").map(String::as_str),
            Some("offline")
        );
        assert_eq!(query.get("prompt").map(String::as_str), Some("consent"));
        assert_eq!(
            query.get("client_id").map(String::as_str),
            Some("client-id.apps.googleusercontent.com")
        );
        assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            query.get("scope").map(String::as_str),
            Some(SDM_OAUTH_SCOPE)
        );
        assert_eq!(query.get("state").map(String::as_str), Some(state.as_str()));
    }

    #[tokio::test]
    async fn oauth_callback_rejects_bad_state_accepts_valid_and_closes_port() {
        let (listener, addr) = bind_callback_listener(0).await.unwrap();
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        let expected_state = generate_csrf_state().unwrap();
        let cancel = CancellationToken::new();

        let state_clone = expected_state.clone();
        let cancel_clone = cancel.clone();
        let server_task = tokio::spawn(async move {
            wait_for_oauth_callback(listener, state_clone, cancel_clone).await
        });

        let client = reqwest::Client::new();

        // 1. Wrong CSRF state must return 400 and keep server alive
        let bad_resp = client
            .get(format!(
                "http://{addr}/callback?code=evil&state=wrong-state"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);

        // 2. Valid CSRF state + auth code must return 200 success page
        let good_resp = client
            .get(format!(
                "http://{addr}/callback?code=auth-code-xyz&state={expected_state}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(good_resp.status(), reqwest::StatusCode::OK);
        let body = good_resp.text().await.unwrap();
        assert!(body.contains("Connected to your Nest"));

        let received_code = server_task.await.unwrap().unwrap();
        assert_eq!(received_code, "auth-code-xyz");

        // 3. Port MUST be closed immediately after callback completes
        let probe = TcpStream::connect(addr).await;
        assert!(
            probe.is_err(),
            "ephemeral OAuth TCP port should be closed after completion"
        );
    }

    #[tokio::test]
    async fn oauth_callback_cancellation_closes_port_immediately() {
        let (listener, addr) = bind_callback_listener(0).await.unwrap();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let server_task = tokio::spawn(async move {
            wait_for_oauth_callback(listener, "expected-state".to_string(), cancel_clone).await
        });

        // Cancel immediately while waiting
        cancel.cancel();

        let res = server_task.await.unwrap();
        assert!(matches!(res, Err(OAuthError::Cancelled)));

        // Port MUST be closed immediately after cancellation
        let probe = TcpStream::connect(addr).await;
        assert!(
            probe.is_err(),
            "ephemeral OAuth TCP port should be closed after cancellation"
        );
    }

    #[tokio::test]
    async fn oauth_token_exchange_parses_tokens_and_redacts_debug() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mock_google = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("grant_type=authorization_code"));
            assert!(req.contains("code=sample-code"));

            let body = r#"{"access_token":"ya29.tok","refresh_token":"1//ref","expires_in":3600}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let bundle = exchange_auth_code(
            &format!("http://{addr}/token"),
            "cid",
            "csec",
            "sample-code",
            "http://127.0.0.1:8484/callback",
        )
        .await
        .unwrap();

        assert_eq!(bundle.access_token, "ya29.tok");
        assert_eq!(bundle.refresh_token.as_deref(), Some("1//ref"));
        let dbg = format!("{bundle:?}");
        assert!(!dbg.contains("ya29.tok"));
        assert!(!dbg.contains("1//ref"));

        mock_google.await.unwrap();
    }
}
