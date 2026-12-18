// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Google account authentication and cached data on D-Bus.

mod calendar_api;
mod credentials;
mod oauth;
mod sync;
mod tasks_api;
mod tasks_sync;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use isle_core::google::{
    GoogleAccount, GoogleCalendar, GoogleData, GoogleTask, GoogleTaskCheckpoint, GoogleTaskList,
};
use log::warn;
use tokio::sync::{Mutex as AsyncMutex, watch};
use zbus::object_server::SignalEmitter;
use zbus::{fdo, interface};
use zeroize::Zeroizing;

use crate::store::Store;

const MAX_AUTH_HISTORY: usize = 16;
const REFRESH_EARLY_MS: i64 = 60_000;

/// Google-specific state, persisted independently from Isle's local calendar and todo files.
pub struct GoogleService {
    data: Mutex<GoogleData>,
    store: Store<GoogleData>,
    authentication: Arc<AsyncMutex<Authentication>>,
    credential_operation: Arc<AsyncMutex<()>>,
    syncing: Arc<AsyncMutex<HashSet<String>>>,
    sync_status: Mutex<HashMap<String, GoogleSyncStatus>>,
    task_syncing: Arc<AsyncMutex<HashSet<String>>>,
    task_sync_status: Mutex<HashMap<String, GoogleTaskSyncStatus>>,
    client_secret_configured: AtomicBool,
}

impl GoogleService {
    /// Loads the Google cache. OAuth credentials remain in Secret Service.
    pub async fn load() -> Self {
        let mut store = Store::new("google");
        let data = store.load();
        let client_secret_configured = match credentials::client_secret_configured().await {
            Ok(configured) => configured,
            Err(error) => {
                warn!("could not read Google client-secret status from Secret Service: {error}");
                false
            }
        };
        Self {
            data: Mutex::new(data),
            store,
            authentication: Arc::default(),
            credential_operation: Arc::default(),
            syncing: Arc::default(),
            sync_status: Mutex::default(),
            task_syncing: Arc::default(),
            task_sync_status: Mutex::default(),
            client_secret_configured: AtomicBool::new(client_secret_configured),
        }
    }

    #[cfg(test)]
    fn at(path: std::path::PathBuf) -> Self {
        let mut store = Store::at(path);
        let data = store.load();
        Self {
            data: Mutex::new(data),
            store,
            authentication: Arc::default(),
            credential_operation: Arc::default(),
            syncing: Arc::default(),
            sync_status: Mutex::default(),
            task_syncing: Arc::default(),
            task_sync_status: Mutex::default(),
            client_secret_configured: AtomicBool::new(false),
        }
    }

    async fn begin_authentication(
        &self,
        client_id: &str,
        target_account_id: Option<&str>,
        connection: &zbus::Connection,
        emitter: &SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        oauth::validate_client_id(client_id)
            .map_err(|error| fdo::Error::InvalidArgs(error.public_message().into()))?;
        if target_account_id.is_some_and(|id| !self.account_exists(id)) {
            return Err(fdo::Error::InvalidArgs(
                AccountLinkError::MissingAccount.public_message().into(),
            ));
        }
        let attempt_id = oauth::new_attempt_id()
            .map_err(|error| fdo::Error::Failed(error.public_message().into()))?;
        let (cancel, cancellation) = watch::channel(false);
        let progress = status(&attempt_id, "pending", None);
        {
            let mut authentication = self.authentication.lock().await;
            if authentication.active.is_some() || !authentication.insert(progress.clone(), cancel) {
                return Err(fdo::Error::LimitsExceeded(
                    "a Google authentication attempt is already running".into(),
                ));
            }
        }
        if emit_authentication(emitter, &progress).await.is_err() {
            update_authentication(
                &self.authentication,
                connection,
                status(
                    &attempt_id,
                    "failed",
                    Some("Could not publish Google authentication status.".into()),
                ),
            )
            .await;
            return Err(fdo::Error::Failed(
                "could not publish authentication status".into(),
            ));
        }
        tokio::spawn(run_authentication(
            connection.clone(),
            self.authentication.clone(),
            self.credential_operation.clone(),
            attempt_id.clone(),
            client_id.to_owned(),
            target_account_id.map(str::to_owned),
            cancellation,
        ));
        Ok(attempt_id)
    }

    fn account_exists(&self, account_id: &str) -> bool {
        if !valid_account_id(account_id) {
            return false;
        }
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        data.accounts.iter().any(|account| account.id == account_id)
    }

    fn active_google_account_id(&self) -> Option<String> {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_account_id
            .clone()
    }

    /// A copy of the cached Google data for in-process readers such as the assistant's agenda.
    /// OAuth credentials are kept in Secret Service and are not part of this snapshot.
    pub fn assistant_data(&self) -> GoogleData {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn select_active_google_account(
        &self,
        account_id: Option<&str>,
    ) -> Result<bool, ActiveAccountError> {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if account_id.is_some_and(|id| {
            !valid_account_id(id) || !data.accounts.iter().any(|account| account.id == id)
        }) {
            return Err(ActiveAccountError::InvalidAccount);
        }
        let selected = account_id.map(str::to_owned);
        if data.active_account_id == selected {
            return Ok(false);
        }
        let mut updated = data.clone();
        updated.active_account_id = selected;
        self.store
            .save_now_checked(&updated)
            .map_err(|_| ActiveAccountError::PersistenceFailed)?;
        *data = updated;
        Ok(true)
    }

    fn clear_active_account(&self, account_id: &str) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if data.active_account_id.as_deref() != Some(account_id) {
            return false;
        }
        data.active_account_id = None;
        self.store.save(&data);
        true
    }

    fn add_authenticated_account(
        &self,
        account_id: &str,
        identity: &oauth::GoogleIdentity,
    ) -> Result<bool, AccountLinkError> {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let active_changed = data.active_account_id.is_none();
        let mut updated = data.clone();
        let Some(existing) = updated
            .accounts
            .iter()
            .find(|account| account.id == account_id)
        else {
            if updated
                .accounts
                .iter()
                .any(|account| account.google_sub.as_deref() == Some(identity.sub.as_str()))
            {
                return Err(AccountLinkError::DuplicateIdentity);
            }
            let account = GoogleAccount {
                id: account_id.to_owned(),
                google_sub: Some(identity.sub.clone()),
                email: identity.email.clone(),
                connected: true,
                ..GoogleAccount::default()
            };
            updated.accounts.push(account);
            if active_changed {
                updated.active_account_id = Some(account_id.to_owned());
            }
            self.store
                .save_now_checked(&updated)
                .map_err(|_| AccountLinkError::PersistenceFailed)?;
            *data = updated;
            return Ok(active_changed);
        };
        if existing
            .google_sub
            .as_deref()
            .is_some_and(|sub| sub != identity.sub.as_str())
        {
            return Err(AccountLinkError::IdentityMismatch);
        }
        if updated.accounts.iter().any(|account| {
            account.id != account_id && account.google_sub.as_deref() == Some(identity.sub.as_str())
        }) {
            return Err(AccountLinkError::DuplicateIdentity);
        }
        let account = updated
            .accounts
            .iter_mut()
            .find(|account| account.id == account_id)
            .expect("account was checked above");
        account.google_sub = Some(identity.sub.clone());
        if identity.email.is_some() {
            account.email.clone_from(&identity.email);
        }
        account.connected = true;
        if active_changed {
            updated.active_account_id = Some(account_id.to_owned());
        }
        self.store
            .save_now_checked(&updated)
            .map_err(|_| AccountLinkError::PersistenceFailed)?;
        *data = updated;
        Ok(active_changed)
    }

    fn mark_disconnected(&self, account_id: &str) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(account) = data
            .accounts
            .iter_mut()
            .find(|account| account.id == account_id)
        else {
            return false;
        };
        if account.connected {
            account.connected = false;
            self.store.save(&data);
        }
        true
    }

    fn account_connected(&self, account_id: &str) -> bool {
        if !valid_account_id(account_id) {
            return false;
        }
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        data.active_account_id.as_deref() == Some(account_id)
            && data
                .accounts
                .iter()
                .any(|account| account.id == account_id && account.connected)
    }

    fn account_ids(&self) -> Vec<String> {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        data.active_account_id
            .as_deref()
            .and_then(|id| {
                data.accounts
                    .iter()
                    .find(|account| account.id == id && account.connected)
            })
            .map(|account| vec![account.id.clone()])
            .unwrap_or_default()
    }

    fn sync_token(&self, account_id: &str, key: &str) -> Option<String> {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .accounts
            .iter()
            .find(|account| account.id == account_id)?
            .sync_tokens
            .get(key)
            .cloned()
    }

    fn task_checkpoint(&self, account_id: &str, list_id: &str) -> Option<GoogleTaskCheckpoint> {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .accounts
            .iter()
            .find(|account| account.id == account_id)?
            .task_checkpoints
            .get(list_id)
            .cloned()
    }

    fn selected_task_lists(&self, account_id: &str) -> Vec<GoogleTaskList> {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .task_lists
            .iter()
            .filter(|list| list.account_id == account_id && list.selected)
            .cloned()
            .collect()
    }

    fn has_task_list(&self, account_id: &str, list_id: &str) -> bool {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .task_lists
            .iter()
            .any(|list| list.account_id == account_id && list.id == list_id)
    }

    fn validate_task_list(&self, account_id: &str, list_id: &str) -> fdo::Result<()> {
        self.validate_task_list_account(account_id)?;
        if !self.has_task_list(account_id, list_id) {
            return Err(fdo::Error::InvalidArgs(
                "Google task list is not available".into(),
            ));
        }
        Ok(())
    }

    fn validate_task_list_account(&self, account_id: &str) -> fdo::Result<()> {
        if !self.account_connected(account_id) {
            return Err(fdo::Error::InvalidArgs(
                "Google account is not connected".into(),
            ));
        }
        Ok(())
    }

    fn task_move_is_valid(
        &self,
        account_id: &str,
        list_id: &str,
        task_id: &str,
        parent_id: Option<&str>,
        previous_id: Option<&str>,
    ) -> bool {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if parent_id.is_some_and(|parent| {
            parent == task_id
                || !data.tasks.iter().any(|task| {
                    task.account_id == account_id
                        && task.task_list_id == list_id
                        && task.id == parent
                        && !task.hidden
                })
        }) {
            return false;
        }
        if previous_id.is_some_and(|previous| {
            !data.tasks.iter().any(|task| {
                task.account_id == account_id
                    && task.task_list_id == list_id
                    && task.id == previous
                    && task.parent_id.as_deref() == parent_id
                    && !task.hidden
            })
        }) {
            return false;
        }
        if data.tasks.iter().any(|task| {
            task.account_id == account_id
                && task.task_list_id == list_id
                && task.id == task_id
                && task.completed
                && task.hidden
        }) && (parent_id.is_some() || previous_id.is_some())
        {
            return false;
        }
        let mut ancestor = parent_id;
        while let Some(parent) = ancestor {
            if parent == task_id {
                return false;
            }
            ancestor = data
                .tasks
                .iter()
                .find(|task| {
                    task.account_id == account_id
                        && task.task_list_id == list_id
                        && task.id == parent
                })
                .and_then(|task| task.parent_id.as_deref());
        }
        data.tasks.iter().any(|task| {
            task.account_id == account_id && task.task_list_id == list_id && task.id == task_id
        })
    }
    fn apply_task_lists(&self, account_id: &str, lists: Vec<GoogleTaskList>) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if !data
            .accounts
            .iter()
            .any(|account| account.id == account_id && account.connected)
            || !tasks_sync::apply_task_lists(&mut data, account_id, lists)
        {
            return false;
        }
        self.store.save(&data);
        true
    }

    fn apply_tasks(&self, account_id: &str, list_id: &str, batch: tasks_sync::SyncBatch) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if !tasks_sync::apply_tasks(&mut data, account_id, list_id, batch) {
            return false;
        }
        self.store.save(&data);
        true
    }

    fn select_task_list(&self, account_id: &str, list_id: &str, selected: bool) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if data.active_account_id.as_deref() != Some(account_id)
            || !data
                .accounts
                .iter()
                .any(|account| account.id == account_id && account.connected)
        {
            return false;
        }
        if !data
            .task_lists
            .iter()
            .any(|list| list.account_id == account_id && list.id == list_id)
        {
            return false;
        }
        let fallback_id = data
            .task_lists
            .iter()
            .find(|list| list.account_id == account_id && list.id != list_id)
            .map(|list| list.id.clone());
        let selected_id = if selected {
            Some(list_id)
        } else {
            fallback_id.as_deref()
        };
        let mut changed = false;
        for list in data
            .task_lists
            .iter_mut()
            .filter(|list| list.account_id == account_id)
        {
            let should_select = selected_id == Some(list.id.as_str());
            if list.selected != should_select {
                list.selected = should_select;
                changed = true;
            }
        }
        if changed {
            self.store.save(&data);
        }
        true
    }

    fn upsert_task_list(&self, mut list: GoogleTaskList) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if !data
            .accounts
            .iter()
            .any(|account| account.id == list.account_id && account.connected)
        {
            return false;
        }
        if list.selected {
            for existing in data
                .task_lists
                .iter_mut()
                .filter(|item| item.account_id == list.account_id)
            {
                existing.selected = false;
            }
        } else if !data
            .task_lists
            .iter()
            .any(|item| item.account_id == list.account_id && item.selected)
        {
            list.selected = true;
        }
        data.task_lists
            .retain(|existing| existing.account_id != list.account_id || existing.id != list.id);
        data.task_lists.push(list);
        self.store.save(&data);
        true
    }

    fn remove_task_list(&self, account_id: &str, list_id: &str) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let had_list = data
            .task_lists
            .iter()
            .any(|list| list.account_id == account_id && list.id == list_id);
        if !had_list {
            return false;
        }
        data.task_lists
            .retain(|list| list.account_id != account_id || list.id != list_id);
        data.tasks
            .retain(|task| task.account_id != account_id || task.task_list_id != list_id);
        if let Some(account) = data
            .accounts
            .iter_mut()
            .find(|account| account.id == account_id)
        {
            account.task_checkpoints.remove(list_id);
        }
        if !data
            .task_lists
            .iter()
            .any(|list| list.account_id == account_id && list.selected)
            && let Some(next) = data
                .task_lists
                .iter_mut()
                .find(|list| list.account_id == account_id)
        {
            next.selected = true;
        }
        self.store.save(&data);
        true
    }

    fn account_has_task(&self, account_id: &str, list_id: &str, task_id: &str) -> bool {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tasks
            .iter()
            .any(|task| {
                task.account_id == account_id && task.task_list_id == list_id && task.id == task_id
            })
    }

    fn apply_task(&self, task: GoogleTask) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if !data
            .accounts
            .iter()
            .any(|account| account.id == task.account_id && account.connected)
        {
            return false;
        }
        tasks_sync::upsert_task(&mut data.tasks, task);
        self.store.save(&data);
        true
    }

    fn remove_task(&self, account_id: &str, list_id: &str, task_id: &str) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if !data
            .accounts
            .iter()
            .any(|account| account.id == account_id && account.connected)
            || !tasks_sync::remove_task(&mut data, account_id, list_id, task_id)
        {
            return false;
        }
        self.store.save(&data);
        true
    }

    fn selected_calendars(&self, account_id: &str) -> Vec<GoogleCalendar> {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calendars
            .iter()
            .filter(|calendar| calendar.account_id == account_id && calendar.selected)
            .cloned()
            .collect()
    }

    fn apply_calendars(
        &self,
        account_id: &str,
        batch: sync::SyncBatch<calendar_api::CalendarChange>,
    ) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if !data
            .accounts
            .iter()
            .any(|account| account.id == account_id && account.connected)
        {
            return false;
        }
        if !sync::apply_calendars(&mut data, account_id, batch) {
            return false;
        }
        self.store.save(&data);
        true
    }

    fn apply_events(
        &self,
        account_id: &str,
        calendar_id: &str,
        batch: sync::SyncBatch<calendar_api::EventChange>,
    ) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if !data
            .accounts
            .iter()
            .any(|account| account.id == account_id && account.connected)
        {
            return false;
        }
        if !sync::apply_events(&mut data, account_id, calendar_id, batch) {
            return false;
        }
        self.store.save(&data);
        true
    }

    fn set_sync_status(&self, status: GoogleSyncStatus) {
        self.sync_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(status.account_id.clone(), status);
    }

    fn sync_status_json(&self) -> String {
        let mut statuses: Vec<_> = self
            .sync_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        statuses.sort_by(|left, right| left.account_id.cmp(&right.account_id));
        serde_json::to_string(&statuses).unwrap_or_else(|_| "[]".into())
    }

    fn task_sync_status_json(&self) -> String {
        let mut statuses: Vec<_> = self
            .task_sync_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        statuses.sort_by(|left, right| left.account_id.cmp(&right.account_id));
        serde_json::to_string(&statuses).unwrap_or_else(|_| "[]".into())
    }

    async fn notify_section_changed(
        &self,
        section: &str,
        emitter: &SignalEmitter<'_>,
    ) -> zbus::Result<()> {
        match section {
            "accounts" => self.accounts_changed(emitter).await?,
            "active_account_id" => self.active_account_id_changed(emitter).await?,
            "client_secret_configured" => self.client_secret_configured_changed(emitter).await?,
            "calendars" => self.calendars_changed(emitter).await?,
            "events" => self.events_changed(emitter).await?,
            "sync_status" => self.sync_status_changed(emitter).await?,
            "task_lists" => self.task_lists_changed(emitter).await?,
            "tasks" => self.tasks_changed(emitter).await?,
            "task_sync_status" => self.task_sync_status_changed(emitter).await?,
            _ => {}
        }
        Self::changed(emitter, section).await
    }

    async fn notify_accounts_changed(&self, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
        self.notify_section_changed("accounts", emitter).await
    }
}

fn valid_account_id(account_id: &str) -> bool {
    !account_id.is_empty()
        && account_id.len() <= 128
        && account_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountLinkError {
    MissingAccount,
    IdentityMismatch,
    DuplicateIdentity,
    PersistenceFailed,
}

#[derive(Debug)]
enum AuthenticationCommitError {
    CredentialStorage(credentials::CredentialError),
    AccountLink(AccountLinkError),
}

impl AuthenticationCommitError {
    fn stage(&self) -> &'static str {
        match self {
            Self::CredentialStorage(_) => "credential_storage",
            Self::AccountLink(AccountLinkError::PersistenceFailed) => "account_persistence",
            Self::AccountLink(_) => "account_linking",
        }
    }

    fn category(&self) -> &'static str {
        match self {
            Self::CredentialStorage(_) => "secret_service_write_failed",
            Self::AccountLink(error) => error.category(),
        }
    }

    fn public_message(&self) -> String {
        match self {
            Self::CredentialStorage(error) => error.to_string(),
            Self::AccountLink(error) => error.public_message().to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveAccountError {
    InvalidAccount,
    PersistenceFailed,
}

async fn store_credentials_and_link<F>(
    service: &GoogleService,
    account_id: &str,
    identity: &oauth::GoogleIdentity,
    tokens: oauth::TokenSet,
    store_credentials: F,
) -> Result<bool, AuthenticationCommitError>
where
    F: FnOnce(
        String,
        oauth::TokenSet,
    ) -> Pin<
        Box<dyn Future<Output = Result<(), credentials::CredentialError>> + Send + 'static>,
    >,
{
    store_credentials(account_id.to_owned(), tokens)
        .await
        .map_err(AuthenticationCommitError::CredentialStorage)?;
    service
        .add_authenticated_account(account_id, identity)
        .map_err(AuthenticationCommitError::AccountLink)
}

impl AccountLinkError {
    fn public_message(self) -> &'static str {
        match self {
            Self::MissingAccount => "The Google account to reauthorize no longer exists.",
            Self::IdentityMismatch => {
                "The signed-in Google account does not match the account being reauthorized."
            }
            Self::DuplicateIdentity => {
                "This Google account is already linked to another Isle account."
            }
            Self::PersistenceFailed => {
                "Isle could not save the Google account state. The previous account and cache were kept."
            }
        }
    }

    fn category(self) -> &'static str {
        match self {
            Self::MissingAccount => "account_missing",
            Self::IdentityMismatch => "identity_mismatch",
            Self::DuplicateIdentity => "duplicate_identity",
            Self::PersistenceFailed => "google_store_write_failed",
        }
    }
}

fn resolve_account_id(
    data: &GoogleData,
    target_account_id: Option<&str>,
    identity: &oauth::GoogleIdentity,
    new_account_id: &str,
) -> Result<String, AccountLinkError> {
    if let Some(target_id) = target_account_id {
        let account = data
            .accounts
            .iter()
            .find(|account| account.id == target_id)
            .ok_or(AccountLinkError::MissingAccount)?;
        if account
            .google_sub
            .as_deref()
            .is_some_and(|sub| sub != identity.sub.as_str())
        {
            return Err(AccountLinkError::IdentityMismatch);
        }
        if data.accounts.iter().any(|other| {
            other.id != target_id && other.google_sub.as_deref() == Some(identity.sub.as_str())
        }) {
            return Err(AccountLinkError::DuplicateIdentity);
        }
        return Ok(target_id.to_owned());
    }

    if let Some(account) = data
        .accounts
        .iter()
        .find(|account| account.google_sub.as_deref() == Some(identity.sub.as_str()))
    {
        return Ok(account.id.clone());
    }
    if !valid_account_id(new_account_id)
        || data
            .accounts
            .iter()
            .any(|account| account.id == new_account_id)
    {
        return Err(AccountLinkError::DuplicateIdentity);
    }
    Ok(new_account_id.to_owned())
}

#[derive(Debug, Clone, serde::Serialize)]
struct GoogleSyncStatus {
    account_id: String,
    state: String,
    last_success_ms: Option<i64>,
    synced_calendars: usize,
    error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct GoogleTaskSyncStatus {
    account_id: String,
    state: String,
    last_success_ms: Option<i64>,
    synced_task_lists: usize,
    error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct AuthenticationStatus {
    attempt_id: String,
    state: String,
    message: Option<String>,
    account_id: Option<String>,
    stage: Option<String>,
    category: Option<String>,
    http_status: Option<u16>,
    provider_code: Option<String>,
    provider_description: Option<String>,
}

#[derive(Default)]
struct Authentication {
    active: Option<String>,
    statuses: HashMap<String, AuthenticationStatus>,
    order: Vec<String>,
    cancellations: HashMap<String, watch::Sender<bool>>,
}

impl Authentication {
    fn insert(&mut self, status: AuthenticationStatus, cancellation: watch::Sender<bool>) -> bool {
        if self.active.is_some() {
            return false;
        }
        let id = status.attempt_id.clone();
        self.order.push(id.clone());
        self.statuses.insert(id.clone(), status);
        self.cancellations.insert(id.clone(), cancellation);
        self.active = Some(id);
        while self.order.len() > MAX_AUTH_HISTORY {
            let old = self.order.remove(0);
            self.statuses.remove(&old);
            self.cancellations.remove(&old);
        }
        true
    }

    fn update(&mut self, status: AuthenticationStatus) {
        let id = status.attempt_id.clone();
        if status.state != "pending" && self.active.as_deref() == Some(id.as_str()) {
            self.active = None;
            self.cancellations.remove(&id);
        }
        self.statuses.insert(id, status);
    }
}

fn status(attempt_id: &str, state: &str, message: Option<String>) -> AuthenticationStatus {
    AuthenticationStatus {
        attempt_id: attempt_id.to_owned(),
        state: state.to_owned(),
        message,
        account_id: None,
        stage: None,
        category: None,
        http_status: None,
        provider_code: None,
        provider_description: None,
    }
}

fn oauth_status(attempt_id: &str, state: &str, error: oauth::OAuthError) -> AuthenticationStatus {
    let stage = error.stage();
    let category = error.category();
    let http_status = error.http_status();
    let provider_code = error.provider_code();
    let provider_description = error.provider_description();
    let mut details = format!("{stage}: {category}");
    if let Some(http_status) = http_status {
        details.push_str(&format!(" · HTTP {http_status}"));
    }
    if let Some(provider_code) = provider_code {
        details.push_str(&format!(" · {provider_code}"));
    }
    if let Some(provider_description) = provider_description {
        details.push_str(&format!(" · {provider_description}"));
    }
    let mut progress = status(
        attempt_id,
        state,
        Some(format!("{} [{details}]", error.public_message())),
    );
    progress.stage = Some(stage.into());
    progress.category = Some(category.into());
    progress.http_status = http_status;
    progress.provider_code = provider_code.map(str::to_owned);
    progress.provider_description = provider_description.map(str::to_owned);
    progress
}

fn stage_failure_status(
    attempt_id: &str,
    stage: &str,
    category: &str,
    message: impl Into<String>,
) -> AuthenticationStatus {
    let message = message.into();
    let mut progress = status(
        attempt_id,
        "failed",
        Some(format!("{message} [{stage}: {category}]")),
    );
    progress.stage = Some(stage.into());
    progress.category = Some(category.into());
    progress
}

async fn update_authentication(
    authentication: &AsyncMutex<Authentication>,
    connection: &zbus::Connection,
    progress: AuthenticationStatus,
) {
    let json = serde_json::to_string(&progress).unwrap_or_else(|_| "{}".into());
    let attempt_id = progress.attempt_id.clone();
    {
        let mut authentication = authentication.lock().await;
        authentication.update(progress);
    }
    if let Ok(emitter) = SignalEmitter::new(connection, crate::OBJECT_PATH)
        && let Err(_err) = GoogleService::authentication_changed(&emitter, &attempt_id, &json).await
    {
        warn!("could not send a Google authentication status signal");
    }
}

async fn run_authentication(
    connection: zbus::Connection,
    authentication: Arc<AsyncMutex<Authentication>>,
    credential_operation: Arc<AsyncMutex<()>>,
    attempt_id: String,
    client_id: String,
    target_account_id: Option<String>,
    mut cancellation: watch::Receiver<bool>,
) {
    let client_secret = match credentials::load_client_secret().await {
        Ok(Some(secret)) => secret,
        Ok(None) => {
            update_authentication(
                &authentication,
                &connection,
                stage_failure_status(
                    &attempt_id,
                    "client_secret_configuration",
                    "missing_client_secret",
                    "Set the Google OAuth Desktop client secret in Isle Preferences before connecting an account.",
                ),
            )
            .await;
            return;
        }
        Err(error) => {
            update_authentication(
                &authentication,
                &connection,
                stage_failure_status(
                    &attempt_id,
                    "client_secret_configuration",
                    "secret_service_read_failed",
                    error.to_string(),
                ),
            )
            .await;
            return;
        }
    };
    let tokens = match oauth::authorize(
        &client_id,
        client_secret.as_str(),
        &oauth::DEFAULT_SCOPES,
        &mut cancellation,
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(error) => {
            let state = if matches!(
                &error,
                oauth::OAuthError::Cancelled | oauth::OAuthError::AccessDenied
            ) {
                "cancelled"
            } else {
                "failed"
            };
            update_authentication(
                &authentication,
                &connection,
                oauth_status(&attempt_id, state, error),
            )
            .await;
            return;
        }
    };
    drop(client_secret);

    let identity = match oauth::user_info(&tokens.access_token).await {
        Ok(identity) => identity,
        Err(error) => {
            update_authentication(
                &authentication,
                &connection,
                oauth_status(&attempt_id, "failed", error),
            )
            .await;
            return;
        }
    };
    let new_account_id = if target_account_id.is_none() {
        match oauth::new_account_id() {
            Ok(id) => id,
            Err(error) => {
                update_authentication(
                    &authentication,
                    &connection,
                    oauth_status(&attempt_id, "failed", error),
                )
                .await;
                return;
            }
        }
    } else {
        String::new()
    };
    let interface = match connection
        .object_server()
        .interface::<_, GoogleService>(crate::OBJECT_PATH)
        .await
    {
        Ok(interface) => interface,
        Err(_) => {
            update_authentication(
                &authentication,
                &connection,
                stage_failure_status(
                    &attempt_id,
                    "account_linking",
                    "daemon_unavailable",
                    "The Isle daemon could not finish connecting the account.",
                ),
            )
            .await;
            return;
        }
    };
    let service = interface.get().await;
    let resolved = {
        let data = service.data.lock().unwrap_or_else(PoisonError::into_inner);
        resolve_account_id(
            &data,
            target_account_id.as_deref(),
            &identity,
            &new_account_id,
        )
        .map(|account_id| account_id)
    };
    let account_id = match resolved {
        Ok(account_id) => account_id,
        Err(error) => {
            update_authentication(
                &authentication,
                &connection,
                stage_failure_status(
                    &attempt_id,
                    "account_linking",
                    error.category(),
                    error.public_message(),
                ),
            )
            .await;
            return;
        }
    };
    let _credential_operation = credential_operation.lock().await;
    let previous_tokens = match credentials::load(&account_id).await {
        Ok(tokens) => tokens,
        Err(error) => {
            update_authentication(
                &authentication,
                &connection,
                stage_failure_status(
                    &attempt_id,
                    "credential_storage",
                    "secret_service_read_failed",
                    error.to_string(),
                ),
            )
            .await;
            return;
        }
    };
    let active_changed = match store_credentials_and_link(
        &service,
        &account_id,
        &identity,
        tokens,
        |account_id, tokens| {
            Box::pin(async move { credentials::store(&account_id, &tokens).await })
        },
    )
    .await
    {
        Ok(active_changed) => active_changed,
        Err(error) => {
            if matches!(&error, AuthenticationCommitError::AccountLink(_)) {
                let rollback = if let Some(previous_tokens) = &previous_tokens {
                    credentials::store(&account_id, previous_tokens).await
                } else {
                    credentials::remove(&account_id).await
                };
                if rollback.is_err() {
                    warn!(
                        "could not restore the previous Google credential after account linking failed"
                    );
                }
            }
            update_authentication(
                &authentication,
                &connection,
                stage_failure_status(
                    &attempt_id,
                    error.stage(),
                    error.category(),
                    error.public_message(),
                ),
            )
            .await;
            return;
        }
    };
    drop(_credential_operation);
    let emitter = interface.signal_emitter().clone();
    if let Err(_err) = service.notify_accounts_changed(&emitter).await {
        warn!("could not send a Google account change signal");
    }
    if active_changed
        && let Err(_err) = service
            .notify_section_changed("active_account_id", &emitter)
            .await
    {
        warn!("could not send a Google active-account change signal");
    }
    if service.active_google_account_id().as_deref() == Some(account_id.as_str()) {
        let _ = service.refresh_calendars(&connection).await;
        let _ = service.refresh_tasks(&connection).await;
    }

    let mut progress = status(&attempt_id, "connected", None);
    progress.account_id = Some(account_id);
    update_authentication(&authentication, &connection, progress).await;
}

async fn disconnect_account(
    service: &GoogleService,
    account_id: &str,
    emitter: &SignalEmitter<'_>,
) -> fdo::Result<()> {
    let _credential_operation = service.credential_operation.lock().await;
    if !service.account_exists(account_id) {
        return Err(fdo::Error::InvalidArgs(format!(
            "no Google account with id `{account_id}`"
        )));
    }

    match credentials::load(account_id).await {
        Ok(Some(tokens)) => {
            let revoked = oauth::revoke(tokens).await;
            let removed = credentials::remove(account_id).await;
            service.mark_disconnected(account_id);
            let active_changed = service.clear_active_account(account_id);
            service.notify_accounts_changed(emitter).await?;
            if active_changed {
                service
                    .notify_section_changed("active_account_id", emitter)
                    .await?;
            }
            removed.map_err(|error| fdo::Error::Failed(error.to_string()))?;
            revoked.map_err(|error| {
                fdo::Error::Failed(format!(
                    "Account disconnected and its local credential was removed, but Google revocation failed: {}",
                    error.public_message()
                ))
            })?;
        }
        Ok(None) => {
            service.mark_disconnected(account_id);
            let active_changed = service.clear_active_account(account_id);
            service.notify_accounts_changed(emitter).await?;
            if active_changed {
                service
                    .notify_section_changed("active_account_id", emitter)
                    .await?;
            }
        }
        Err(error) => {
            service.mark_disconnected(account_id);
            let active_changed = service.clear_active_account(account_id);
            service.notify_accounts_changed(emitter).await?;
            if active_changed {
                service
                    .notify_section_changed("active_account_id", emitter)
                    .await?;
            }
            return Err(fdo::Error::Failed(format!(
                "Account disconnected locally, but its keyring credential could not be checked: {error}"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AccessTokenError {
    Missing,
    MissingClientSecret,
    Keyring(credentials::CredentialError),
    OAuth(oauth::OAuthError),
    ReauthorizationRequired,
}

impl AccessTokenError {
    fn public_message(&self) -> &'static str {
        match self {
            Self::Missing => "Google credentials are missing; reconnect the account.",
            Self::MissingClientSecret => {
                "Set the Google OAuth Desktop client secret in Isle Preferences before refreshing this account."
            }
            Self::Keyring(error) => match error {
                credentials::CredentialError::KeyringUnavailable => {
                    "The desktop keyring is unavailable; cached events are unchanged."
                }
                credentials::CredentialError::InvalidSecret => {
                    "The saved Google credential is invalid; reconnect the account."
                }
                credentials::CredentialError::OperationFailed => {
                    "The desktop keyring could not complete the request."
                }
            },
            Self::OAuth(error) => error.public_message(),
            Self::ReauthorizationRequired => "Google authorization expired; reconnect the account.",
        }
    }

    fn requires_reauthorization(&self) -> bool {
        matches!(self, Self::ReauthorizationRequired)
    }
}

#[derive(Debug, Clone)]
enum TaskCallError {
    Access(AccessTokenError),
    Api(tasks_api::ApiError),
}

impl TaskCallError {
    fn public_message(&self) -> &'static str {
        match self {
            Self::Access(error) => error.public_message(),
            Self::Api(error) => error.public_message(),
        }
    }

    fn into_dbus(self) -> fdo::Error {
        match self {
            Self::Api(tasks_api::ApiError::InvalidInput) => {
                fdo::Error::InvalidArgs(self.public_message().into())
            }
            _ => fdo::Error::Failed(self.public_message().into()),
        }
    }

    fn requires_reauthorization(&self) -> bool {
        matches!(self, Self::Access(error) if error.requires_reauthorization())
    }
}

type TaskApiFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, tasks_api::ApiError>> + Send + 'a>>;

/// Executes one Tasks request and refreshes an expired access token once.
async fn call_tasks_api<T, F>(
    account_id: &str,
    credential_operation: &AsyncMutex<()>,
    operation: F,
) -> Result<T, TaskCallError>
where
    T: Send + 'static,
    F: for<'a> Fn(&'a str) -> TaskApiFuture<'a, T>,
{
    let access = access_token(account_id, credential_operation, false)
        .await
        .map_err(TaskCallError::Access)?;
    match operation(&access).await {
        Ok(result) => Ok(result),
        Err(tasks_api::ApiError::Unauthorized) => {
            let access = access_token(account_id, credential_operation, true)
                .await
                .map_err(TaskCallError::Access)?;
            operation(&access).await.map_err(TaskCallError::Api)
        }
        Err(error) => Err(TaskCallError::Api(error)),
    }
}

async fn access_token(
    account_id: &str,
    credential_operation: &AsyncMutex<()>,
    force_refresh: bool,
) -> Result<Zeroizing<String>, AccessTokenError> {
    let _operation = credential_operation.lock().await;
    let tokens = credentials::load(account_id)
        .await
        .map_err(AccessTokenError::Keyring)?
        .ok_or(AccessTokenError::Missing)?;
    if !force_refresh
        && tokens.expires_at_ms > crate::clock::now_ms().saturating_add(REFRESH_EARLY_MS)
    {
        return Ok(Zeroizing::new(tokens.access_token.clone()));
    }
    let client_secret = credentials::load_client_secret()
        .await
        .map_err(AccessTokenError::Keyring)?
        .ok_or(AccessTokenError::MissingClientSecret)?;
    match oauth::refresh(tokens, client_secret).await {
        Ok(tokens) => {
            let access = Zeroizing::new(tokens.access_token.clone());
            credentials::store(account_id, &tokens)
                .await
                .map_err(AccessTokenError::Keyring)?;
            Ok(access)
        }
        Err(error) if error.requires_reauthorization() => {
            credentials::remove(account_id)
                .await
                .map_err(AccessTokenError::Keyring)?;
            Err(AccessTokenError::ReauthorizationRequired)
        }
        Err(error) => Err(AccessTokenError::OAuth(error)),
    }
}

async fn run_calendar_sync(
    connection: zbus::Connection,
    account_id: String,
    api: calendar_api::CalendarApi,
) {
    let interface = match connection
        .object_server()
        .interface::<_, GoogleService>(crate::OBJECT_PATH)
        .await
    {
        Ok(interface) => interface,
        Err(_) => return,
    };
    let (credential_operation, calendar_list_token) = {
        let service = interface.get().await;
        if !service.account_connected(&account_id) {
            update_sync_status(
                &connection,
                &account_id,
                "disconnected",
                None,
                0,
                Some("Google account is disconnected.".into()),
                false,
            )
            .await;
            return;
        }
        (
            service.credential_operation.clone(),
            service.sync_token(&account_id, "calendar-list"),
        )
    };

    let mut access = match access_token(&account_id, &credential_operation, false).await {
        Ok(access) => access,
        Err(error) => {
            if error.requires_reauthorization() {
                mark_account_disconnected(&connection, &account_id).await;
            }
            update_sync_status(
                &connection,
                &account_id,
                if error.requires_reauthorization() {
                    "needs_reauthorization"
                } else {
                    "error"
                },
                None,
                0,
                Some(error.public_message().into()),
                false,
            )
            .await;
            return;
        }
    };

    let calendar_batch =
        match sync::fetch_calendars(&api, &account_id, &access, calendar_list_token.as_deref())
            .await
        {
            Ok(batch) => batch,
            Err(calendar_api::ApiError::Unauthorized) => {
                access = match access_token(&account_id, &credential_operation, true).await {
                    Ok(access) => access,
                    Err(error) => {
                        finish_sync_error(&connection, &account_id, error, 0).await;
                        return;
                    }
                };
                match sync::fetch_calendars(
                    &api,
                    &account_id,
                    &access,
                    calendar_list_token.as_deref(),
                )
                .await
                {
                    Ok(batch) => batch,
                    Err(error) => {
                        update_sync_status(
                            &connection,
                            &account_id,
                            "error",
                            None,
                            0,
                            Some(error.public_message().into()),
                            false,
                        )
                        .await;
                        return;
                    }
                }
            }
            Err(error) => {
                update_sync_status(
                    &connection,
                    &account_id,
                    "error",
                    None,
                    0,
                    Some(error.public_message().into()),
                    false,
                )
                .await;
                return;
            }
        };

    let calendars_applied = {
        let service = interface.get().await;
        if service.apply_calendars(&account_id, calendar_batch) {
            let emitter = interface.signal_emitter().clone();
            if let Err(_err) = service.notify_section_changed("calendars", &emitter).await {
                warn!("could not publish synchronized Google calendars");
            }
            true
        } else {
            false
        }
    };
    if !calendars_applied {
        update_disconnected_sync(&connection, &account_id, 0).await;
        return;
    }

    let calendars = interface.get().await.selected_calendars(&account_id);
    let mut synced = 0;
    let mut first_error = None;
    for calendar in calendars {
        if !interface.get().await.account_connected(&account_id) {
            update_disconnected_sync(&connection, &account_id, synced).await;
            return;
        }
        let event_token = interface
            .get()
            .await
            .sync_token(&account_id, &sync::event_sync_key(&calendar.id));
        let batch = match sync::fetch_events(
            &api,
            &account_id,
            &calendar.id,
            &access,
            event_token.as_deref(),
        )
        .await
        {
            Ok(batch) => batch,
            Err(calendar_api::ApiError::Unauthorized) => {
                access = match access_token(&account_id, &credential_operation, true).await {
                    Ok(access) => access,
                    Err(error) => {
                        if error.requires_reauthorization() {
                            mark_account_disconnected(&connection, &account_id).await;
                        }
                        finish_sync_error(&connection, &account_id, error, synced).await;
                        return;
                    }
                };
                match sync::fetch_events(
                    &api,
                    &account_id,
                    &calendar.id,
                    &access,
                    event_token.as_deref(),
                )
                .await
                {
                    Ok(batch) => batch,
                    Err(error) => {
                        first_error.get_or_insert(error);
                        continue;
                    }
                }
            }
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        };
        let service = interface.get().await;
        if service.apply_events(&account_id, &calendar.id, batch) {
            synced += 1;
            let emitter = interface.signal_emitter().clone();
            if let Err(_err) = service.notify_section_changed("events", &emitter).await {
                warn!("could not publish synchronized Google events");
            }
        } else {
            update_disconnected_sync(&connection, &account_id, synced).await;
            return;
        }
    }

    if !interface.get().await.account_connected(&account_id) {
        update_disconnected_sync(&connection, &account_id, synced).await;
        return;
    }

    if let Some(error) = first_error {
        update_sync_status(
            &connection,
            &account_id,
            "error",
            None,
            synced,
            Some(error.public_message().into()),
            false,
        )
        .await;
    } else {
        update_sync_status(
            &connection,
            &account_id,
            "synced",
            Some(crate::clock::now_ms()),
            synced,
            None,
            true,
        )
        .await;
    }
}

async fn run_task_sync(connection: zbus::Connection, account_id: String, api: tasks_api::TasksApi) {
    let interface = match connection
        .object_server()
        .interface::<_, GoogleService>(crate::OBJECT_PATH)
        .await
    {
        Ok(interface) => interface,
        Err(_) => return,
    };
    let credential_operation = {
        let service = interface.get().await;
        if !service.account_connected(&account_id) {
            update_task_sync_status(
                &connection,
                &account_id,
                "disconnected",
                None,
                0,
                Some("Google account is disconnected.".into()),
                false,
            )
            .await;
            return;
        }
        service.credential_operation.clone()
    };

    let lists = match call_tasks_api(&account_id, &credential_operation, |token| {
        let api = api.clone();
        let account_id = account_id.clone();
        Box::pin(async move { api.task_lists(&account_id, token).await })
    })
    .await
    {
        Ok(lists) => lists,
        Err(error) => {
            finish_task_sync_error(&connection, &account_id, error, 0).await;
            return;
        }
    };

    let lists_applied = {
        let service = interface.get().await;
        if service.apply_task_lists(&account_id, lists) {
            let emitter = interface.signal_emitter().clone();
            if let Err(_err) = service.notify_section_changed("task_lists", &emitter).await {
                warn!("could not publish synchronized Google task lists");
            }
            true
        } else {
            false
        }
    };
    if !lists_applied {
        update_task_sync_status(
            &connection,
            &account_id,
            "disconnected",
            None,
            0,
            Some("Google account is disconnected.".into()),
            false,
        )
        .await;
        return;
    }

    let selected_lists = interface.get().await.selected_task_lists(&account_id);
    let mut synced = 0;
    let mut first_error = None;
    for list in selected_lists {
        if !interface.get().await.account_connected(&account_id) {
            update_task_sync_status(
                &connection,
                &account_id,
                "disconnected",
                None,
                synced,
                Some("Google account is disconnected.".into()),
                false,
            )
            .await;
            return;
        }
        let now = crate::clock::now_ms();
        let checkpoint = interface.get().await.task_checkpoint(&account_id, &list.id);
        let full_sync = tasks_sync::needs_full_sync(checkpoint.as_ref(), now);
        let since = if full_sync {
            None
        } else {
            tasks_sync::updated_min_ms(checkpoint.as_ref())
        };
        let collection = match call_tasks_api(&account_id, &credential_operation, |token| {
            let api = api.clone();
            let account_id = account_id.clone();
            let list_id = list.id.clone();
            Box::pin(async move { api.tasks(&account_id, &list_id, token, since).await })
        })
        .await
        {
            Ok(collection) => collection,
            Err(error) if error.requires_reauthorization() => {
                finish_task_sync_error(&connection, &account_id, error, synced).await;
                return;
            }
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        };
        let last_full_sync_ms = if full_sync {
            now
        } else {
            checkpoint
                .as_ref()
                .map_or(now, |checkpoint| checkpoint.last_full_sync_ms)
        };
        let service = interface.get().await;
        if service.apply_tasks(
            &account_id,
            &list.id,
            tasks_sync::SyncBatch {
                full_sync,
                collection,
                updated_min_ms: now,
                last_full_sync_ms,
            },
        ) {
            synced += 1;
            let emitter = interface.signal_emitter().clone();
            if let Err(_err) = service.notify_section_changed("tasks", &emitter).await {
                warn!("could not publish synchronized Google tasks");
            }
        } else {
            update_task_sync_status(
                &connection,
                &account_id,
                "disconnected",
                None,
                synced,
                Some("Google account is disconnected.".into()),
                false,
            )
            .await;
            return;
        }
    }

    if let Some(error) = first_error {
        finish_task_sync_error(&connection, &account_id, error, synced).await;
    } else {
        update_task_sync_status(
            &connection,
            &account_id,
            "synced",
            Some(crate::clock::now_ms()),
            synced,
            None,
            true,
        )
        .await;
    }
}

async fn update_disconnected_sync(connection: &zbus::Connection, account_id: &str, synced: usize) {
    update_sync_status(
        connection,
        account_id,
        "disconnected",
        None,
        synced,
        Some("Google account is disconnected.".into()),
        false,
    )
    .await;
}

async fn finish_task_sync_error(
    connection: &zbus::Connection,
    account_id: &str,
    error: TaskCallError,
    synced: usize,
) {
    if error.requires_reauthorization() {
        mark_account_disconnected(connection, account_id).await;
    }
    update_task_sync_status(
        connection,
        account_id,
        if error.requires_reauthorization() {
            "needs_reauthorization"
        } else {
            "error"
        },
        None,
        synced,
        Some(error.public_message().into()),
        false,
    )
    .await;
}

async fn update_task_sync_status(
    connection: &zbus::Connection,
    account_id: &str,
    state: &str,
    last_success_ms: Option<i64>,
    synced_task_lists: usize,
    error: Option<String>,
    successful: bool,
) {
    let Ok(interface) = connection
        .object_server()
        .interface::<_, GoogleService>(crate::OBJECT_PATH)
        .await
    else {
        return;
    };
    let service = interface.get().await;
    let last_success_ms = if successful {
        last_success_ms
    } else {
        service
            .task_sync_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(account_id)
            .and_then(|status| status.last_success_ms)
    };
    service
        .task_sync_status
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            account_id.into(),
            GoogleTaskSyncStatus {
                account_id: account_id.into(),
                state: state.into(),
                last_success_ms,
                synced_task_lists,
                error,
            },
        );
    let emitter = interface.signal_emitter().clone();
    if let Err(_err) = service
        .notify_section_changed("task_sync_status", &emitter)
        .await
    {
        warn!("could not publish Google Tasks sync status");
    }
}

async fn finish_sync_error(
    connection: &zbus::Connection,
    account_id: &str,
    error: AccessTokenError,
    synced: usize,
) {
    if error.requires_reauthorization() {
        mark_account_disconnected(connection, account_id).await;
    }
    update_sync_status(
        connection,
        account_id,
        if error.requires_reauthorization() {
            "needs_reauthorization"
        } else {
            "error"
        },
        None,
        synced,
        Some(error.public_message().into()),
        false,
    )
    .await;
}

async fn mark_account_disconnected(connection: &zbus::Connection, account_id: &str) {
    let Ok(interface) = connection
        .object_server()
        .interface::<_, GoogleService>(crate::OBJECT_PATH)
        .await
    else {
        return;
    };
    let service = interface.get().await;
    if service.mark_disconnected(account_id) {
        let emitter = interface.signal_emitter().clone();
        if let Err(_err) = service.notify_accounts_changed(&emitter).await {
            warn!("could not publish Google account disconnection");
        }
    }
}

async fn update_sync_status(
    connection: &zbus::Connection,
    account_id: &str,
    state: &str,
    last_success_ms: Option<i64>,
    synced_calendars: usize,
    error: Option<String>,
    successful: bool,
) {
    let Ok(interface) = connection
        .object_server()
        .interface::<_, GoogleService>(crate::OBJECT_PATH)
        .await
    else {
        return;
    };
    let service = interface.get().await;
    let previous = service
        .sync_status
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(account_id)
        .cloned();
    service.set_sync_status(GoogleSyncStatus {
        account_id: account_id.to_owned(),
        state: state.into(),
        last_success_ms: if successful {
            last_success_ms
        } else {
            previous.and_then(|previous| previous.last_success_ms)
        },
        synced_calendars,
        error,
    });
    let emitter = interface.signal_emitter().clone();
    if let Err(_err) = service
        .notify_section_changed("sync_status", &emitter)
        .await
    {
        warn!("could not publish Google Calendar synchronization status");
    }
}

async fn emit_authentication(
    emitter: &SignalEmitter<'_>,
    progress: &AuthenticationStatus,
) -> zbus::Result<()> {
    let json = serde_json::to_string(progress).unwrap_or_else(|_| "{}".into());
    GoogleService::authentication_changed(emitter, &progress.attempt_id, &json).await
}

#[interface(name = "io.github.zickrian.isle.Google1")]
impl GoogleService {
    /// Starts browser authorization. Only the public OAuth client id is accepted.
    async fn start_authentication(
        &self,
        client_id: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        self.begin_authentication(client_id, None, connection, &emitter)
            .await
    }

    /// Reauthorizes one existing local account without replacing its identity or cached data.
    async fn reauthorize_account(
        &self,
        account_id: &str,
        client_id: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        self.begin_authentication(client_id, Some(account_id), connection, &emitter)
            .await
    }

    /// Stores the Google OAuth client secret in Secret Service; it is never readable over D-Bus.
    async fn set_client_secret(
        &self,
        secret: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if secret.is_empty() || secret.len() > 4096 {
            return Err(fdo::Error::InvalidArgs(
                "Google OAuth client secret must not be empty and must be at most 4096 bytes."
                    .into(),
            ));
        }
        let secret = Zeroizing::new(secret.to_owned());
        credentials::store_client_secret(secret.as_str())
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))?;
        self.client_secret_configured.store(true, Ordering::Release);
        self.notify_section_changed("client_secret_configured", &emitter)
            .await
            .map_err(|_| {
                fdo::Error::Failed("Could not publish Google client secret status.".into())
            })
    }

    /// Returns status for an attempt; no credentials are included.
    async fn get_authentication_status(&self, attempt_id: &str) -> fdo::Result<String> {
        let authentication = self.authentication.lock().await;
        let progress = authentication.statuses.get(attempt_id).ok_or_else(|| {
            fdo::Error::InvalidArgs("no such Google authentication attempt".into())
        })?;
        serde_json::to_string(progress)
            .map_err(|_| fdo::Error::Failed("could not read authentication status".into()))
    }

    /// Cancels a pending browser authorization.
    async fn cancel_authentication(&self, attempt_id: &str) -> fdo::Result<()> {
        let authentication = self.authentication.lock().await;
        let Some(cancellation) = authentication.cancellations.get(attempt_id) else {
            return Err(fdo::Error::InvalidArgs(
                "no pending Google authentication attempt with that id".into(),
            ));
        };
        cancellation
            .send(true)
            .map_err(|_| fdo::Error::Failed("Google authentication could not be cancelled".into()))
    }

    /// Selects or clears the shared active Google account and refreshes both Google features.
    async fn set_active_account(
        &self,
        account_id: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let account_id = if account_id.is_empty() {
            None
        } else {
            Some(account_id)
        };
        let changed =
            self.select_active_google_account(account_id)
                .map_err(|error| match error {
                    ActiveAccountError::InvalidAccount => {
                        fdo::Error::InvalidArgs("Google account is not available".into())
                    }
                    ActiveAccountError::PersistenceFailed => {
                        fdo::Error::Failed("Isle could not save the active Google account.".into())
                    }
                })?;
        if changed {
            self.notify_section_changed("active_account_id", &emitter)
                .await
                .map_err(|_| {
                    fdo::Error::Failed("could not publish the active Google account".into())
                })?;
        }
        self.refresh_calendars(connection).await?;
        self.refresh_tasks(connection).await
    }

    /// Refreshes an expiring access token without returning it over D-Bus.
    async fn refresh_credentials(
        &self,
        account_id: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let _credential_operation = self.credential_operation.lock().await;
        if !self.account_connected(account_id) {
            return Err(fdo::Error::InvalidArgs(
                "Google account is not connected".into(),
            ));
        }
        let tokens = credentials::load(account_id)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))?
            .ok_or_else(|| {
                fdo::Error::Failed("Google credentials are missing; reconnect the account".into())
            })?;
        if tokens.expires_at_ms > crate::clock::now_ms().saturating_add(REFRESH_EARLY_MS) {
            return Ok(());
        }
        let client_secret = credentials::load_client_secret()
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))?
            .ok_or_else(|| {
                fdo::Error::Failed(
                    "Set the Google OAuth Desktop client secret in Isle Preferences before refreshing this account."
                        .into(),
                )
            })?;
        match oauth::refresh(tokens, client_secret).await {
            Ok(tokens) => credentials::store(account_id, &tokens)
                .await
                .map_err(|error| fdo::Error::Failed(error.to_string())),
            Err(error) if error.requires_reauthorization() => {
                let removal = credentials::remove(account_id).await;
                self.mark_disconnected(account_id);
                self.notify_accounts_changed(&emitter).await?;
                removal.map_err(|keyring| fdo::Error::Failed(keyring.to_string()))?;
                Err(fdo::Error::Failed(error.public_message().into()))
            }
            Err(error) => Err(fdo::Error::Failed(error.public_message().into())),
        }
    }

    /// Starts a non-blocking refresh for every connected account.
    async fn refresh_calendars(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> fdo::Result<()> {
        let api = calendar_api::CalendarApi::default();
        for account_id in self.account_ids() {
            {
                let mut syncing = self.syncing.lock().await;
                if !syncing.insert(account_id.clone()) {
                    continue;
                }
            }
            update_sync_status(connection, &account_id, "syncing", None, 0, None, false).await;
            let connection = connection.clone();
            let syncing = self.syncing.clone();
            let api = api.clone();
            tokio::spawn(async move {
                run_calendar_sync(connection, account_id.clone(), api).await;
                syncing.lock().await.remove(&account_id);
            });
        }
        Ok(())
    }

    /// Starts a non-blocking Tasks sync for every connected account.
    async fn refresh_tasks(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> fdo::Result<()> {
        let api = tasks_api::TasksApi::default();
        for account_id in self.account_ids() {
            {
                let mut syncing = self.task_syncing.lock().await;
                if !syncing.insert(account_id.clone()) {
                    continue;
                }
            }
            update_task_sync_status(connection, &account_id, "syncing", None, 0, None, false).await;
            let connection = connection.clone();
            let syncing = self.task_syncing.clone();
            let api = api.clone();
            tokio::spawn(async move {
                run_task_sync(connection, account_id.clone(), api).await;
                syncing.lock().await.remove(&account_id);
            });
        }
        Ok(())
    }

    /// Saves whether this Google list should be included in Isle's Google task view.
    async fn set_task_list_selected(
        &self,
        account_id: &str,
        list_id: &str,
        selected: bool,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if !self.select_task_list(account_id, list_id, selected) {
            return Err(fdo::Error::InvalidArgs(
                "Google task list is not available".into(),
            ));
        }
        self.notify_section_changed("task_lists", &emitter)
            .await
            .map_err(|_| fdo::Error::Failed("could not publish task-list selection".into()))
    }

    async fn create_task_list(
        &self,
        title: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        let account_id = self
            .active_google_account_id()
            .ok_or_else(|| fdo::Error::Failed("Choose an active Google account first.".into()))?;
        self.validate_task_list_account(&account_id)?;
        let api = tasks_api::TasksApi::default();
        let list = call_tasks_api(&account_id, &self.credential_operation, |token| {
            let api = api.clone();
            let account_id = account_id.clone();
            let title = title.to_owned();
            Box::pin(async move { api.create_task_list(&account_id, token, &title).await })
        })
        .await
        .map_err(TaskCallError::into_dbus)?;
        let list_id = list.id.clone();
        if !self.upsert_task_list(list) {
            return Err(fdo::Error::Failed(
                "Google account disconnected before the task list was cached".into(),
            ));
        }
        self.notify_section_changed("task_lists", &emitter).await?;
        Ok(list_id)
    }

    async fn move_task(
        &self,
        account_id: &str,
        list_id: &str,
        task_id: &str,
        parent_id: &str,
        previous_id: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.validate_task_list(account_id, list_id)?;
        let parent = (!parent_id.is_empty()).then_some(parent_id);
        let previous = (!previous_id.is_empty()).then_some(previous_id);
        if !self.task_move_is_valid(account_id, list_id, task_id, parent, previous) {
            return Err(fdo::Error::InvalidArgs(
                "The task, parent or previous sibling is not valid for this task list.".into(),
            ));
        }
        let api = tasks_api::TasksApi::default();
        let account = account_id.to_owned();
        let list = list_id.to_owned();
        let task = task_id.to_owned();
        let parent = parent.map(str::to_owned);
        let previous = previous.map(str::to_owned);
        let moved = call_tasks_api(account_id, &self.credential_operation, |token| {
            let api = api.clone();
            let account = account.clone();
            let list = list.clone();
            let task = task.clone();
            let parent = parent.clone();
            let previous = previous.clone();
            Box::pin(async move {
                api.move_task(
                    &account,
                    &list,
                    &task,
                    token,
                    parent.as_deref(),
                    previous.as_deref(),
                )
                .await
            })
        })
        .await
        .map_err(TaskCallError::into_dbus)?;
        if !self.apply_task(moved) {
            return Err(fdo::Error::Failed(
                "Google account disconnected before the task order was cached".into(),
            ));
        }
        self.notify_section_changed("tasks", &emitter)
            .await
            .map_err(|_| fdo::Error::Failed("could not publish task ordering".into()))
    }

    async fn rename_task_list(
        &self,
        list_id: &str,
        etag: &str,
        title: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let account_id = self
            .active_google_account_id()
            .ok_or_else(|| fdo::Error::Failed("Choose an active Google account first.".into()))?;
        self.validate_task_list(&account_id, list_id)?;
        let api = tasks_api::TasksApi::default();
        let account = account_id.clone();
        let list = list_id.to_owned();
        let etag = etag.to_owned();
        let title = title.to_owned();
        let updated = call_tasks_api(&account_id, &self.credential_operation, |token| {
            let api = api.clone();
            let account = account.clone();
            let list = list.clone();
            let etag = etag.clone();
            let title = title.clone();
            Box::pin(async move {
                api.rename_task_list(&account, &list, token, &etag, &title)
                    .await
            })
        })
        .await
        .map_err(TaskCallError::into_dbus)?;
        if !self.upsert_task_list(updated) {
            return Err(fdo::Error::Failed(
                "Google account disconnected before the task list was cached".into(),
            ));
        }
        self.notify_section_changed("task_lists", &emitter)
            .await
            .map_err(|_| fdo::Error::Failed("could not publish task-list changes".into()))
    }

    async fn delete_task_list(
        &self,
        list_id: &str,
        etag: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let account_id = self
            .active_google_account_id()
            .ok_or_else(|| fdo::Error::Failed("Choose an active Google account first.".into()))?;
        self.validate_task_list(&account_id, list_id)?;
        let api = tasks_api::TasksApi::default();
        let list = list_id.to_owned();
        let etag = etag.to_owned();
        call_tasks_api(&account_id, &self.credential_operation, |token| {
            let api = api.clone();
            let list = list.clone();
            let etag = etag.clone();
            Box::pin(async move { api.delete_task_list(&list, token, &etag).await })
        })
        .await
        .map_err(TaskCallError::into_dbus)?;
        if !self.remove_task_list(&account_id, list_id) {
            return Err(fdo::Error::Failed(
                "Google task list was deleted remotely but its cache could not be updated".into(),
            ));
        }
        self.notify_section_changed("task_lists", &emitter)
            .await
            .map_err(|_| fdo::Error::Failed("could not publish task-list changes".into()))
    }

    /// Creates a Google task. An empty due date means no date; non-empty values are YYYY-MM-DD.
    async fn create_task(
        &self,
        account_id: &str,
        list_id: &str,
        title: &str,
        notes: &str,
        due_date: &str,
        parent_id: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        self.validate_task_list(account_id, list_id)?;
        let api = tasks_api::TasksApi::default();
        let account = account_id.to_owned();
        let list = list_id.to_owned();
        let title = title.to_owned();
        let notes = notes.to_owned();
        let due_date = due_date.to_owned();
        let parent_id = parent_id.to_owned();
        if !parent_id.is_empty() && !self.account_has_task(account_id, list_id, &parent_id) {
            return Err(fdo::Error::InvalidArgs(
                "Google parent task must be in the same task list".into(),
            ));
        }
        let task = call_tasks_api(account_id, &self.credential_operation, |token| {
            let api = api.clone();
            let account = account.clone();
            let list = list.clone();
            let title = title.clone();
            let notes = notes.clone();
            let due_date = due_date.clone();
            let parent_id = parent_id.clone();
            Box::pin(async move {
                api.create_task(
                    &account,
                    &list,
                    token,
                    &title,
                    &notes,
                    Some(&due_date),
                    (!parent_id.is_empty()).then_some(parent_id.as_str()),
                )
                .await
            })
        })
        .await
        .map_err(TaskCallError::into_dbus)?;
        let id = task.id.clone();
        if !self.apply_task(task) {
            return Err(fdo::Error::Failed(
                "Google account disconnected before the task was cached".into(),
            ));
        }
        self.notify_section_changed("tasks", &emitter).await?;
        Ok(id)
    }

    /// Updates a Google task only if its cached ETag still matches the remote task.
    async fn update_task(
        &self,
        account_id: &str,
        list_id: &str,
        task_id: &str,
        etag: &str,
        title: &str,
        notes: &str,
        due_date: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.validate_task_list(account_id, list_id)?;
        if !self.account_has_task(account_id, list_id, task_id) {
            return Err(fdo::Error::InvalidArgs(
                "Google task is not available".into(),
            ));
        }
        let api = tasks_api::TasksApi::default();
        let account = account_id.to_owned();
        let list = list_id.to_owned();
        let task_id = task_id.to_owned();
        let etag = etag.to_owned();
        let title = title.to_owned();
        let notes = notes.to_owned();
        let due_date = due_date.to_owned();
        let task = call_tasks_api(account_id, &self.credential_operation, |token| {
            let api = api.clone();
            let account = account.clone();
            let list = list.clone();
            let task_id = task_id.clone();
            let etag = etag.clone();
            let title = title.clone();
            let notes = notes.clone();
            let due_date = due_date.clone();
            Box::pin(async move {
                api.update_task(
                    &account,
                    &list,
                    &task_id,
                    token,
                    &etag,
                    &title,
                    &notes,
                    Some(&due_date),
                )
                .await
            })
        })
        .await
        .map_err(TaskCallError::into_dbus)?;
        if !self.apply_task(task) {
            return Err(fdo::Error::Failed(
                "Google account disconnected before the task was cached".into(),
            ));
        }
        self.notify_section_changed("tasks", &emitter)
            .await
            .map_err(|_| fdo::Error::Failed("could not publish Google task changes".into()))
    }

    /// Completes or reopens a task, guarded by its cached ETag.
    async fn set_task_completed(
        &self,
        account_id: &str,
        list_id: &str,
        task_id: &str,
        etag: &str,
        completed: bool,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.validate_task_list(account_id, list_id)?;
        if !self.account_has_task(account_id, list_id, task_id) {
            return Err(fdo::Error::InvalidArgs(
                "Google task is not available".into(),
            ));
        }
        let api = tasks_api::TasksApi::default();
        let account = account_id.to_owned();
        let list = list_id.to_owned();
        let task_id = task_id.to_owned();
        let etag = etag.to_owned();
        let task = call_tasks_api(account_id, &self.credential_operation, |token| {
            let api = api.clone();
            let account = account.clone();
            let list = list.clone();
            let task_id = task_id.clone();
            let etag = etag.clone();
            Box::pin(async move {
                api.set_completed(&account, &list, &task_id, token, &etag, completed)
                    .await
            })
        })
        .await
        .map_err(TaskCallError::into_dbus)?;
        if !self.apply_task(task) {
            return Err(fdo::Error::Failed(
                "Google account disconnected before the task was cached".into(),
            ));
        }
        self.notify_section_changed("tasks", &emitter)
            .await
            .map_err(|_| fdo::Error::Failed("could not publish Google task changes".into()))
    }

    /// Deletes a task only if it still has the ETag shown to the user.
    async fn delete_task(
        &self,
        account_id: &str,
        list_id: &str,
        task_id: &str,
        etag: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.validate_task_list(account_id, list_id)?;
        if !self.account_has_task(account_id, list_id, task_id) {
            return Err(fdo::Error::InvalidArgs(
                "Google task is not available".into(),
            ));
        }
        let api = tasks_api::TasksApi::default();
        let list = list_id.to_owned();
        let task_id = task_id.to_owned();
        let etag = etag.to_owned();
        call_tasks_api(account_id, &self.credential_operation, |token| {
            let api = api.clone();
            let list = list.clone();
            let task_id = task_id.clone();
            let etag = etag.clone();
            Box::pin(async move { api.delete_task(&list, &task_id, token, &etag).await })
        })
        .await
        .map_err(TaskCallError::into_dbus)?;
        if !self.remove_task(account_id, list_id, task_id.as_str()) {
            return Err(fdo::Error::Failed(
                "Google account disconnected before the task was removed from cache".into(),
            ));
        }
        self.notify_section_changed("tasks", &emitter)
            .await
            .map_err(|_| fdo::Error::Failed("could not publish Google task changes".into()))
    }

    /// Disconnects an account, revoking credentials when possible but retaining cached data.
    async fn disconnect_account(
        &self,
        account_id: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        disconnect_account(self, account_id, &emitter).await
    }

    /// Stage 1 method retained as a compatibility alias.
    async fn disconnect(
        &self,
        account_id: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        disconnect_account(self, account_id, &emitter).await
    }

    /// JSON array of account ids, email addresses and connection state.
    /// OAuth credentials and internal sync checkpoints are never published.
    #[zbus(property)]
    fn accounts(&self) -> String {
        #[derive(serde::Serialize)]
        struct ShownAccount<'a> {
            id: &'a str,
            email: Option<&'a str>,
            connected: bool,
        }
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let accounts: Vec<_> = data
            .accounts
            .iter()
            .map(|account| ShownAccount {
                id: &account.id,
                email: account.email.as_deref(),
                connected: account.connected,
            })
            .collect();
        serde_json::to_string(&accounts).unwrap_or_else(|_| "[]".into())
    }

    /// Stable local ID of the one account shared by Tasks and Calendar; empty means none selected.
    #[zbus(property)]
    fn active_account_id(&self) -> String {
        self.active_google_account_id().unwrap_or_default()
    }

    /// Reports only whether a client secret is present; its value is never returned.
    #[zbus(property)]
    fn client_secret_configured(&self) -> bool {
        self.client_secret_configured.load(Ordering::Acquire)
    }

    /// JSON array of cached Google events, including provider IDs and ETags.
    #[zbus(property)]
    fn events(&self) -> String {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        serde_json::to_string(&data.events).unwrap_or_else(|_| "[]".into())
    }

    /// JSON array of cached Google calendars and their selected state.
    #[zbus(property)]
    fn calendars(&self) -> String {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        serde_json::to_string(&data.calendars).unwrap_or_else(|_| "[]".into())
    }

    /// JSON array of cached Google task lists.
    #[zbus(property)]
    fn task_lists(&self) -> String {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        serde_json::to_string(&data.task_lists).unwrap_or_else(|_| "[]".into())
    }

    /// JSON array of cached Google tasks, including their task-list IDs.
    #[zbus(property)]
    fn tasks(&self) -> String {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        serde_json::to_string(&data.tasks).unwrap_or_else(|_| "[]".into())
    }

    /// JSON array of per-account synchronization status; it contains no credentials.
    #[zbus(property)]
    fn sync_status(&self) -> String {
        self.sync_status_json()
    }

    /// JSON array of per-account Google Tasks synchronization status and errors.
    #[zbus(property)]
    fn task_sync_status(&self) -> String {
        self.task_sync_status_json()
    }

    /// Says which cached section changed. Future sync operations use the same signal.
    #[zbus(signal)]
    async fn changed(emitter: &SignalEmitter<'_>, section: &str) -> zbus::Result<()>;

    /// Emits progress without including OAuth codes or tokens.
    #[zbus(signal)]
    async fn authentication_changed(
        emitter: &SignalEmitter<'_>,
        attempt_id: &str,
        status_json: &str,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures_util::StreamExt;
    use isle_core::google::{
        GoogleAccount, GoogleCalendar, GoogleData, GoogleEvent, GoogleTask, GoogleTaskList,
    };

    use super::*;

    #[cfg(feature = "bhuvi")]
    const BUS_NAME: &str = "dev.bhuvi.IsleBhuvi.GoogleTest";
    #[cfg(not(feature = "bhuvi"))]
    const BUS_NAME: &str = "io.github.zickrian.isle.GoogleTest";

    #[zbus::proxy(interface = "io.github.zickrian.isle.Google1")]
    trait Google {
        fn disconnect(&self, account_id: &str) -> zbus::Result<()>;
        fn start_authentication(&self, client_id: &str) -> zbus::Result<String>;
        fn set_client_secret(&self, secret: &str) -> zbus::Result<()>;
        fn reauthorize_account(&self, account_id: &str, client_id: &str) -> zbus::Result<String>;
        fn get_authentication_status(&self, attempt_id: &str) -> zbus::Result<String>;
        fn cancel_authentication(&self, attempt_id: &str) -> zbus::Result<()>;
        fn set_active_account(&self, account_id: &str) -> zbus::Result<()>;
        fn refresh_calendars(&self) -> zbus::Result<()>;
        fn refresh_tasks(&self) -> zbus::Result<()>;
        fn set_task_list_selected(
            &self,
            account_id: &str,
            list_id: &str,
            selected: bool,
        ) -> zbus::Result<()>;

        #[zbus(property)]
        fn accounts(&self) -> zbus::Result<String>;

        #[zbus(property)]
        fn active_account_id(&self) -> zbus::Result<String>;

        #[zbus(property)]
        fn client_secret_configured(&self) -> zbus::Result<bool>;

        #[zbus(property)]
        fn events(&self) -> zbus::Result<String>;

        #[zbus(property)]
        fn calendars(&self) -> zbus::Result<String>;

        #[zbus(property)]
        fn task_lists(&self) -> zbus::Result<String>;

        #[zbus(property)]
        fn tasks(&self) -> zbus::Result<String>;

        #[zbus(property)]
        fn sync_status(&self) -> zbus::Result<String>;

        #[zbus(property)]
        fn task_sync_status(&self) -> zbus::Result<String>;

        #[zbus(signal)]
        fn changed(&self, section: &str) -> zbus::Result<()>;
    }

    async fn google_proxy(connection: &zbus::Connection) -> GoogleProxy<'_> {
        GoogleProxy::builder(connection)
            .destination(BUS_NAME)
            .unwrap()
            .path(crate::OBJECT_PATH)
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    fn scratch() -> PathBuf {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "isle-google-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn sample_data() -> GoogleData {
        GoogleData {
            active_account_id: Some("account-a".into()),
            accounts: vec![GoogleAccount {
                id: "account-a".into(),
                google_sub: Some("google-sub-a".into()),
                email: Some("a@example.com".into()),
                connected: true,
                sync_tokens: HashMap::from([(
                    "calendar:primary".into(),
                    "opaque-checkpoint".into(),
                )]),
                task_checkpoints: HashMap::new(),
            }],
            calendars: vec![GoogleCalendar {
                account_id: "account-a".into(),
                id: "primary".into(),
                summary: "Personal".into(),
                selected: true,
                primary: true,
                ..GoogleCalendar::default()
            }],
            events: vec![GoogleEvent {
                account_id: "account-a".into(),
                calendar_id: "primary".into(),
                id: "event-a".into(),
                ical_uid: None,
                title: "Meet".into(),
                description: None,
                location: None,
                start: "2026-12-10".into(),
                end: "2026-12-11".into(),
                all_day: true,
                status: "confirmed".into(),
                etag: None,
                updated: None,
                recurring_event_id: None,
                original_start: None,
            }],
            task_lists: vec![GoogleTaskList {
                account_id: "account-a".into(),
                id: "list-a".into(),
                title: "Personal".into(),
                selected: true,
                etag: None,
                updated: None,
            }],
            tasks: vec![GoogleTask {
                account_id: "account-a".into(),
                task_list_id: "list-a".into(),
                id: "task-a".into(),
                title: "Read".into(),
                notes: None,
                due_date: None,
                completed: false,
                hidden: false,
                completed_at: None,
                etag: None,
                updated: None,
                parent_id: None,
                position: None,
            }],
        }
    }

    #[test]
    fn google_store_round_trips_without_touching_other_data_files() {
        let dir = scratch();
        let google_path = dir.join("google.json");
        let mut data = sample_data();
        data.tasks[0].completed = true;
        let store = Store::<GoogleData>::at(google_path.clone());
        store.save_now(&data);

        let mut restored = Store::<GoogleData>::at(google_path.clone());
        assert_eq!(restored.load(), data);
        assert!(google_path.exists());
        assert!(!dir.join("calendar.json").exists());
        assert!(!dir.join("todo.json").exists());
        assert!(restored.load().tasks[0].completed);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn account_resolution_creates_reuses_and_links_without_replacing_identity() {
        let identity = oauth::GoogleIdentity {
            sub: "stable-google-sub".into(),
            email: Some("person@example.com".into()),
        };
        let mut data = GoogleData::default();
        let new_id = resolve_account_id(&data, None, &identity, "google-new").unwrap();
        assert_eq!(new_id, "google-new");
        data.accounts.push(GoogleAccount {
            id: "legacy-id".into(),
            email: None,
            connected: false,
            ..GoogleAccount::default()
        });
        assert_eq!(
            resolve_account_id(&data, Some("legacy-id"), &identity, "google-new").unwrap(),
            "legacy-id"
        );
        data.accounts[0].google_sub = Some(identity.sub.clone());
        assert_eq!(
            resolve_account_id(&data, None, &identity, "google-new").unwrap(),
            "legacy-id"
        );
        let other = oauth::GoogleIdentity {
            sub: "different-google-sub".into(),
            email: identity.email.clone(),
        };
        assert_eq!(
            resolve_account_id(&data, Some("legacy-id"), &other, "google-new"),
            Err(AccountLinkError::IdentityMismatch)
        );
        assert!(data.accounts[0].google_sub.as_deref() == Some("stable-google-sub"));
    }

    #[test]
    fn active_account_is_persisted_and_only_connected_active_accounts_sync() {
        let dir = scratch();
        let path = dir.join("google.json");
        Store::<GoogleData>::at(path.clone()).save_now(&sample_data());
        let service = GoogleService::at(path.clone());

        assert_eq!(service.account_ids(), vec!["account-a".to_owned()]);
        assert_eq!(
            service.select_active_google_account(Some("missing")),
            Err(ActiveAccountError::InvalidAccount)
        );
        assert!(service.select_active_google_account(None).unwrap());
        assert!(service.account_ids().is_empty());
        assert!(
            service
                .select_active_google_account(Some("account-a"))
                .unwrap()
        );
        assert!(
            !service
                .select_active_google_account(Some("account-a"))
                .unwrap()
        );
        assert_eq!(service.account_ids(), vec!["account-a".to_owned()]);
        assert!(service.clear_active_account("account-a"));

        let restored = Store::<GoogleData>::at(path).load();
        assert_eq!(restored.active_account_id, None);
        assert_eq!(
            restored.accounts[0].sync_tokens["calendar:primary"],
            "opaque-checkpoint"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn credential_storage_failure_does_not_create_an_account() {
        let dir = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        let service = GoogleService::at(dir.join("google.json"));
        let identity = oauth::GoogleIdentity {
            sub: "subject".into(),
            email: Some("person@example.com".into()),
        };
        let tokens = oauth::TokenSet {
            client_id: "desktop-client".into(),
            access_token: "do-not-log-access".into(),
            refresh_token: "do-not-log-refresh".into(),
            expires_at_ms: 0,
        };

        let error =
            store_credentials_and_link(&service, "google-new", &identity, tokens, |_, _| {
                Box::pin(async { Err(credentials::CredentialError::KeyringUnavailable) })
            })
            .await
            .unwrap_err();
        assert_eq!(error.stage(), "credential_storage");
        assert_eq!(error.category(), "secret_service_write_failed");
        let data = service.data.lock().unwrap();
        assert!(data.accounts.is_empty());
        assert_eq!(data.active_account_id, None);
        assert!(!error.public_message().contains("do-not-log"));
        drop(data);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stored_credentials_commit_account_and_active_selection_together() {
        let dir = scratch();
        let service = GoogleService::at(dir.join("google.json"));
        let identity = oauth::GoogleIdentity {
            sub: "stable-subject".into(),
            email: Some("person@example.com".into()),
        };
        let tokens = oauth::TokenSet {
            client_id: "desktop-client".into(),
            access_token: "access".into(),
            refresh_token: "refresh".into(),
            expires_at_ms: 0,
        };

        assert!(
            store_credentials_and_link(&service, "google-new", &identity, tokens, |_, _| {
                Box::pin(async { Ok(()) })
            },)
            .await
            .unwrap()
        );
        let data = Store::<GoogleData>::at(dir.join("google.json")).load();
        assert_eq!(data.accounts.len(), 1);
        assert_eq!(data.accounts[0].id, "google-new");
        assert_eq!(
            data.accounts[0].google_sub.as_deref(),
            Some("stable-subject")
        );
        assert_eq!(data.active_account_id.as_deref(), Some("google-new"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn account_and_active_persistence_failures_keep_in_memory_data_unchanged() {
        let dir = scratch();
        let path = dir.join("google.json");
        Store::<GoogleData>::at(path.clone()).save_now(&sample_data());
        let service = GoogleService::at(path.clone());
        let before = service.data.lock().unwrap().clone();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        assert_eq!(
            service.select_active_google_account(None),
            Err(ActiveAccountError::PersistenceFailed)
        );
        let identity = oauth::GoogleIdentity {
            sub: "new-subject".into(),
            email: Some("new@example.com".into()),
        };
        assert_eq!(
            service.add_authenticated_account("google-new", &identity),
            Err(AccountLinkError::PersistenceFailed)
        );
        assert_eq!(*service.data.lock().unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn authentication_status_records_stage_without_sensitive_response_data() {
        let oauth_error = oauth::OAuthError::TokenProvider {
            operation: oauth::TokenOperation::AuthorizationCode,
            code: oauth::ProviderCode::InvalidGrant,
            status: 400,
            provider_code: Some("invalid_grant".into()),
            description: Some("The authorization code was rejected.".into()),
        };
        let progress = oauth_status("attempt", "failed", oauth_error);
        assert_eq!(
            progress.stage.as_deref(),
            Some("authorization_code_exchange")
        );
        assert_eq!(progress.category.as_deref(), Some("invalid_grant"));
        assert_eq!(progress.http_status, Some(400));
        assert_eq!(progress.provider_code.as_deref(), Some("invalid_grant"));
        assert_eq!(
            progress.provider_description.as_deref(),
            Some("The authorization code was rejected.")
        );
        assert!(
            progress
                .message
                .as_deref()
                .unwrap()
                .contains("The authorization code was rejected.")
        );
        assert!(progress.message.as_deref().unwrap().contains("HTTP 400"));
        assert!(
            !serde_json::to_string(&progress)
                .unwrap()
                .contains("access_token")
        );
        assert!(
            !serde_json::to_string(&progress)
                .unwrap()
                .contains("client_secret")
        );

        let progress = stage_failure_status(
            "attempt",
            "credential_storage",
            "secret_service_write_failed",
            "The desktop keyring could not complete the request.",
        );
        assert_eq!(progress.stage.as_deref(), Some("credential_storage"));
        assert_eq!(
            progress.category.as_deref(),
            Some("secret_service_write_failed")
        );
    }

    #[test]
    fn legacy_account_linking_keeps_its_id_and_cached_resources() {
        let dir = scratch();
        let path = dir.join("google.json");
        let mut data = sample_data();
        data.accounts[0].google_sub = None;
        data.accounts[0].email = None;
        Store::<GoogleData>::at(path.clone()).save_now(&data);
        let service = GoogleService::at(path.clone());
        let identity = oauth::GoogleIdentity {
            sub: "verified-subject".into(),
            email: Some("verified@example.com".into()),
        };

        assert!(
            !service
                .add_authenticated_account("account-a", &identity)
                .unwrap()
        );
        let restored = Store::<GoogleData>::at(path).load();
        assert_eq!(restored.accounts.len(), 1);
        assert_eq!(restored.accounts[0].id, "account-a");
        assert_eq!(
            restored.accounts[0].google_sub.as_deref(),
            Some("verified-subject")
        );
        assert_eq!(
            restored.accounts[0].email.as_deref(),
            Some("verified@example.com")
        );
        assert_eq!(restored.events, data.events);
        assert_eq!(restored.tasks, data.tasks);
        assert_eq!(
            restored.accounts[0].sync_tokens,
            data.accounts[0].sync_tokens
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn dbus_disconnect_keeps_cached_data_and_sync_tokens() {
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("no dbus-daemon: skipped");
            return;
        };
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let connect = || async {
            zbus::connection::Builder::address(address.trim())
                .unwrap()
                .build()
                .await
                .unwrap()
        };

        let dir = scratch();
        let path = dir.join("google.json");
        let original = sample_data();
        Store::<GoogleData>::at(path.clone()).save_now(&original);

        let service_bus = connect().await;
        service_bus
            .object_server()
            .at(crate::OBJECT_PATH, GoogleService::at(path.clone()))
            .await
            .unwrap();
        service_bus.request_name(BUS_NAME).await.unwrap();

        let client = connect().await;
        let proxy = google_proxy(&client).await;
        let events_before = proxy.events().await.unwrap();
        let calendars_before = proxy.calendars().await.unwrap();
        proxy
            .set_task_list_selected("account-a", "list-a", false)
            .await
            .unwrap();
        let task_lists_before = proxy.task_lists().await.unwrap();
        assert!(task_lists_before.contains(r#""selected":false"#));
        let tasks_before = proxy.tasks().await.unwrap();

        {
            let mut changes = proxy.receive_changed().await.unwrap();
            if let Err(error) = proxy.disconnect("account-a").await {
                assert!(error.to_string().contains("keyring"));
            }
            assert_eq!(
                *changes.next().await.unwrap().args().unwrap().section(),
                "accounts"
            );
        }

        let proxy = google_proxy(&client).await;
        let accounts: serde_json::Value =
            serde_json::from_str(&proxy.accounts().await.unwrap()).unwrap();
        assert_eq!(accounts[0]["connected"].as_bool(), Some(false));
        assert_eq!(accounts[0].get("google_sub"), None);
        assert!(accounts.to_string().contains("email"));
        assert!(!accounts.to_string().contains("access_token"));
        assert!(!accounts.to_string().contains("refresh_token"));
        assert!(!accounts.to_string().contains("client_secret"));
        assert_eq!(proxy.active_account_id().await.unwrap(), "");
        assert_eq!(proxy.events().await.unwrap(), events_before);
        assert_eq!(proxy.calendars().await.unwrap(), calendars_before);
        assert_eq!(proxy.task_lists().await.unwrap(), task_lists_before);
        assert_eq!(proxy.tasks().await.unwrap(), tasks_before);
        assert!(
            proxy
                .set_task_list_selected("account-a", "list-a", true)
                .await
                .is_err(),
            "a disconnected account must not accept task mutations"
        );
        assert!(
            proxy
                .task_lists()
                .await
                .unwrap()
                .contains(r#""selected":false"#)
        );
        assert!(
            !proxy
                .accounts()
                .await
                .unwrap()
                .contains("opaque-checkpoint")
        );

        let mut saved = Store::<GoogleData>::at(path.clone());
        let saved = saved.load();
        assert!(!saved.accounts[0].connected);
        assert_eq!(
            saved.accounts[0].sync_tokens,
            original.accounts[0].sync_tokens
        );
        assert_eq!(saved.events, original.events);
        assert_eq!(saved.tasks, original.tasks);

        let _ = daemon.kill();
        let _ = daemon.wait();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn dbus_authentication_status_does_not_expose_unknown_attempts() {
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("no dbus-daemon: skipped");
            return;
        };
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let connection = zbus::connection::Builder::address(address.trim())
            .unwrap()
            .build()
            .await
            .unwrap();
        let path = scratch().join("google.json");
        let mut data = sample_data();
        data.accounts[0].connected = false;
        Store::<GoogleData>::at(path.clone()).save_now(&data);
        connection
            .object_server()
            .at(crate::OBJECT_PATH, GoogleService::at(path))
            .await
            .unwrap();
        connection.request_name(BUS_NAME).await.unwrap();

        let proxy = google_proxy(&connection).await;
        let introspection = connection
            .call_method(
                Some(BUS_NAME),
                crate::OBJECT_PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .unwrap();
        let introspection: String = introspection.body().deserialize().unwrap();
        assert!(introspection.contains(r#"<method name="SetClientSecret">"#));
        assert!(
            introspection
                .contains(r#"<property name="ClientSecretConfigured" type="b" access="read"/>"#)
        );
        assert!(!introspection.contains(r#"<method name="GetClientSecret">"#));
        assert!(
            !introspection.contains(r#"<property name="ClientSecret" type="s" access="read"/>"#)
        );
        assert!(!proxy.client_secret_configured().await.unwrap());
        assert!(proxy.set_client_secret("").await.is_err());
        assert!(!proxy.client_secret_configured().await.unwrap());
        assert!(proxy.set_active_account("unknown-account").await.is_err());
        proxy.set_active_account("").await.unwrap();
        assert_eq!(proxy.active_account_id().await.unwrap(), "");
        proxy.set_active_account("account-a").await.unwrap();
        assert_eq!(proxy.active_account_id().await.unwrap(), "account-a");
        proxy.set_active_account("").await.unwrap();
        assert!(
            proxy
                .start_authentication("malformed-client-id")
                .await
                .is_err()
        );
        assert!(
            proxy
                .reauthorize_account("missing-account", "123456789.apps.googleusercontent.com")
                .await
                .is_err()
        );
        proxy.refresh_calendars().await.unwrap();
        assert_eq!(proxy.sync_status().await.unwrap(), "[]");
        proxy.refresh_tasks().await.unwrap();
        assert_eq!(proxy.task_sync_status().await.unwrap(), "[]");
        let error = proxy
            .get_authentication_status("not-a-real-attempt")
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no such Google authentication attempt")
        );
        assert!(
            proxy
                .cancel_authentication("not-a-real-attempt")
                .await
                .is_err()
        );

        let _ = daemon.kill();
        let _ = daemon.wait();
    }

    #[test]
    fn authentication_state_allows_only_one_active_attempt() {
        let mut state = Authentication::default();
        let (first_tx, _first_rx) = watch::channel(false);
        assert!(state.insert(status("first", "pending", None), first_tx));
        let (second_tx, _second_rx) = watch::channel(false);
        assert!(!state.insert(status("second", "pending", None), second_tx));

        state.update(status("first", "cancelled", None));
        let (second_tx, _second_rx) = watch::channel(false);
        assert!(state.insert(status("second", "pending", None), second_tx));
    }
}
