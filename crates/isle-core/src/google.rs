// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Cached Google data. Kept apart from Isle's own calendar and todo lists.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// All Google accounts and their cached data, stored in `google.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleData {
    pub accounts: Vec<GoogleAccount>,
    pub active_account_id: Option<String>,
    #[serde(default)]
    pub calendars: Vec<GoogleCalendar>,
    pub events: Vec<GoogleEvent>,
    pub task_lists: Vec<GoogleTaskList>,
    pub tasks: Vec<GoogleTask>,
}

/// A calendar from the authenticated user's Google Calendar list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleCalendar {
    pub account_id: String,
    pub id: String,
    pub summary: String,
    pub description: Option<String>,
    pub time_zone: Option<String>,
    pub background_color: Option<String>,
    pub foreground_color: Option<String>,
    /// Mirrors Google Calendar's calendar-list selection, so hidden calendars stay out of Isle.
    pub selected: bool,
    pub primary: bool,
    pub access_role: Option<String>,
    pub etag: Option<String>,
    pub updated: Option<String>,
}

/// Non-secret account metadata and opaque per-resource sync checkpoints.
///
/// OAuth credentials deliberately do not belong in this model or its JSON file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleAccount {
    pub id: String,
    /// Stable Google OpenID Connect subject; never exposed over D-Bus.
    pub google_sub: Option<String>,
    pub email: Option<String>,
    pub connected: bool,
    /// Opaque checkpoints keyed by resource, such as `calendar:<calendar-id>`.
    pub sync_tokens: HashMap<String, String>,
    /// Google Tasks `updatedMin` watermarks, keyed by task-list ID.
    pub task_checkpoints: HashMap<String, GoogleTaskCheckpoint>,
}

/// Polling checkpoints for one task list; the Tasks API has no sync-token support.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleTaskCheckpoint {
    pub updated_min_ms: i64,
    pub last_full_sync_ms: i64,
}

impl Default for GoogleAccount {
    fn default() -> Self {
        Self {
            id: String::new(),
            google_sub: None,
            email: None,
            connected: false,
            sync_tokens: HashMap::new(),
            task_checkpoints: HashMap::new(),
        }
    }
}

/// A cached event. `start` and `end` are RFC 3339 timestamps for timed events,
/// or `YYYY-MM-DD` dates for all-day events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleEvent {
    pub account_id: String,
    pub calendar_id: String,
    pub id: String,
    pub ical_uid: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    pub start: String,
    pub end: String,
    pub all_day: bool,
    #[serde(default = "confirmed_status")]
    pub status: String,
    pub etag: Option<String>,
    pub updated: Option<String>,
    #[serde(default)]
    pub recurring_event_id: Option<String>,
    #[serde(default)]
    pub original_start: Option<String>,
}

fn confirmed_status() -> String {
    "confirmed".into()
}

/// A cached Google task list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleTaskList {
    pub account_id: String,
    pub id: String,
    pub title: String,
    #[serde(default = "task_list_selected_by_default")]
    pub selected: bool,
    pub etag: Option<String>,
    pub updated: Option<String>,
}

fn task_list_selected_by_default() -> bool {
    true
}

/// A cached Google task. Google Tasks due dates are dates, not due times.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleTask {
    pub account_id: String,
    pub task_list_id: String,
    pub id: String,
    pub title: String,
    pub notes: Option<String>,
    pub due_date: Option<String>,
    pub completed: bool,
    #[serde(default)]
    pub hidden: bool,
    pub completed_at: Option<String>,
    pub etag: Option<String>,
    pub updated: Option<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub position: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_data_round_trips_multiple_accounts_and_sync_tokens() {
        let data = GoogleData {
            active_account_id: Some("account-a".into()),
            accounts: vec![
                GoogleAccount {
                    id: "account-a".into(),
                    google_sub: Some("google-sub-a".into()),
                    email: Some("a@example.com".into()),
                    connected: true,
                    sync_tokens: HashMap::from([("calendar:primary".into(), "token-a".into())]),
                    task_checkpoints: HashMap::from([(
                        "list-b".into(),
                        GoogleTaskCheckpoint {
                            updated_min_ms: 1_798_900_000_000,
                            last_full_sync_ms: 1_798_800_000_000,
                        },
                    )]),
                },
                GoogleAccount {
                    id: "account-b".into(),
                    email: Some("b@example.com".into()),
                    ..GoogleAccount::default()
                },
            ],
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
                ical_uid: Some("event-a@example.com".into()),
                title: "Meet".into(),
                description: Some("Notes".into()),
                location: Some("Room 4".into()),
                start: "2026-12-10T09:00:00Z".into(),
                end: "2026-12-10T10:00:00Z".into(),
                all_day: false,
                status: "confirmed".into(),
                etag: Some("etag-a".into()),
                updated: Some("2026-12-09T12:00:00Z".into()),
                recurring_event_id: None,
                original_start: None,
            }],
            task_lists: vec![GoogleTaskList {
                account_id: "account-b".into(),
                id: "list-b".into(),
                title: "Personal".into(),
                selected: true,
                etag: None,
                updated: None,
            }],
            tasks: vec![GoogleTask {
                account_id: "account-b".into(),
                task_list_id: "list-b".into(),
                id: "task-b".into(),
                title: "Read".into(),
                notes: Some("Chapter 1".into()),
                due_date: Some("2026-12-11".into()),
                completed: false,
                hidden: false,
                completed_at: None,
                etag: None,
                updated: None,
                parent_id: None,
                position: None,
            }],
        };

        let json = serde_json::to_string(&data).unwrap();
        let restored: GoogleData = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, data);
        assert!(!json.contains("access_token"));
        assert!(!json.contains("refresh_token"));
    }

    #[test]
    fn older_google_json_loads_with_empty_task_data() {
        let json = r#"{
            "accounts":[{"id":"account-a","email":null,"connected":true,"sync_tokens":{}}],
            "calendars":[],
            "events":[]
        }"#;
        let restored: GoogleData = serde_json::from_str(json).unwrap();
        assert_eq!(restored.active_account_id, None);
        assert_eq!(restored.accounts[0].google_sub, None);
        assert!(restored.accounts[0].task_checkpoints.is_empty());
        assert!(restored.task_lists.is_empty());
        assert!(restored.tasks.is_empty());
    }
}
