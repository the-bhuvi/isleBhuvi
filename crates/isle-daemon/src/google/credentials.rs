// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! OAuth credentials held only in the desktop Secret Service.

use zeroize::Zeroizing;

use super::oauth::TokenSet;

#[cfg(feature = "bhuvi")]
const SERVICE: &str = "isle-bhuvi-google";
#[cfg(not(feature = "bhuvi"))]
const SERVICE: &str = "isle-google";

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
}
