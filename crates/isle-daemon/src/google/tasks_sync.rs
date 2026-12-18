// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Google Tasks polling checkpoints and isolated cache reconciliation.

use isle_core::google::{GoogleData, GoogleTask, GoogleTaskCheckpoint, GoogleTaskList};

use super::tasks_api::{TaskChange, TaskCollection};

pub const FULL_SYNC_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
const UPDATED_MIN_OVERLAP_MS: i64 = 2 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncBatch {
    pub full_sync: bool,
    pub collection: TaskCollection,
    pub updated_min_ms: i64,
    pub last_full_sync_ms: i64,
}

pub fn needs_full_sync(checkpoint: Option<&GoogleTaskCheckpoint>, now_ms: i64) -> bool {
    checkpoint.is_none_or(|checkpoint| {
        checkpoint.last_full_sync_ms <= 0
            || now_ms.saturating_sub(checkpoint.last_full_sync_ms) >= FULL_SYNC_INTERVAL_MS
    })
}

pub fn updated_min_ms(checkpoint: Option<&GoogleTaskCheckpoint>) -> Option<i64> {
    checkpoint.map(|checkpoint| {
        checkpoint
            .updated_min_ms
            .saturating_sub(UPDATED_MIN_OVERLAP_MS)
            .max(0)
    })
}

/// Reconciles a complete task-list listing, retaining each list's local display selection.
pub fn apply_task_lists(
    data: &mut GoogleData,
    account_id: &str,
    lists: Vec<GoogleTaskList>,
) -> bool {
    if !data.accounts.iter().any(|account| account.id == account_id) {
        return false;
    }

    let selected_id = data
        .task_lists
        .iter()
        .find(|list| list.account_id == account_id && list.selected)
        .map(|list| list.id.clone());
    let current_ids: Vec<String> = lists.iter().map(|list| list.id.clone()).collect();
    let removed_ids: Vec<String> = data
        .task_lists
        .iter()
        .filter(|list| list.account_id == account_id && !current_ids.contains(&list.id))
        .map(|list| list.id.clone())
        .collect();
    data.task_lists.retain(|list| list.account_id != account_id);
    data.tasks
        .retain(|task| task.account_id != account_id || !removed_ids.contains(&task.task_list_id));

    for mut list in lists {
        list.selected = selected_id.as_deref() == Some(list.id.as_str());
        data.task_lists.push(list);
    }
    if !data
        .task_lists
        .iter()
        .any(|list| list.account_id == account_id && list.selected)
        && let Some(first) = data
            .task_lists
            .iter_mut()
            .find(|list| list.account_id == account_id)
    {
        first.selected = true;
    }

    if let Some(account) = data
        .accounts
        .iter_mut()
        .find(|account| account.id == account_id)
    {
        for id in removed_ids {
            account.task_checkpoints.remove(&id);
        }
    }
    true
}

/// Applies a fully fetched page set and advances its watermark only after success.
pub fn apply_tasks(
    data: &mut GoogleData,
    account_id: &str,
    list_id: &str,
    batch: SyncBatch,
) -> bool {
    let Some(account) = data
        .accounts
        .iter_mut()
        .find(|account| account.id == account_id && account.connected)
    else {
        return false;
    };

    if batch.full_sync {
        data.tasks
            .retain(|task| task.account_id != account_id || task.task_list_id != list_id);
    }
    for change in batch.collection.changes {
        match change {
            TaskChange::Upsert(task) => upsert_task(&mut data.tasks, task),
            TaskChange::Delete { id } => data.tasks.retain(|task| {
                task.account_id != account_id || task.task_list_id != list_id || task.id != id
            }),
        }
    }

    account.task_checkpoints.insert(
        list_id.to_owned(),
        GoogleTaskCheckpoint {
            updated_min_ms: batch.updated_min_ms,
            last_full_sync_ms: batch.last_full_sync_ms,
        },
    );
    true
}

pub fn upsert_task(tasks: &mut Vec<GoogleTask>, task: GoogleTask) {
    tasks.retain(|existing| {
        existing.account_id != task.account_id
            || existing.task_list_id != task.task_list_id
            || existing.id != task.id
    });
    tasks.push(task);
}

pub fn remove_task(data: &mut GoogleData, account_id: &str, list_id: &str, task_id: &str) -> bool {
    let before = data.tasks.len();
    data.tasks.retain(|task| {
        task.account_id != account_id || task.task_list_id != list_id || task.id != task_id
    });
    before != data.tasks.len()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use isle_core::google::{
        GoogleAccount, GoogleData, GoogleTask, GoogleTaskCheckpoint, GoogleTaskList,
    };

    use super::*;

    fn account_checkpoint<'a>(
        account: &'a GoogleAccount,
        list_id: &str,
    ) -> Option<&'a GoogleTaskCheckpoint> {
        account.task_checkpoints.get(list_id)
    }

    fn account(id: &str) -> GoogleAccount {
        GoogleAccount {
            id: id.into(),
            connected: true,
            ..GoogleAccount::default()
        }
    }

    fn task(account_id: &str, list_id: &str, id: &str) -> GoogleTask {
        GoogleTask {
            account_id: account_id.into(),
            task_list_id: list_id.into(),
            id: id.into(),
            title: id.into(),
            notes: None,
            due_date: None,
            completed: false,
            hidden: false,
            completed_at: None,
            etag: None,
            updated: None,
            parent_id: None,
            position: None,
        }
    }

    fn list(account_id: &str, id: &str, selected: bool) -> GoogleTaskList {
        GoogleTaskList {
            account_id: account_id.into(),
            id: id.into(),
            title: id.into(),
            selected,
            etag: None,
            updated: None,
        }
    }

    fn batch(full_sync: bool, changes: Vec<TaskChange>) -> SyncBatch {
        SyncBatch {
            full_sync,
            collection: TaskCollection { changes },
            updated_min_ms: 1000,
            last_full_sync_ms: if full_sync { 1000 } else { 500 },
        }
    }

    #[test]
    fn updated_min_is_overlapped_and_full_reconciliation_is_periodic() {
        let checkpoint = GoogleTaskCheckpoint {
            updated_min_ms: 10_000_000,
            last_full_sync_ms: 9_000_000,
        };
        assert_eq!(updated_min_ms(Some(&checkpoint)), Some(9_880_000));
        assert!(needs_full_sync(None, 20_000_000));
        assert!(!needs_full_sync(Some(&checkpoint), 10_000_000));
        assert!(needs_full_sync(
            Some(&checkpoint),
            checkpoint.last_full_sync_ms + FULL_SYNC_INTERVAL_MS
        ));
    }

    #[test]
    fn task_list_refresh_preserves_selection_and_separates_accounts() {
        let mut data = GoogleData {
            accounts: vec![account("a"), account("b")],
            task_lists: vec![
                list("a", "list-a", false),
                list("a", "removed-list", true),
                list("b", "list-b", true),
            ],
            tasks: vec![
                task("a", "removed-list", "old"),
                task("b", "list-b", "keep"),
            ],
            ..GoogleData::default()
        };
        assert!(apply_task_lists(
            &mut data,
            "a",
            vec![list("a", "list-a", true), list("a", "list-new", true)],
        ));
        assert!(
            data.task_lists
                .iter()
                .find(|list| list.id == "list-a")
                .unwrap()
                .selected
        );
        assert!(
            !data
                .task_lists
                .iter()
                .find(|list| list.id == "list-new")
                .unwrap()
                .selected
        );
        assert!(data.tasks.iter().any(|task| task.id == "keep"));
        assert!(!data.tasks.iter().any(|task| task.id == "old"));
        assert_eq!(
            data.task_lists
                .iter()
                .filter(|list| list.account_id == "a" && list.selected)
                .count(),
            1
        );
    }

    #[test]
    fn first_synced_list_is_selected_and_later_lists_are_not_all_selected() {
        let mut data = GoogleData {
            accounts: vec![account("a")],
            ..GoogleData::default()
        };
        assert!(apply_task_lists(
            &mut data,
            "a",
            vec![list("a", "one", true), list("a", "two", true)],
        ));
        assert!(data.task_lists[0].selected);
        assert!(!data.task_lists[1].selected);
    }

    #[test]
    fn full_and_incremental_task_syncs_are_account_scoped_and_update_checkpoint() {
        let mut data = GoogleData {
            accounts: vec![account("a"), account("b")],
            tasks: vec![task("a", "list-a", "stale"), task("b", "list-a", "other")],
            ..GoogleData::default()
        };
        assert!(apply_tasks(
            &mut data,
            "a",
            "list-a",
            batch(true, vec![TaskChange::Upsert(task("a", "list-a", "first"))]),
        ));
        assert_eq!(data.tasks.len(), 2);
        assert!(data.tasks.iter().any(|task| task.id == "first"));
        assert!(data.tasks.iter().any(|task| task.id == "other"));

        assert!(apply_tasks(
            &mut data,
            "a",
            "list-a",
            batch(
                false,
                vec![
                    TaskChange::Upsert(task("a", "list-a", "second")),
                    TaskChange::Delete { id: "first".into() },
                ],
            ),
        ));
        assert!(!data.tasks.iter().any(|task| task.id == "first"));
        assert!(data.tasks.iter().any(|task| task.id == "second"));
        assert_eq!(
            account_checkpoint(&data.accounts[0], "list-a")
                .unwrap()
                .updated_min_ms,
            1000
        );
    }

    #[test]
    fn failed_or_disconnected_sync_does_not_advance_checkpoint_or_remove_cache() {
        let mut disconnected = account("a");
        disconnected.connected = false;
        disconnected.task_checkpoints = HashMap::from([(
            "list-a".into(),
            GoogleTaskCheckpoint {
                updated_min_ms: 10,
                last_full_sync_ms: 10,
            },
        )]);
        let mut data = GoogleData {
            accounts: vec![disconnected],
            tasks: vec![task("a", "list-a", "cached")],
            ..GoogleData::default()
        };
        let before = data.clone();
        assert!(!apply_tasks(
            &mut data,
            "a",
            "list-a",
            batch(
                true,
                vec![TaskChange::Delete {
                    id: "cached".into()
                }]
            ),
        ));
        assert_eq!(data, before);
    }

    #[test]
    fn selected_state_defaults_are_safe_for_old_json() {
        let list: GoogleTaskList = serde_json::from_str(
            r#"{"account_id":"a","id":"list-a","title":"Personal","etag":null,"updated":null}"#,
        )
        .unwrap();
        assert!(list.selected);
    }
}
