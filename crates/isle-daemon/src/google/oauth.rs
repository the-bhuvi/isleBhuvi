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
const USERINFO_ENDPOINT: &str = "https://openidconnect.googleapis.com/v1/userinfo";
const AUTH_TIMEOUT: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CALLBACK_BYTES: usize = 8192;
const MAX_PROVIDER_DESCRIPTION_CHARS: usize = 240;

/// Request the Calendar and Tasks permissions plus a stable OpenID Connect identity.
pub const DEFAULT_SCOPES: [&str; 5] = [
    "openid",
    "email",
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

#[test]
fn provider_error_codes_are_bounded_and_control_characters_are_discarded() {
    assert_eq!(
        safe_provider_code(Some("unknown_but_safe".into())),
        Some("unknown_but_safe".into())
    );
    assert_eq!(safe_provider_code(Some("bad\ncode".into())), None);
    assert_eq!(safe_provider_code(Some("x".repeat(65))), None);
}

fn code_exchange_error(error: OAuthError) -> OAuthError {
    match error {
        OAuthError::Network => OAuthError::CodeExchangeNetwork,
        OAuthError::TimedOut => OAuthError::CodeExchangeTimeout,
        error => error,
    }
}

impl Drop for TokenSet {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthError {
    InvalidClientId,
    RandomnessUnavailable,
    BrowserUnavailable,
    CallbackInvalid,
    StateMismatch,
    Cancelled,
    TimedOut,
    AccessDenied,
    MissingRefreshToken,
    InvalidRequestParameters,
    Network,
    Rejected,
    InvalidResponse,
    IdentityUnavailable,
    IdentityUnauthorized {
        status: u16,
        code: ProviderCode,
        provider_code: Option<String>,
    },
    IdentityForbidden {
        status: u16,
        code: ProviderCode,
        provider_code: Option<String>,
    },
    IdentityHttpStatus(u16),
    IdentityNetwork,
    IdentityTimeout,
    IdentityValidation,
    HttpStatus(u16),
    CodeExchangeNetwork,
    CodeExchangeTimeout,
    TokenProvider {
        operation: TokenOperation,
        code: ProviderCode,
        status: u16,
        provider_code: Option<String>,
        description: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOperation {
    AuthorizationCode,
    Refresh,
    Revoke,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCode {
    InvalidClient,
    InvalidGrant,
    InvalidRequest,
    UnauthorizedClient,
    InvalidScope,
    Unknown,
}

impl ProviderCode {
    fn from_response(code: Option<&str>) -> Self {
        match code {
            Some("invalid_client") => Self::InvalidClient,
            Some("invalid_grant") => Self::InvalidGrant,
            Some("invalid_request") => Self::InvalidRequest,
            Some("unauthorized_client") => Self::UnauthorizedClient,
            Some("invalid_scope") => Self::InvalidScope,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidClient => "invalid_client",
            Self::InvalidGrant => "invalid_grant",
            Self::InvalidRequest => "invalid_request",
            Self::UnauthorizedClient => "unauthorized_client",
            Self::InvalidScope => "invalid_scope",
            Self::Unknown => "unknown_provider_error",
        }
    }
}

impl OAuthError {
    pub fn public_message(&self) -> &'static str {
        match self {
            Self::InvalidClientId => "The Google OAuth client ID is invalid.",
            Self::RandomnessUnavailable => "Secure random values could not be generated.",
            Self::BrowserUnavailable => "The system browser could not be opened.",
            Self::CallbackInvalid => "Google returned an invalid authorization response.",
            Self::StateMismatch => "The authorization response did not match this request.",
            Self::Cancelled | Self::AccessDenied => "Google authorization was cancelled.",
            Self::TimedOut => "Google authorization timed out.",
            Self::MissingRefreshToken => "Google did not provide an offline refresh credential.",
            Self::InvalidRequestParameters => {
                "The Google OAuth request parameters were incomplete or inconsistent."
            }
            Self::Network => "Google could not be reached. Check the network and retry.",
            Self::Rejected => "Google rejected the authorization request.",
            Self::InvalidResponse => "Google returned an invalid authorization response.",
            Self::IdentityUnavailable => "Google account identity could not be verified.",
            Self::IdentityValidation => "Google returned an invalid account identity.",
            Self::IdentityNetwork => "Google could not be reached to verify the account identity.",
            Self::IdentityTimeout => "Google timed out while verifying the account identity.",
            Self::IdentityUnauthorized { .. } => {
                "Google did not authorize Isle to read the account identity. Reconnect and approve the requested permissions."
            }
            Self::IdentityForbidden { .. } => {
                "Google denied access to the account identity. Check the OAuth consent configuration and retry."
            }
            Self::IdentityHttpStatus(_) => {
                "Google returned an unsuccessful response while verifying the account identity."
            }
            Self::HttpStatus(_) => "Google returned an unsuccessful HTTP response.",
            Self::TokenProvider {
                operation, code, ..
            } => match (operation, code) {
                (TokenOperation::Refresh, ProviderCode::InvalidGrant) => {
                    "Google credentials expired or were revoked. Reauthorize this account."
                }
                (_, ProviderCode::InvalidClient) => {
                    "Google rejected the OAuth client credentials. Check the Desktop client ID and secret in Preferences."
                }
                (TokenOperation::AuthorizationCode, ProviderCode::InvalidGrant) => {
                    "Google rejected the authorization code. Start sign-in again."
                }
                (_, ProviderCode::InvalidRequest) => {
                    "Google rejected the OAuth request. Check the Desktop client configuration and retry."
                }
                (_, ProviderCode::UnauthorizedClient) => {
                    "This Google OAuth client is not authorized for the requested flow. Check its client type and configuration."
                }
                (_, ProviderCode::InvalidScope) => {
                    "Google rejected the requested permissions. Check the OAuth consent configuration."
                }
                (TokenOperation::Revoke, _) => {
                    "Google could not revoke the account credential; it was removed locally."
                }
                _ => {
                    "Google could not complete the token request. Retry sign-in and check the OAuth client configuration."
                }
            },
            Self::CodeExchangeNetwork => {
                "Google could not be reached while exchanging the authorization code. Check the network and retry."
            }
            Self::CodeExchangeTimeout => {
                "Google timed out while exchanging the authorization code. Retry sign-in."
            }
        }
    }

    pub fn stage(&self) -> &'static str {
        match self {
            Self::CallbackInvalid
            | Self::StateMismatch
            | Self::AccessDenied
            | Self::Cancelled
            | Self::TimedOut => "callback_validation",
            Self::TokenProvider {
                operation: TokenOperation::AuthorizationCode,
                ..
            }
            | Self::MissingRefreshToken
            | Self::InvalidRequestParameters
            | Self::InvalidResponse
            | Self::HttpStatus(_) => "authorization_code_exchange",
            Self::TokenProvider {
                operation: TokenOperation::Refresh | TokenOperation::Revoke,
                ..
            } => "token_request",
            Self::IdentityUnauthorized { .. }
            | Self::IdentityForbidden { .. }
            | Self::IdentityHttpStatus(_)
            | Self::IdentityUnavailable
            | Self::IdentityNetwork
            | Self::IdentityTimeout => "userinfo_retrieval",
            Self::IdentityValidation => "identity_validation",
            Self::InvalidClientId
            | Self::BrowserUnavailable
            | Self::RandomnessUnavailable
            | Self::Network
            | Self::Rejected => "authorization",
            Self::CodeExchangeNetwork | Self::CodeExchangeTimeout => "authorization_code_exchange",
        }
    }

    pub fn category(&self) -> &'static str {
        match self {
            Self::TokenProvider { code, .. } => code.as_str(),
            Self::IdentityUnauthorized { .. } => "http_unauthorized",
            Self::IdentityForbidden { .. } => "http_forbidden",
            Self::IdentityHttpStatus(_) => "http_status",
            Self::IdentityNetwork => "network_error",
            Self::IdentityTimeout => "timeout",
            Self::HttpStatus(_) => "http_status",
            Self::CodeExchangeNetwork => "network_error",
            Self::CodeExchangeTimeout => "timeout",
            Self::Network => "network_error",
            Self::TimedOut => "timeout",
            Self::StateMismatch => "state_mismatch",
            Self::CallbackInvalid => "invalid_callback",
            Self::IdentityUnavailable => "invalid_identity",
            Self::IdentityValidation => "invalid_identity",
            Self::MissingRefreshToken => "missing_refresh_token",
            Self::InvalidRequestParameters => "invalid_request_parameters",
            Self::InvalidClientId => "invalid_client_id",
            Self::BrowserUnavailable => "browser_unavailable",
            Self::RandomnessUnavailable => "randomness_unavailable",
            Self::Cancelled | Self::AccessDenied => "cancelled",
            Self::InvalidResponse => "invalid_response",
            Self::Rejected => "provider_rejected",
        }
    }

    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::IdentityUnauthorized { status, .. }
            | Self::IdentityForbidden { status, .. }
            | Self::IdentityHttpStatus(status)
            | Self::HttpStatus(status)
            | Self::TokenProvider { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn provider_code(&self) -> Option<&str> {
        match self {
            Self::TokenProvider { provider_code, .. }
            | Self::IdentityUnauthorized { provider_code, .. }
            | Self::IdentityForbidden { provider_code, .. } => provider_code.as_deref(),
            _ => None,
        }
    }

    pub fn provider_description(&self) -> Option<&str> {
        match self {
            Self::TokenProvider { description, .. } => description.as_deref(),
            _ => None,
        }
    }

    pub fn requires_reauthorization(&self) -> bool {
        matches!(
            self,
            Self::TokenProvider {
                operation: TokenOperation::Refresh,
                code: ProviderCode::InvalidGrant,
                ..
            }
        )
    }
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.public_message())
    }
}

impl std::error::Error for OAuthError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleIdentity {
    pub sub: String,
    pub email: Option<String>,
}

struct Pkce {
    verifier: zeroize::Zeroizing<String>,
    challenge: String,
}

#[derive(Debug, PartialEq, Eq)]
struct ExchangeDiagnostics {
    client_id_format_valid: bool,
    redirect_uri_matches_authorization: bool,
    redirect_uri_is_http_loopback: bool,
    redirect_uri_has_port: bool,
    client_id_present: bool,
    client_secret_present: bool,
    code_present: bool,
    code_verifier_present: bool,
    grant_type_present: bool,
    redirect_uri_present: bool,
    code_length: usize,
    verifier_length: usize,
    authorization_challenge_matches_generated: bool,
    verifier_matches_authorization_challenge: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Callback {
    code: zeroize::Zeroizing<String>,
}

/// Starts a browser-based authorization and exchanges its callback code.
pub async fn authorize(
    client_id: &str,
    client_secret: &str,
    scopes: &[&str],
    cancel: &mut watch::Receiver<bool>,
) -> Result<TokenSet, OAuthError> {
    let client_id_format_valid = validate_client_id(client_id).is_ok();
    log::info!("Google OAuth client ID format valid: {client_id_format_valid}");
    if !client_id_format_valid {
        return Err(OAuthError::InvalidClientId);
    }
    let client_secret = zeroize::Zeroizing::new(client_secret.to_owned());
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
    let authorization_redirect_uri = authorization_url
        .query_pairs()
        .find_map(|(name, value)| (name == "redirect_uri").then(|| value.into_owned()))
        .ok_or(OAuthError::InvalidRequestParameters)?;
    let authorization_challenge = authorization_url
        .query_pairs()
        .find_map(|(name, value)| (name == "code_challenge").then(|| value.into_owned()))
        .ok_or(OAuthError::InvalidRequestParameters)?;
    let authorization_challenge_matches_generated = authorization_challenge == pkce.challenge;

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
    let authorization_redirect_uri = authorization_redirect_uri;
    let expected_challenge = authorization_challenge;
    let verifier = pkce.verifier;
    let exchange = tokio::task::spawn_blocking(move || {
        exchange_code(
            TOKEN_ENDPOINT,
            &client_id,
            &client_secret,
            callback.code.as_str(),
            &authorization_redirect_uri,
            &redirect_uri,
            verifier.as_str(),
            &expected_challenge,
            authorization_challenge_matches_generated,
        )
        .map_err(code_exchange_error)
    });
    tokio::pin!(exchange);
    tokio::select! {
        changed = cancel.changed() => {
            if changed.is_ok() && *cancel.borrow() {
                Err(OAuthError::Cancelled)
            } else {
                (&mut exchange)
                    .await
                    .map_err(|_| OAuthError::CodeExchangeNetwork)?
            }
        }
        result = &mut exchange => result.map_err(|_| OAuthError::CodeExchangeNetwork)?,
    }
}

/// Refreshes an expiring access token. The refresh token stays in the returned secret.
pub async fn refresh(
    tokens: TokenSet,
    client_secret: zeroize::Zeroizing<String>,
) -> Result<TokenSet, OAuthError> {
    let result = tokio::task::spawn_blocking(move || {
        refresh_token(TOKEN_ENDPOINT, &tokens, client_secret.as_str())
    })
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

/// Retrieves the authenticated Google identity over TLS without exposing the access token.
pub async fn user_info(access_token: &str) -> Result<GoogleIdentity, OAuthError> {
    let access_token = zeroize::Zeroizing::new(access_token.to_owned());
    tokio::task::spawn_blocking(move || user_info_at(USERINFO_ENDPOINT, &access_token))
        .await
        .map_err(|_| OAuthError::IdentityNetwork)?
}

pub fn new_account_id() -> Result<String, OAuthError> {
    Ok(format!("google-{}", random_url_token(24)?))
}

pub fn new_attempt_id() -> Result<String, OAuthError> {
    random_url_token(24)
}

pub fn validate_client_id(client_id: &str) -> Result<(), OAuthError> {
    let Some(prefix) = client_id.strip_suffix(".apps.googleusercontent.com") else {
        return Err(OAuthError::InvalidClientId);
    };
    if client_id.len() > 512
        || prefix.len() < 8
        || !prefix.as_bytes()[0].is_ascii_alphanumeric()
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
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
                        reply(
                            &mut stream,
                            200,
                            "Google authorization response received. Isle is completing sign-in. You can close this tab and return to Isle.",
                        )
                        .await;
                        return Ok(callback);
                    }
                    Err(error) => {
                        reply(&mut stream, 400, error.public_message()).await;
                        if matches!(&error, OAuthError::CallbackInvalid | OAuthError::StateMismatch)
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
    client_secret: &str,
    code: &str,
    authorization_redirect_uri: &str,
    redirect_uri: &str,
    verifier: &str,
    expected_challenge: &str,
    authorization_challenge_matches_generated: bool,
) -> Result<TokenSet, OAuthError> {
    let fields = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("code", code),
        ("code_verifier", verifier),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect_uri),
    ];
    let (redirect_uri_is_http_loopback, redirect_uri_has_port) =
        loopback_redirect_uri_properties(redirect_uri);
    let verifier_matches_authorization_challenge =
        pkce_challenge(verifier).is_ok_and(|challenge| challenge == expected_challenge);
    let diagnostics = ExchangeDiagnostics {
        client_id_format_valid: validate_client_id(client_id).is_ok(),
        redirect_uri_matches_authorization: authorization_redirect_uri == redirect_uri,
        redirect_uri_is_http_loopback,
        redirect_uri_has_port,
        client_id_present: !client_id.is_empty(),
        client_secret_present: !client_secret.is_empty(),
        code_present: !code.is_empty(),
        code_verifier_present: !verifier.is_empty(),
        grant_type_present: fields
            .iter()
            .any(|(name, value)| *name == "grant_type" && *value == "authorization_code"),
        redirect_uri_present: !redirect_uri.is_empty(),
        code_length: code.len(),
        verifier_length: verifier.len(),
        authorization_challenge_matches_generated,
        verifier_matches_authorization_challenge,
    };
    log::info!("Google OAuth code exchange request checks: {diagnostics:?}");
    if !diagnostics.client_id_format_valid
        || !diagnostics.redirect_uri_matches_authorization
        || !diagnostics.redirect_uri_is_http_loopback
        || !diagnostics.redirect_uri_has_port
        || !diagnostics.client_id_present
        || !diagnostics.client_secret_present
        || !diagnostics.code_present
        || !diagnostics.code_verifier_present
        || !diagnostics.grant_type_present
        || !diagnostics.redirect_uri_present
        || !diagnostics.authorization_challenge_matches_generated
        || !diagnostics.verifier_matches_authorization_challenge
    {
        return Err(OAuthError::InvalidRequestParameters);
    }
    let response: TokenResponse = post_form(endpoint, &fields, TokenOperation::AuthorizationCode)?;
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

fn loopback_redirect_uri_properties(redirect_uri: &str) -> (bool, bool) {
    let Ok(url) = Url::parse(redirect_uri) else {
        return (false, false);
    };
    let loopback = url.scheme() == "http"
        && url
            .host_str()
            .and_then(|host| host.parse::<std::net::IpAddr>().ok())
            .is_some_and(|address| address.is_loopback())
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    (loopback, url.port().is_some())
}

fn refresh_token(
    endpoint: &str,
    tokens: &TokenSet,
    client_secret: &str,
) -> Result<TokenSet, OAuthError> {
    let fields = [
        ("client_id", tokens.client_id.as_str()),
        ("client_secret", client_secret),
        ("refresh_token", tokens.refresh_token.as_str()),
        ("grant_type", "refresh_token"),
    ];
    let response: TokenResponse = post_form(endpoint, &fields, TokenOperation::Refresh)?;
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
    validate_form_fields(&fields, TokenOperation::Revoke)?;
    let body = form_body(&fields);
    let response = request(endpoint, &body)?;
    if (200..300).contains(&response.status().as_u16()) {
        Ok(())
    } else {
        let status = response.status().as_u16();
        let failure = response.into_body().read_json::<TokenFailure>().ok();
        Err(token_provider_error(
            TokenOperation::Revoke,
            status,
            failure.as_ref().and_then(|failure| failure.error.clone()),
            failure.and_then(|failure| failure.error_description),
            &fields,
        ))
    }
}

#[derive(Deserialize)]
struct UserInfoResponse {
    sub: String,
    email: Option<String>,
    email_verified: Option<bool>,
}

fn user_info_at(endpoint: &str, access_token: &str) -> Result<GoogleIdentity, OAuthError> {
    let authorization = zeroize::Zeroizing::new(format!("Bearer {access_token}"));
    let response = ureq::get(endpoint)
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .header("Authorization", authorization.as_str())
        .call()
        .map_err(|error| match error {
            ureq::Error::Timeout(_) => OAuthError::IdentityTimeout,
            _ => OAuthError::IdentityNetwork,
        })?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let failure = response.into_body().read_json::<TokenFailure>().ok();
        let provider_code = failure.and_then(|failure| safe_provider_code(failure.error));
        let code = ProviderCode::from_response(provider_code.as_deref());
        return Err(match status {
            401 => OAuthError::IdentityUnauthorized {
                status,
                code,
                provider_code,
            },
            403 => OAuthError::IdentityForbidden {
                status,
                code,
                provider_code,
            },
            _ => OAuthError::IdentityHttpStatus(status),
        });
    }
    let response: UserInfoResponse = response
        .into_body()
        .read_json()
        .map_err(|_| OAuthError::IdentityUnavailable)?;
    if response.sub.is_empty()
        || response.sub.len() > 255
        || response
            .sub
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(OAuthError::IdentityValidation);
    }
    let email = response.email.filter(|email| {
        response.email_verified == Some(true)
            && !email.is_empty()
            && email.len() <= 320
            && email.contains('@')
            && !email
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    });
    Ok(GoogleIdentity {
        sub: response.sub,
        email,
    })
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
    error_description: Option<String>,
}

fn token_provider_error(
    operation: TokenOperation,
    status: u16,
    provider_code: Option<String>,
    description: Option<String>,
    request_fields: &[(&str, &str)],
) -> OAuthError {
    let provider_code = safe_provider_code(provider_code);
    let code = ProviderCode::from_response(provider_code.as_deref());
    let description = safe_provider_description(description, request_fields);
    OAuthError::TokenProvider {
        operation,
        code,
        status,
        provider_code,
        description,
    }
}

fn safe_provider_description(
    description: Option<String>,
    request_fields: &[(&str, &str)],
) -> Option<String> {
    let mut description = description?.chars().take(2048).collect::<String>();
    for (name, value) in request_fields {
        if value.is_empty()
            || !matches!(
                *name,
                "client_id"
                    | "code"
                    | "code_verifier"
                    | "refresh_token"
                    | "access_token"
                    | "client_secret"
                    | "token"
            )
        {
            continue;
        }
        description = description.replace(value, "[redacted]");
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("value", value);
        let encoded_pair = serializer.finish();
        if let Some((_, encoded)) = encoded_pair.split_once('=') {
            if encoded != *value {
                description = description.replace(encoded, "[redacted]");
            }
        }
    }
    description = redact_named_secret_values(description);

    let normalized = description
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        return None;
    }
    let mut bounded = normalized
        .chars()
        .take(MAX_PROVIDER_DESCRIPTION_CHARS)
        .collect::<String>();
    if normalized.chars().count() > MAX_PROVIDER_DESCRIPTION_CHARS {
        bounded.truncate(MAX_PROVIDER_DESCRIPTION_CHARS.saturating_sub(3));
        bounded.push_str("...");
    }
    Some(bounded)
}

fn redact_named_secret_values(mut description: String) -> String {
    for name in [
        "authorization_code",
        "code_verifier",
        "access_token",
        "refresh_token",
        "client_secret",
        "code",
        "token",
    ] {
        let name_bytes = name.as_bytes();
        let mut search_from = 0;
        loop {
            let bytes = description.as_bytes();
            let Some(relative) = bytes[search_from..]
                .windows(name_bytes.len())
                .position(|window| window.eq_ignore_ascii_case(name_bytes))
            else {
                break;
            };
            let name_start = search_from + relative;
            let mut value_start = name_start + name_bytes.len();
            while matches!(
                description.as_bytes().get(value_start),
                Some(b' ' | b'\t' | b'"' | b'\'')
            ) {
                value_start += 1;
            }
            if !matches!(description.as_bytes().get(value_start), Some(b'=' | b':')) {
                search_from = value_start;
                continue;
            }
            value_start += 1;
            while matches!(
                description.as_bytes().get(value_start),
                Some(b' ' | b'\t' | b'"' | b'\'')
            ) {
                value_start += 1;
            }
            let mut value_end = value_start;
            while let Some(byte) = description.as_bytes().get(value_end) {
                if byte.is_ascii_whitespace()
                    || matches!(
                        *byte,
                        b'&' | b';' | b',' | b'"' | b'\'' | b')' | b']' | b'}'
                    )
                {
                    break;
                }
                value_end += 1;
            }
            if value_end > value_start {
                description.replace_range(value_start..value_end, "[redacted]");
                search_from = value_start + "[redacted]".len();
            } else {
                search_from = value_start;
            }
            if search_from >= description.len() {
                break;
            }
        }
    }
    description
}

fn safe_provider_code(provider_code: Option<String>) -> Option<String> {
    provider_code.filter(|code| {
        !code.is_empty()
            && code.len() <= 64
            && code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    })
}

fn post_form<'a>(
    endpoint: &str,
    fields: &[(&'a str, &'a str)],
    operation: TokenOperation,
) -> Result<TokenResponse, OAuthError> {
    validate_form_fields(fields, operation)?;
    let body = form_body(fields);
    let response = request(endpoint, &body)?;
    if !(200..300).contains(&response.status().as_u16()) {
        let status = response.status().as_u16();
        let failure = response.into_body().read_json::<TokenFailure>().ok();
        return Err(token_provider_error(
            operation,
            status,
            failure.as_ref().and_then(|failure| failure.error.clone()),
            failure.and_then(|failure| failure.error_description),
            fields,
        ));
    }
    response
        .into_body()
        .read_json()
        .map_err(|_| OAuthError::InvalidResponse)
}

fn validate_form_fields(
    fields: &[(&str, &str)],
    operation: TokenOperation,
) -> Result<(), OAuthError> {
    let required: &[&str] = match operation {
        TokenOperation::AuthorizationCode => &[
            "client_id",
            "client_secret",
            "code",
            "code_verifier",
            "grant_type",
            "redirect_uri",
        ],
        TokenOperation::Refresh => &["client_id", "client_secret", "refresh_token", "grant_type"],
        TokenOperation::Revoke => &["token"],
    };
    if fields.len() != required.len()
        || fields.iter().any(|(name, value)| {
            value.is_empty()
                || fields
                    .iter()
                    .filter(|(candidate, _)| candidate == name)
                    .count()
                    != 1
                || !required.contains(name)
        })
        || required
            .iter()
            .any(|required_name| !fields.iter().any(|(name, _)| name == required_name))
    {
        return Err(OAuthError::InvalidRequestParameters);
    }
    Ok(())
}

fn form_body(fields: &[(&str, &str)]) -> zeroize::Zeroizing<String> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in fields {
        serializer.append_pair(key, value);
    }
    zeroize::Zeroizing::new(serializer.finish())
}

fn request(endpoint: &str, body: &str) -> Result<ureq::http::Response<ureq::Body>, OAuthError> {
    request_with_timeout(endpoint, body, REQUEST_TIMEOUT)
}

fn request_with_timeout(
    endpoint: &str,
    body: &str,
    timeout: Duration,
) -> Result<ureq::http::Response<ureq::Body>, OAuthError> {
    ureq::post(endpoint)
        .config()
        // Token endpoints return useful OAuth error JSON with 4xx responses. Keep those responses
        // available to post_form() instead of converting them into transport errors.
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build()
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(body)
        .map_err(|error| match error {
            ureq::Error::StatusCode(status) => OAuthError::HttpStatus(status),
            ureq::Error::Timeout(_) => OAuthError::TimedOut,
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

    const TEST_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const TEST_CLIENT_SECRET: &str = "test-client-secret";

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

    fn parse_form_request(request: &str) -> Vec<(String, String)> {
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("POST /token HTTP/1.1"));
        assert!(headers.lines().any(|line| {
            line.eq_ignore_ascii_case("Content-Type: application/x-www-form-urlencoded")
        }));
        url::form_urlencoded::parse(body.as_bytes())
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect()
    }

    fn exchange_for_test(
        endpoint: &str,
        client_id: &str,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
    ) -> Result<TokenSet, OAuthError> {
        let challenge = pkce_challenge(verifier)?;
        exchange_code(
            endpoint,
            client_id,
            TEST_CLIENT_SECRET,
            code,
            redirect_uri,
            redirect_uri,
            verifier,
            &challenge,
            true,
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
            "desktop-client.apps.googleusercontent.com",
            "http://127.0.0.1:43210",
            "random-state",
            "challenge",
            &DEFAULT_SCOPES,
        )
        .unwrap();
        assert!(url.query_pairs().all(|(name, _)| name != "client_secret"));
        let values: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(values["state"], "random-state");
        assert_eq!(values["code_challenge_method"], "S256");
        assert_eq!(values["access_type"], "offline");
        assert_eq!(values["scope"], DEFAULT_SCOPES.join(" "));
    }

    #[test]
    fn client_id_requires_a_google_desktop_client_id_shape() {
        assert!(validate_client_id("123456789.apps.googleusercontent.com").is_ok());
        assert_eq!(
            validate_client_id("not-a-client-id"),
            Err(OAuthError::InvalidClientId)
        );
        assert_eq!(
            validate_client_id("///.apps.googleusercontent.com"),
            Err(OAuthError::InvalidClientId)
        );
        assert_eq!(DEFAULT_SCOPES.len(), 5);
        assert!(DEFAULT_SCOPES.contains(&"openid"));
        assert!(DEFAULT_SCOPES.contains(&"email"));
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
            let response = String::from_utf8_lossy(&response);
            assert!(response.contains(expected_status));
            if expected_status == "200 OK" {
                assert!(response.contains(
                    "Google authorization response received. Isle is completing sign-in."
                ));
                assert!(!response.contains("Google authorization complete."));
            }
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
        let refreshed = refresh_token(&endpoint, &current, TEST_CLIENT_SECRET).unwrap();
        let request = worker.join().unwrap();
        let parameters = parse_form_request(&request);
        assert_eq!(parameters.len(), 4);
        assert_eq!(
            parameters
                .iter()
                .filter(|(name, _)| name == "client_id")
                .count(),
            1
        );
        assert_eq!(
            parameters
                .iter()
                .filter(|(name, _)| name == "client_secret")
                .count(),
            1
        );
        assert_eq!(
            parameters
                .iter()
                .filter(|(name, _)| name == "refresh_token")
                .count(),
            1
        );
        assert_eq!(
            parameters
                .iter()
                .filter(|(name, _)| name == "grant_type")
                .count(),
            1
        );
        assert!(parameters.contains(&("grant_type".into(), "refresh_token".into())));
        assert!(parameters.contains(&("client_secret".into(), TEST_CLIENT_SECRET.into())));
        assert!(parameters.contains(&("refresh_token".into(), "stable-refresh".into())));
        assert_eq!(refreshed.access_token, "new-access");
        assert_eq!(refreshed.refresh_token, "stable-refresh");
        assert!(refreshed.expires_at_ms > now_ms());
    }

    #[test]
    fn token_exchange_returns_tokens_from_a_successful_response() {
        let (endpoint, worker) = mock_endpoint(response(
            200,
            r#"{"access_token":"access","refresh_token":"refresh","expires_in":3600}"#,
        ));
        let client_id = "123456789.apps.googleusercontent.com";
        let redirect_uri = "http://127.0.0.1:1234";
        let code = "code+with / special&chars=";
        let challenge = pkce_challenge(TEST_VERIFIER).unwrap();
        let url = authorization_url(
            client_id,
            redirect_uri,
            "test-state",
            &challenge,
            &DEFAULT_SCOPES,
        )
        .unwrap();
        let authorization_redirect_uri = url
            .query_pairs()
            .find_map(|(name, value)| (name == "redirect_uri").then(|| value.into_owned()))
            .unwrap();
        let authorization_challenge = url
            .query_pairs()
            .find_map(|(name, value)| (name == "code_challenge").then(|| value.into_owned()))
            .unwrap();
        let result = exchange_code(
            &endpoint,
            client_id,
            TEST_CLIENT_SECRET,
            code,
            &authorization_redirect_uri,
            redirect_uri,
            TEST_VERIFIER,
            &authorization_challenge,
            true,
        )
        .unwrap();
        let request = worker.join().unwrap();
        let parameters = parse_form_request(&request);
        assert_eq!(parameters.len(), 6);
        for required in [
            "client_id",
            "client_secret",
            "code",
            "code_verifier",
            "grant_type",
            "redirect_uri",
        ] {
            assert_eq!(
                parameters
                    .iter()
                    .filter(|(name, _)| name == required)
                    .count(),
                1
            );
        }
        let value = |name: &str| {
            parameters
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
                .unwrap()
        };
        assert_eq!(value("client_id"), client_id);
        assert_eq!(value("client_secret"), TEST_CLIENT_SECRET);
        assert_eq!(value("code"), code);
        assert_eq!(value("code_verifier"), TEST_VERIFIER);
        assert_eq!(value("grant_type"), "authorization_code");
        assert_eq!(value("redirect_uri"), redirect_uri);
        assert_eq!(authorization_redirect_uri, value("redirect_uri"));
        assert_eq!(
            pkce_challenge(value("code_verifier")).unwrap(),
            authorization_challenge
        );
        assert!(request.contains("code=code%2Bwith+%2F+special%26chars%3D"));
        assert_eq!(result.access_token, "access");
        assert_eq!(result.refresh_token, "refresh");
    }

    #[test]
    fn invalid_grant_has_operation_specific_errors() {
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
        let error = match refresh_token(&endpoint, &current, TEST_CLIENT_SECRET) {
            Err(error) => error,
            Ok(_) => panic!("invalid_grant should require reauthorization"),
        };
        let request = worker.join().unwrap();
        assert!(request.contains("refresh_token=refresh-secret"));
        assert!(error.requires_reauthorization());
        assert_eq!(error.provider_code(), Some("invalid_grant"));
        assert_eq!(error.http_status(), Some(400));
        assert!(!error.to_string().contains("refresh-secret"));

        let (endpoint, worker) = mock_endpoint(response(
            400,
            r#"{"error":"invalid_grant","error_description":"authorization secret"}"#,
        ));
        let error = exchange_for_test(
            &endpoint,
            "123456789.apps.googleusercontent.com",
            "one-time-code",
            "http://127.0.0.1:1",
            TEST_VERIFIER,
        )
        .err()
        .unwrap();
        worker.join().unwrap();
        assert!(!error.requires_reauthorization());
        assert_eq!(error.stage(), "authorization_code_exchange");
        assert_eq!(error.category(), "invalid_grant");
        assert!(error.to_string().contains("authorization code"));
        assert!(!error.to_string().contains("one-time-code"));
        assert!(!error.to_string().contains(TEST_VERIFIER));
        assert!(!error.to_string().contains(TEST_CLIENT_SECRET));
    }

    #[test]
    fn token_errors_retain_known_codes_and_sanitize_unknown_codes() {
        for (provider_code, expected_code, expected_message) in [
            (
                "invalid_client",
                "invalid_client",
                "OAuth client credentials",
            ),
            ("invalid_request", "invalid_request", "OAuth request"),
            (
                "unauthorized_client",
                "unauthorized_client",
                "not authorized",
            ),
            ("invalid_scope", "invalid_scope", "requested permissions"),
            (
                "secret-provider-error",
                "unknown_provider_error",
                "could not complete the token request",
            ),
        ] {
            let (endpoint, worker) = mock_endpoint(response(
                400,
                &format!(r#"{{"error":"{provider_code}","error_description":"secret body"}}"#),
            ));
            let error = exchange_for_test(
                &endpoint,
                "123456789.apps.googleusercontent.com",
                "authorization-code-secret",
                "http://127.0.0.1:1234",
                TEST_VERIFIER,
            )
            .err()
            .unwrap();
            worker.join().unwrap();
            let expected_code = if expected_code == "unknown_provider_error" {
                provider_code
            } else {
                expected_code
            };
            assert_eq!(error.provider_code(), Some(expected_code));
            assert_eq!(error.http_status(), Some(400));
            assert!(error.to_string().contains(expected_message));
            assert!(!error.to_string().contains(provider_code));
            assert!(!error.to_string().contains("secret body"));
            assert!(!error.to_string().contains("authorization-code-secret"));
            assert!(!error.to_string().contains(TEST_VERIFIER));
        }
    }

    #[test]
    fn invalid_request_description_is_sanitized_and_bounded() {
        let client_id = "123456789.apps.googleusercontent.com";
        let code = "authorization-code-private";
        let description = format!(
            "Invalid request: code={code}; code_verifier={TEST_VERIFIER}; \
             client_secret={TEST_CLIENT_SECRET}; \
             client={client_id}; access_token=\"untrusted-access\"; \
             refresh_token=untrusted-refresh\n{}",
            "extra diagnostic ".repeat(30)
        );
        let (endpoint, worker) = mock_endpoint(response(
            400,
            &serde_json::json!({
                "error": "invalid_request",
                "error_description": description,
            })
            .to_string(),
        ));
        let error = exchange_for_test(
            &endpoint,
            client_id,
            code,
            "http://127.0.0.1:1234",
            TEST_VERIFIER,
        )
        .err()
        .unwrap();
        let request = worker.join().unwrap();
        assert!(request.starts_with("POST "));
        assert_eq!(error.http_status(), Some(400));
        assert_eq!(error.provider_code(), Some("invalid_request"));
        let safe_description = error.provider_description().unwrap();
        assert!(safe_description.starts_with("Invalid request:"));
        assert!(!safe_description.contains(code));
        assert!(!safe_description.contains(TEST_VERIFIER));
        assert!(!safe_description.contains(TEST_CLIENT_SECRET));
        assert!(!safe_description.contains(client_id));
        assert!(!safe_description.contains("untrusted-access"));
        assert!(!safe_description.contains("untrusted-refresh"));
        assert!(!safe_description.chars().any(char::is_control));
        assert!(safe_description.chars().count() <= MAX_PROVIDER_DESCRIPTION_CHARS);
    }

    #[test]
    fn wrong_client_secret_keeps_a_safe_provider_error() {
        let (endpoint, worker) = mock_endpoint(response(
            400,
            &serde_json::json!({
                "error": "invalid_client",
                "error_description": format!(
                    "OAuth client authentication failed: client_secret={TEST_CLIENT_SECRET}"
                ),
            })
            .to_string(),
        ));
        let error = exchange_for_test(
            &endpoint,
            "123456789.apps.googleusercontent.com",
            "authorization-code-private",
            "http://127.0.0.1:1234",
            TEST_VERIFIER,
        )
        .err()
        .unwrap();
        worker.join().unwrap();
        assert_eq!(error.provider_code(), Some("invalid_client"));
        assert_eq!(error.http_status(), Some(400));
        assert!(error.public_message().contains("client ID and secret"));
        assert!(
            error
                .provider_description()
                .unwrap()
                .contains("OAuth client authentication failed")
        );
        assert!(
            !error
                .provider_description()
                .unwrap()
                .contains(TEST_CLIENT_SECRET)
        );
        assert!(!error.to_string().contains(TEST_CLIENT_SECRET));
    }

    #[test]
    fn empty_exchange_values_and_redirect_mismatch_are_rejected_before_http() {
        let empty_fields = [
            ("client_id", "client"),
            ("client_secret", TEST_CLIENT_SECRET),
            ("code", ""),
            ("code_verifier", TEST_VERIFIER),
            ("grant_type", "authorization_code"),
            ("redirect_uri", "http://127.0.0.1:1234"),
        ];
        assert_eq!(
            validate_form_fields(&empty_fields, TokenOperation::AuthorizationCode),
            Err(OAuthError::InvalidRequestParameters)
        );
        assert_eq!(
            exchange_code(
                "http://127.0.0.1:1/token",
                "123456789.apps.googleusercontent.com",
                "",
                "code",
                "http://127.0.0.1:1234",
                "http://127.0.0.1:1234",
                TEST_VERIFIER,
                &pkce_challenge(TEST_VERIFIER).unwrap(),
                true
            )
            .err()
            .unwrap(),
            OAuthError::InvalidRequestParameters
        );
        assert_eq!(
            validate_form_fields(
                &[
                    ("client_id", "client"),
                    ("client_secret", TEST_CLIENT_SECRET),
                    ("client_id", "second-client"),
                    ("code", "code"),
                    ("code_verifier", TEST_VERIFIER),
                    ("grant_type", "authorization_code"),
                    ("redirect_uri", "http://127.0.0.1:1234"),
                ],
                TokenOperation::AuthorizationCode
            ),
            Err(OAuthError::InvalidRequestParameters)
        );

        let mismatch = exchange_code(
            "http://127.0.0.1:1/token",
            "123456789.apps.googleusercontent.com",
            TEST_CLIENT_SECRET,
            "code",
            "http://127.0.0.1:1234",
            "http://127.0.0.1:1235",
            TEST_VERIFIER,
            &pkce_challenge(TEST_VERIFIER).unwrap(),
            true,
        )
        .err()
        .unwrap();
        assert_eq!(mismatch, OAuthError::InvalidRequestParameters);
    }

    #[test]
    fn request_diagnostics_contain_only_safe_checks_and_lengths() {
        let diagnostics = ExchangeDiagnostics {
            client_id_format_valid: true,
            redirect_uri_matches_authorization: true,
            redirect_uri_is_http_loopback: true,
            redirect_uri_has_port: true,
            client_id_present: true,
            client_secret_present: true,
            code_present: true,
            code_verifier_present: true,
            grant_type_present: true,
            redirect_uri_present: true,
            code_length: 26,
            verifier_length: TEST_VERIFIER.len(),
            authorization_challenge_matches_generated: true,
            verifier_matches_authorization_challenge: true,
        };
        let rendered = format!("{diagnostics:?}");
        assert!(!rendered.contains(TEST_VERIFIER));
        assert!(!rendered.contains("authorization-code"));
        assert!(!rendered.contains("apps.googleusercontent.com"));
        assert!(!rendered.contains(TEST_CLIENT_SECRET));
    }

    #[test]
    fn token_exchange_requires_a_refresh_token() {
        let (endpoint, worker) = mock_endpoint(response(
            200,
            r#"{"access_token":"access","expires_in":3600}"#,
        ));
        let result = exchange_for_test(
            &endpoint,
            "123456789.apps.googleusercontent.com",
            "code",
            "http://127.0.0.1:1",
            TEST_VERIFIER,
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
        let result = exchange_for_test(
            &endpoint,
            "123456789.apps.googleusercontent.com",
            "code",
            "http://127.0.0.1:1",
            TEST_VERIFIER,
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
    fn token_endpoint_timeout_is_distinguished_from_http_rejection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            thread::sleep(Duration::from_millis(150));
        });
        assert_eq!(
            request_with_timeout(&endpoint, "code=secret", Duration::from_millis(25)).unwrap_err(),
            OAuthError::TimedOut
        );
        worker.join().unwrap();
    }

    #[test]
    fn userinfo_accepts_verified_identity_and_discards_unverified_email() {
        let response = |body: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let (endpoint, worker) = mock_get_endpoint(response(
            r#"{"sub":"google-subject-1","email":"person@example.com","email_verified":true}"#,
        ));
        let identity = user_info_at(&endpoint, "access-token").unwrap();
        let request = worker.join().unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer access-token")
        );
        assert_eq!(
            identity,
            GoogleIdentity {
                sub: "google-subject-1".into(),
                email: Some("person@example.com".into())
            }
        );

        let (endpoint, worker) = mock_get_endpoint(response(
            r#"{"sub":"google-subject-2","email":"person@example.com","email_verified":false}"#,
        ));
        let identity = user_info_at(&endpoint, "access-token").unwrap();
        worker.join().unwrap();
        assert_eq!(identity.email, None);
    }

    #[test]
    fn userinfo_rejects_missing_or_invalid_subject_without_echoing_token() {
        let body = r#"{"sub":"","email":"x@example.com"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (endpoint, worker) = mock_get_endpoint(response);
        let error = user_info_at(&endpoint, "secret-access-token").unwrap_err();
        let _ = worker.join().unwrap();
        assert_eq!(error, OAuthError::IdentityValidation);
        assert!(!error.to_string().contains("secret-access-token"));
    }

    #[test]
    fn userinfo_401_and_403_preserve_status_and_safe_provider_code() {
        for (status, category) in [(401, "http_unauthorized"), (403, "http_forbidden")] {
            let (endpoint, worker) = mock_get_endpoint(response(
                status,
                r#"{"error":"insufficient_scope","error_description":"secret detail"}"#,
            ));
            let error = user_info_at(&endpoint, "secret-access-token").unwrap_err();
            let request = worker.join().unwrap();
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer")
            );
            assert_eq!(error.http_status(), Some(status));
            assert_eq!(error.category(), category);
            assert_eq!(error.provider_code(), Some("insufficient_scope"));
            assert!(!error.to_string().contains("secret-access-token"));
            assert!(!error.to_string().contains("secret detail"));
        }
    }

    fn mock_get_endpoint(response: String) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/userinfo", listener.local_addr().unwrap());
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            loop {
                let count = stream.read(&mut chunk).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            stream
                .write_all(response.as_bytes())
                .expect("write mock response");
            String::from_utf8_lossy(&request).into_owned()
        });
        (endpoint, worker)
    }

    #[test]
    fn state_comparison_rejects_different_lengths_and_values() {
        assert!(state_matches("state", "state"));
        assert!(!state_matches("state", "state-long"));
        assert!(!state_matches("state", "other!"));
    }
}
