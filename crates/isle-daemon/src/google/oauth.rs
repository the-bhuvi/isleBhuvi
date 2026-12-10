// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Google installed-app OAuth: browser, PKCE, loopback callback, and token lifecycle.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use url::Url;
use zeroize::Zeroize;

const AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const REVOKE_ENDPOINT: &str = "https://oauth2.googleapis.com/revoke";
const AUTH_TIMEOUT: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CALLBACK_BYTES: usize = 8192;

/// Request only the Calendar event and Tasks permissions Isle currently needs.
pub const DEFAULT_SCOPES: [&str; 3] = [
    "https://www.googleapis.com/auth/calendar.events",
    "https://www.googleapis.com/auth/calendar.calendarlist.readonly",
    "https://www.googleapis.com/auth/tasks",
];

#[derive(Serialize, Deserialize)]
pub struct TokenSet {
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_ms: i64,
}

impl Drop for TokenSet {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthError {
    InvalidClientId,
    RandomnessUnavailable,
    BrowserUnavailable,
    CallbackInvalid,
    StateMismatch,
    Cancelled,
    TimedOut,
    AccessDenied,
    RefreshRequired,
    MissingRefreshToken,
    Network,
    Rejected,
    InvalidResponse,
}

impl OAuthError {
    pub fn public_message(self) -> &'static str {
        match self {
            Self::InvalidClientId => "The Google OAuth client ID is invalid.",
            Self::RandomnessUnavailable => "Secure random values could not be generated.",
            Self::BrowserUnavailable => "The system browser could not be opened.",
            Self::CallbackInvalid => "Google returned an invalid authorization response.",
            Self::StateMismatch => "The authorization response did not match this request.",
            Self::Cancelled | Self::AccessDenied => "Google authorization was cancelled.",
            Self::TimedOut => "Google authorization timed out.",
            Self::RefreshRequired => "Google authorization has expired; connect the account again.",
            Self::MissingRefreshToken => "Google did not provide an offline refresh credential.",
            Self::Network => "Google could not be reached. Check the network and retry.",
            Self::Rejected => "Google rejected the authorization request.",
            Self::InvalidResponse => "Google returned an invalid authorization response.",
        }
    }
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.public_message())
    }
}

impl std::error::Error for OAuthError {}

struct Pkce {
    verifier: zeroize::Zeroizing<String>,
    challenge: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Callback {
    code: zeroize::Zeroizing<String>,
}

/// Starts a browser-based authorization and exchanges its callback code.
pub async fn authorize(
    client_id: &str,
    scopes: &[&str],
    cancel: &mut watch::Receiver<bool>,
) -> Result<TokenSet, OAuthError> {
    validate_client_id(client_id)?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| OAuthError::Network)?;
    let port = listener
        .local_addr()
        .map_err(|_| OAuthError::Network)?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}");
    let state = random_url_token(32)?;
    let pkce = generate_pkce()?;
    let authorization_url =
        authorization_url(client_id, &redirect_uri, &state, &pkce.challenge, scopes)?;

    tokio::process::Command::new("gio")
        .args(["open", authorization_url.as_str()])
        .spawn()
        .map_err(|_| OAuthError::BrowserUnavailable)?;

    let callback = tokio::time::timeout(
        AUTH_TIMEOUT,
        receive_callback(listener, port, &state, cancel),
    )
    .await
    .map_err(|_| OAuthError::TimedOut)??;

    let client_id = client_id.to_owned();
    let redirect_uri = redirect_uri;
    let verifier = pkce.verifier;
    let exchange = tokio::task::spawn_blocking(move || {
        exchange_code(
            TOKEN_ENDPOINT,
            &client_id,
            callback.code.as_str(),
            &redirect_uri,
            verifier.as_str(),
        )
    });
    tokio::pin!(exchange);
    tokio::select! {
        changed = cancel.changed() => {
            if changed.is_ok() && *cancel.borrow() {
                Err(OAuthError::Cancelled)
            } else {
                (&mut exchange).await.map_err(|_| OAuthError::Network)?
            }
        }
        result = &mut exchange => result.map_err(|_| OAuthError::Network)?,
    }
}

/// Refreshes an expiring access token. The refresh token stays in the returned secret.
pub async fn refresh(tokens: TokenSet) -> Result<TokenSet, OAuthError> {
    let result = tokio::task::spawn_blocking(move || refresh_token(TOKEN_ENDPOINT, &tokens))
        .await
        .map_err(|_| OAuthError::Network)??;
    Ok(result)
}

/// Revokes this account's refresh token at Google's OAuth revocation endpoint.
pub async fn revoke(tokens: TokenSet) -> Result<(), OAuthError> {
    tokio::task::spawn_blocking(move || revoke_token(REVOKE_ENDPOINT, &tokens.refresh_token))
        .await
        .map_err(|_| OAuthError::Network)?
}

pub fn new_account_id() -> Result<String, OAuthError> {
    Ok(format!("google-{}", random_url_token(24)?))
}

pub fn new_attempt_id() -> Result<String, OAuthError> {
    random_url_token(24)
}

pub fn validate_client_id(client_id: &str) -> Result<(), OAuthError> {
    if client_id.is_empty()
        || client_id.len() > 512
        || client_id
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(OAuthError::InvalidClientId);
    }
    Ok(())
}

fn random_url_token(bytes: usize) -> Result<String, OAuthError> {
    let mut random = zeroize::Zeroizing::new(vec![0; bytes]);
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| OAuthError::RandomnessUnavailable)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random.as_slice()))
}

fn generate_pkce() -> Result<Pkce, OAuthError> {
    let verifier = random_url_token(32)?;
    let challenge = pkce_challenge(&verifier)?;
    Ok(Pkce {
        verifier: zeroize::Zeroizing::new(verifier),
        challenge,
    })
}

fn pkce_challenge(verifier: &str) -> Result<String, OAuthError> {
    if !(43..=128).contains(&verifier.len())
        || !verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
    {
        return Err(OAuthError::InvalidResponse);
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.as_ref()))
}

fn authorization_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
    scopes: &[&str],
) -> Result<Url, OAuthError> {
    validate_client_id(client_id)?;
    if scopes.is_empty() || scopes.iter().any(|scope| scope.trim().is_empty()) {
        return Err(OAuthError::InvalidResponse);
    }
    let mut url = Url::parse(AUTH_ENDPOINT).map_err(|_| OAuthError::InvalidResponse)?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", &scopes.join(" "))
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    Ok(url)
}

fn state_matches(expected: &str, received: &str) -> bool {
    expected.len() == received.len() && bool::from(expected.as_bytes().ct_eq(received.as_bytes()))
}

async fn receive_callback(
    listener: TcpListener,
    port: u16,
    expected_state: &str,
    cancel: &mut watch::Receiver<bool>,
) -> Result<Callback, OAuthError> {
    loop {
        tokio::select! {
            changed = cancel.changed() => {
                if changed.is_ok() && *cancel.borrow() {
                    return Err(OAuthError::Cancelled);
                }
            }
            accepted = listener.accept() => {
                let (mut stream, peer) = accepted.map_err(|_| OAuthError::Network)?;
                if !peer.ip().is_loopback() {
                    reply(&mut stream, 403, "This callback is only available on this computer.").await;
                    continue;
                }
                let request = tokio::time::timeout(CALLBACK_TIMEOUT, read_request(&mut stream))
                    .await
                    .map_err(|_| OAuthError::TimedOut)??;
                let result = parse_callback(&request, port, expected_state);
                match result {
                    Ok(callback) => {
                        reply(&mut stream, 200, "Google authorization complete. You can close this tab.").await;
                        return Ok(callback);
                    }
                    Err(error) => {
                        reply(&mut stream, 400, error.public_message()).await;
                        if matches!(error, OAuthError::CallbackInvalid | OAuthError::StateMismatch)
                        {
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
        }
    }
}

struct HttpRequest {
    method: String,
    target: String,
    host: String,
}

async fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, OAuthError> {
    let mut bytes = Vec::with_capacity(1024);
    let mut chunk = [0; 1024];
    loop {
        let count = stream
            .read(&mut chunk)
            .await
            .map_err(|_| OAuthError::CallbackInvalid)?;
        if count == 0 || bytes.len() + count > MAX_CALLBACK_BYTES {
            return Err(OAuthError::CallbackInvalid);
        }
        bytes.extend_from_slice(&chunk[..count]);
        if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            return parse_http_request(&bytes);
        }
    }
}

fn parse_http_request(bytes: &[u8]) -> Result<HttpRequest, OAuthError> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(bytes) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => return Err(OAuthError::CallbackInvalid),
    }
    let method = request.method.ok_or(OAuthError::CallbackInvalid)?;
    let target = request.path.ok_or(OAuthError::CallbackInvalid)?;
    let host = request
        .headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("host"))
        .and_then(|header| std::str::from_utf8(header.value).ok())
        .ok_or(OAuthError::CallbackInvalid)?;
    Ok(HttpRequest {
        method: method.to_owned(),
        target: target.to_owned(),
        host: host.to_owned(),
    })
}

fn parse_callback(
    request: &HttpRequest,
    port: u16,
    expected_state: &str,
) -> Result<Callback, OAuthError> {
    if request.method != "GET" || request.host != format!("127.0.0.1:{port}") {
        return Err(OAuthError::CallbackInvalid);
    }
    let url = Url::parse(&format!("http://127.0.0.1:{}{}", port, request.target))
        .map_err(|_| OAuthError::CallbackInvalid)?;
    if url.path() != "/" {
        return Err(OAuthError::CallbackInvalid);
    }
    let mut state = None;
    let mut code = None;
    let mut error = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "state" if state.is_none() => state = Some(value.into_owned()),
            "code" if code.is_none() => code = Some(value.into_owned()),
            "error" if error.is_none() => error = Some(value.into_owned()),
            "state" | "code" | "error" => return Err(OAuthError::CallbackInvalid),
            _ => {}
        }
    }
    let state = state.ok_or(OAuthError::CallbackInvalid)?;
    if !state_matches(expected_state, &state) {
        return Err(OAuthError::StateMismatch);
    }
    if let Some(error) = error {
        return Err(if error == "access_denied" {
            OAuthError::AccessDenied
        } else {
            OAuthError::Rejected
        });
    }
    let code = code.ok_or(OAuthError::CallbackInvalid)?;
    if code.is_empty() || code.len() > 4096 {
        return Err(OAuthError::CallbackInvalid);
    }
    Ok(Callback {
        code: zeroize::Zeroizing::new(code),
    })
}

async fn reply(stream: &mut TcpStream, status: u16, text: &str) {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let body = format!("<!doctype html><meta charset=utf-8><title>Isle</title><p>{text}</p>");
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn exchange_code(
    endpoint: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<TokenSet, OAuthError> {
    let fields = [
        ("client_id", client_id),
        ("code", code),
        ("code_verifier", verifier),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect_uri),
    ];
    let response: TokenResponse = post_form(endpoint, &fields)?;
    if response.access_token.is_empty() {
        return Err(OAuthError::InvalidResponse);
    }
    let refresh_token = response
        .refresh_token
        .as_ref()
        .filter(|token| !token.is_empty())
        .cloned()
        .ok_or(OAuthError::MissingRefreshToken)?;
    Ok(TokenSet {
        client_id: client_id.to_owned(),
        access_token: response.access_token.clone(),
        refresh_token,
        expires_at_ms: expiration(response.expires_in),
    })
}

fn refresh_token(endpoint: &str, tokens: &TokenSet) -> Result<TokenSet, OAuthError> {
    let fields = [
        ("client_id", tokens.client_id.as_str()),
        ("refresh_token", tokens.refresh_token.as_str()),
        ("grant_type", "refresh_token"),
    ];
    let response: TokenResponse = post_form(endpoint, &fields)?;
    if response.access_token.is_empty() {
        return Err(OAuthError::InvalidResponse);
    }
    Ok(TokenSet {
        client_id: tokens.client_id.clone(),
        access_token: response.access_token.clone(),
        refresh_token: response
            .refresh_token
            .as_ref()
            .filter(|token| !token.is_empty())
            .cloned()
            .unwrap_or_else(|| tokens.refresh_token.clone()),
        expires_at_ms: expiration(response.expires_in),
    })
}

fn revoke_token(endpoint: &str, refresh_token: &str) -> Result<(), OAuthError> {
    let fields = [("token", refresh_token)];
    let body = form_body(&fields);
    let response = request(endpoint, &body)?;
    if (200..300).contains(&response.status().as_u16()) {
        Ok(())
    } else {
        Err(OAuthError::Rejected)
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
}

impl Drop for TokenResponse {
    fn drop(&mut self) {
        self.access_token.zeroize();
        if let Some(refresh_token) = &mut self.refresh_token {
            refresh_token.zeroize();
        }
    }
}

#[derive(Deserialize)]
struct TokenFailure {
    error: Option<String>,
}

fn post_form<'a>(
    endpoint: &str,
    fields: &[(&'a str, &'a str)],
) -> Result<TokenResponse, OAuthError> {
    let body = form_body(fields);
    let response = request(endpoint, &body)?;
    if !(200..300).contains(&response.status().as_u16()) {
        let failure = response.into_body().read_json::<TokenFailure>().ok();
        return Err(match failure.and_then(|failure| failure.error) {
            Some(error) if error == "invalid_grant" => OAuthError::RefreshRequired,
            _ => OAuthError::Rejected,
        });
    }
    response
        .into_body()
        .read_json()
        .map_err(|_| OAuthError::InvalidResponse)
}

fn form_body(fields: &[(&str, &str)]) -> zeroize::Zeroizing<String> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in fields {
        serializer.append_pair(key, value);
    }
    zeroize::Zeroizing::new(serializer.finish())
}

fn request(endpoint: &str, body: &str) -> Result<ureq::http::Response<ureq::Body>, OAuthError> {
    ureq::post(endpoint)
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(body)
        .map_err(|error| match error {
            ureq::Error::StatusCode(_) => OAuthError::Rejected,
            _ => OAuthError::Network,
        })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn expiration(expires_in: u64) -> i64 {
    let millis = expires_in.saturating_mul(1000).min(i64::MAX as u64) as i64;
    now_ms().saturating_add(millis)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream as StdTcpStream};
    use std::thread;

    use super::*;

    fn mock_endpoint(response: String) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            stream
                .write_all(response.as_bytes())
                .expect("write mock response");
            String::from_utf8_lossy(&request).into_owned()
        });
        (endpoint, worker)
    }

    fn read_request(stream: &mut StdTcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut chunk = [0; 1024];
        let mut expected_len = None;
        loop {
            let count = stream.read(&mut chunk).unwrap();
            assert_ne!(count, 0, "client closed before sending the full request");
            request.extend_from_slice(&chunk[..count]);
            if expected_len.is_none()
                && let Some(headers_end) =
                    request.windows(4).position(|window| window == b"\r\n\r\n")
            {
                let headers = String::from_utf8_lossy(&request[..headers_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                expected_len = Some(headers_end + 4 + content_len);
            }
            if expected_len.is_some_and(|expected| request.len() >= expected) {
                return request;
            }
        }
    }

    fn response(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn pkce_uses_the_rfc_s256_example() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier).unwrap(),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let generated = generate_pkce().unwrap();
        assert!((43..=128).contains(&generated.verifier.len()));
        assert_ne!(generated.verifier.as_str(), generated.challenge.as_str());
    }

    #[test]
    fn authorization_uses_exact_scopes_and_state() {
        let url = authorization_url(
            "desktop-client",
            "http://127.0.0.1:43210",
            "random-state",
            "challenge",
            &DEFAULT_SCOPES,
        )
        .unwrap();
        let values: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(values["state"], "random-state");
        assert_eq!(values["code_challenge_method"], "S256");
        assert_eq!(values["access_type"], "offline");
        assert_eq!(values["scope"], DEFAULT_SCOPES.join(" "));
    }

    #[test]
    fn callback_state_is_required_and_compared_exactly() {
        let request = HttpRequest {
            method: "GET".into(),
            target: "/?code=one-time-code&state=expected".into(),
            host: "127.0.0.1:43210".into(),
        };
        assert_eq!(
            parse_callback(&request, 43210, "expected")
                .unwrap()
                .code
                .as_str(),
            "one-time-code"
        );
        assert_eq!(
            parse_callback(&request, 43210, "different"),
            Err(OAuthError::StateMismatch)
        );
    }

    #[tokio::test]
    async fn loopback_listener_rejects_bad_state_and_accepts_the_matching_callback() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let callback = tokio::spawn(async move {
            receive_callback(listener, port, "expected", &mut cancel_rx).await
        });

        for (target, expected_status) in [
            ("/?code=wrong&state=attacker", "400 Bad Request"),
            ("/?code=right&state=expected", "200 OK"),
        ] {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            stream
                .write_all(
                    format!(
                        "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            assert!(String::from_utf8_lossy(&response).contains(expected_status));
        }

        let callback = callback.await.unwrap().unwrap();
        assert_eq!(callback.code.as_str(), "right");
        drop(cancel_tx);
    }

    #[tokio::test]
    async fn loopback_listener_observes_cancellation() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        cancel_tx.send(true).unwrap();
        assert!(matches!(
            receive_callback(listener, port, "expected", &mut cancel_rx).await,
            Err(OAuthError::Cancelled)
        ));
    }

    #[test]
    fn authorization_denial_is_reported_as_cancellation() {
        let request = HttpRequest {
            method: "GET".into(),
            target: "/?error=access_denied&state=expected".into(),
            host: "127.0.0.1:43210".into(),
        };
        assert_eq!(
            parse_callback(&request, 43210, "expected"),
            Err(OAuthError::AccessDenied)
        );
    }

    #[test]
    fn refresh_updates_access_token_and_keeps_refresh_token() {
        let (endpoint, worker) = mock_endpoint(response(
            200,
            r#"{"access_token":"new-access","expires_in":3600,"token_type":"Bearer"}"#,
        ));
        let current = TokenSet {
            client_id: "client".into(),
            access_token: "expired-access".into(),
            refresh_token: "stable-refresh".into(),
            expires_at_ms: 0,
        };
        let refreshed = refresh_token(&endpoint, &current).unwrap();
        let request = worker.join().unwrap();
        assert!(request.contains("grant_type=refresh_token"));
        assert!(request.contains("refresh_token=stable-refresh"));
        assert_eq!(refreshed.access_token, "new-access");
        assert_eq!(refreshed.refresh_token, "stable-refresh");
        assert!(refreshed.expires_at_ms > now_ms());
    }

    #[test]
    fn invalid_grant_requires_reauthorization_without_echoing_response() {
        let (endpoint, worker) = mock_endpoint(response(
            400,
            r#"{"error":"invalid_grant","error_description":"refresh-secret"}"#,
        ));
        let current = TokenSet {
            client_id: "client".into(),
            access_token: "access".into(),
            refresh_token: "refresh-secret".into(),
            expires_at_ms: 0,
        };
        let error = match refresh_token(&endpoint, &current) {
            Err(error) => error,
            Ok(_) => panic!("invalid_grant should require reauthorization"),
        };
        let request = worker.join().unwrap();
        assert!(request.contains("refresh_token=refresh-secret"));
        assert_eq!(error, OAuthError::RefreshRequired);
        assert!(!error.to_string().contains("refresh-secret"));
    }

    #[test]
    fn token_exchange_requires_a_refresh_token() {
        let (endpoint, worker) = mock_endpoint(response(
            200,
            r#"{"access_token":"access","expires_in":3600}"#,
        ));
        let result = exchange_code(
            &endpoint,
            "client",
            "code",
            "http://127.0.0.1:1",
            "verifier",
        );
        worker.join().unwrap();
        assert!(matches!(result, Err(OAuthError::MissingRefreshToken)));
    }

    #[test]
    fn token_exchange_rejects_an_empty_access_token() {
        let (endpoint, worker) = mock_endpoint(response(
            200,
            r#"{"access_token":"","refresh_token":"refresh","expires_in":3600}"#,
        ));
        let result = exchange_code(
            &endpoint,
            "client",
            "code",
            "http://127.0.0.1:1",
            "verifier",
        );
        worker.join().unwrap();
        assert!(matches!(result, Err(OAuthError::InvalidResponse)));
    }

    #[test]
    fn token_endpoint_network_failures_are_sanitized() {
        let error = match request("http://127.0.0.1:1/unreachable", "token=do-not-log") {
            Err(error) => error,
            Ok(_) => panic!("unreachable endpoint should fail"),
        };
        assert_eq!(error, OAuthError::Network);
        assert!(!error.to_string().contains("do-not-log"));
    }

    #[test]
    fn state_comparison_rejects_different_lengths_and_values() {
        assert!(state_matches("state", "state"));
        assert!(!state_matches("state", "state-long"));
        assert!(!state_matches("state", "other!"));
    }
}
