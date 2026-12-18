// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! OAuth credentials held only in the desktop Secret Service.

use zeroize::Zeroizing;

use super::oauth::TokenSet;

#[cfg(feature = "bhuvi")]
const SERVICE: &str = "isle-bhuvi-google";
#[cfg(not(feature = "bhuvi"))]
const SERVICE: &str = "isle-google";
#[cfg(feature = "bhuvi")]
const CLIENT_SECRET_LABEL: &str = "Isle Bhuvi Google OAuth Client Secret";
#[cfg(not(feature = "bhuvi"))]
const CLIENT_SECRET_LABEL: &str = "Isle Google OAuth Client Secret";
const CLIENT_SECRET_KIND: &str = "oauth-client-secret";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialError {
    KeyringUnavailable,
    InvalidSecret,
    OperationFailed,
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::KeyringUnavailable => "the desktop keyring is unavailable",
            Self::InvalidSecret => "the saved Google credential is invalid",
            Self::OperationFailed => "the desktop keyring could not complete the request",
        })
    }
}

impl std::error::Error for CredentialError {}

/// Stores the OAuth client secret in a separate, instance-scoped Secret Service item.
pub async fn store_client_secret(secret: &str) -> Result<(), CredentialError> {
    if secret.is_empty() || secret.len() > 4096 {
        return Err(CredentialError::InvalidSecret);
    }
    let keyring = keyring().await?;
    let payload = Zeroizing::new(secret.as_bytes().to_vec());
    keyring
        .create_item(
            CLIENT_SECRET_LABEL,
            &client_secret_attributes(),
            oo7::Secret::blob(payload.as_slice()),
            true,
        )
        .await
        .map_err(|_| CredentialError::OperationFailed)
}

/// Reads the OAuth client secret from Secret Service without exposing it through D-Bus.
pub async fn load_client_secret() -> Result<Option<Zeroizing<String>>, CredentialError> {
    let keyring = keyring().await?;
    let items = keyring
        .search_items(&client_secret_attributes())
        .await
        .map_err(|_| CredentialError::OperationFailed)?;
    let Some(item) = items.into_iter().next() else {
        return Ok(None);
    };
    let secret = item
        .secret()
        .await
        .map_err(|_| CredentialError::OperationFailed)?;
    let bytes = Zeroizing::new(secret.as_bytes().to_vec());
    let value =
        std::str::from_utf8(bytes.as_slice()).map_err(|_| CredentialError::InvalidSecret)?;
    if value.is_empty() {
        return Err(CredentialError::InvalidSecret);
    }
    Ok(Some(Zeroizing::new(value.to_owned())))
}

/// Reports whether the Secret Service entry exists, without returning its value.
pub async fn client_secret_configured() -> Result<bool, CredentialError> {
    Ok(load_client_secret().await?.is_some())
}

/// Stores a credential blob under a per-account Secret Service item.
pub async fn store(account_id: &str, tokens: &TokenSet) -> Result<(), CredentialError> {
    let keyring = keyring().await?;
    let attributes = attributes(account_id);
    let payload =
        Zeroizing::new(serde_json::to_vec(tokens).map_err(|_| CredentialError::InvalidSecret)?);
    keyring
        .create_item(
            "Isle Google OAuth",
            &attributes,
            oo7::Secret::blob(payload.as_slice()),
            true,
        )
        .await
        .map_err(|_| CredentialError::OperationFailed)
}

/// Reads a credential blob. `None` means no item exists for the account.
pub async fn load(account_id: &str) -> Result<Option<TokenSet>, CredentialError> {
    let keyring = keyring().await?;
    let attributes = attributes(account_id);
    let items = keyring
        .search_items(&attributes)
        .await
        .map_err(|_| CredentialError::OperationFailed)?;
    let Some(item) = items.into_iter().next() else {
        return Ok(None);
    };
    let secret = item
        .secret()
        .await
        .map_err(|_| CredentialError::OperationFailed)?;
    serde_json::from_slice(secret.as_bytes())
        .map(Some)
        .map_err(|_| CredentialError::InvalidSecret)
}

/// Removes only this account's OAuth credential, never its cached data.
pub async fn remove(account_id: &str) -> Result<(), CredentialError> {
    let keyring = keyring().await?;
    let attributes = attributes(account_id);
    keyring
        .delete(&attributes)
        .await
        .map_err(|_| CredentialError::OperationFailed)
}

async fn keyring() -> Result<oo7::Keyring, CredentialError> {
    oo7::Keyring::new()
        .await
        .map_err(|_| CredentialError::KeyringUnavailable)
}

fn attributes(account_id: &str) -> Vec<(&'static str, &str)> {
    vec![("service", SERVICE), ("account_id", account_id)]
}

fn client_secret_attributes() -> Vec<(&'static str, &'static str)> {
    vec![
        ("service", SERVICE),
        ("credential_type", CLIENT_SECRET_KIND),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyring_service_is_instance_scoped() {
        assert_eq!(
            attributes("account-a"),
            vec![("service", SERVICE), ("account_id", "account-a")]
        );
        #[cfg(feature = "bhuvi")]
        assert_ne!(SERVICE, "isle-google");
        #[cfg(not(feature = "bhuvi"))]
        assert_eq!(SERVICE, "isle-google");
    }

    #[test]
    fn client_secret_has_separate_instance_scoped_attributes() {
        assert_eq!(
            client_secret_attributes(),
            vec![
                ("service", SERVICE),
                ("credential_type", CLIENT_SECRET_KIND)
            ]
        );
        assert_ne!(client_secret_attributes(), attributes("account-a"));
        #[cfg(feature = "bhuvi")]
        assert_eq!(SERVICE, "isle-bhuvi-google");
        #[cfg(not(feature = "bhuvi"))]
        assert_eq!(SERVICE, "isle-google");
    }
}
