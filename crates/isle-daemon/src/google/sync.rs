// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Transactional Google Calendar sync-token handling and cache updates.

use isle_core::google::GoogleData;

use super::calendar_api::{ApiError, CalendarApi, CalendarChange, Collection, EventChange};

const CALENDAR_LIST_TOKEN: &str = "calendar-list";

pub struct SyncBatch<T> {
    pub full_sync: bool,
    pub collection: Collection<T>,
}

pub async fn fetch_calendars(
    api: &CalendarApi,
    account_id: &str,
    access_token: &str,
    sync_token: Option<&str>,
) -> Result<SyncBatch<CalendarChange>, ApiError> {
    match api
        .calendar_list(account_id, access_token, sync_token)
        .await
    {
        Ok(collection) => Ok(SyncBatch {
            full_sync: sync_token.is_none(),
            collection,
        }),
        Err(ApiError::InvalidSyncToken) if sync_token.is_some() => {
            let collection = api.calendar_list(account_id, access_token, None).await?;
            Ok(SyncBatch {
                full_sync: true,
                collection,
            })
        }
        Err(error) => Err(error),
    }
}

pub async fn fetch_events(
    api: &CalendarApi,
    account_id: &str,
    calendar_id: &str,
    access_token: &str,
    sync_token: Option<&str>,
) -> Result<SyncBatch<EventChange>, ApiError> {
    match api
        .events(account_id, calendar_id, access_token, sync_token)
        .await
    {
        Ok(collection) => Ok(SyncBatch {
            full_sync: sync_token.is_none(),
            collection,
        }),
        Err(ApiError::InvalidSyncToken) if sync_token.is_some() => {
            let collection = api
                .events(account_id, calendar_id, access_token, None)
                .await?;
            Ok(SyncBatch {
                full_sync: true,
                collection,
            })
        }
        Err(error) => Err(error),
    }
}

pub fn apply_calendars(
    data: &mut GoogleData,
    account_id: &str,
    batch: SyncBatch<CalendarChange>,
) -> bool {
    let SyncBatch {
        full_sync,
        collection,
    } = batch;
    if full_sync {
        let current_ids: Vec<String> = collection
            .changes
            .iter()
            .filter_map(|change| match change {
                CalendarChange::Upsert(calendar) => Some(calendar.id.clone()),
                CalendarChange::Delete { .. } => None,
            })
            .collect();
        let removed: Vec<String> = data
            .calendars
            .iter()
            .filter(|calendar| {
                calendar.account_id == account_id && !current_ids.contains(&calendar.id)
            })
            .map(|calendar| calendar.id.clone())
            .collect();
        for id in removed {
            remove_calendar(data, account_id, &id);
        }
    }
    for change in collection.changes {
        match change {
            CalendarChange::Upsert(calendar) => {
                data.calendars.retain(|existing| {
                    existing.account_id != account_id || existing.id != calendar.id
                });
                data.calendars.push(calendar);
            }
            CalendarChange::Delete { id } => remove_calendar(data, account_id, &id),
        }
    }
    let Some(account) = data
        .accounts
        .iter_mut()
        .find(|account| account.id == account_id)
    else {
        return false;
    };
    account
        .sync_tokens
        .insert(CALENDAR_LIST_TOKEN.into(), collection.next_sync_token);
    true
}

pub fn apply_events(
    data: &mut GoogleData,
    account_id: &str,
    calendar_id: &str,
    batch: SyncBatch<EventChange>,
) -> bool {
    let SyncBatch {
        full_sync,
        collection,
    } = batch;
    if full_sync {
        data.events
            .retain(|event| event.account_id != account_id || event.calendar_id != calendar_id);
    }
    for change in collection.changes {
        match change {
            EventChange::Upsert(event) => {
                data.events.retain(|existing| {
                    existing.account_id != account_id
                        || existing.calendar_id != calendar_id
                        || existing.id != event.id
                });
                data.events.push(event);
            }
            EventChange::Delete {
                id,
                recurring_event_id,
            } => {
                data.events.retain(|event| {
                    event.account_id != account_id
                        || event.calendar_id != calendar_id
                        || (event.id != id
                            && !(recurring_event_id.is_none()
                                && event.recurring_event_id.as_deref() == Some(id.as_str())))
                });
            }
        }
    }
    let Some(account) = data
        .accounts
        .iter_mut()
        .find(|account| account.id == account_id)
    else {
        return false;
    };
    account
        .sync_tokens
        .insert(event_sync_key(calendar_id), collection.next_sync_token);
    true
}

fn remove_calendar(data: &mut GoogleData, account_id: &str, calendar_id: &str) {
    data.calendars
        .retain(|calendar| calendar.account_id != account_id || calendar.id != calendar_id);
    data.events
        .retain(|event| event.account_id != account_id || event.calendar_id != calendar_id);
    if let Some(account) = data
        .accounts
        .iter_mut()
        .find(|account| account.id == account_id)
    {
        account.sync_tokens.remove(&event_sync_key(calendar_id));
    }
}

pub fn event_sync_key(calendar_id: &str) -> String {
    format!("calendar:{calendar_id}")
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use isle_core::google::{GoogleAccount, GoogleCalendar, GoogleData, GoogleEvent};
    use url::Url;

    use super::*;

    fn account(id: &str) -> GoogleAccount {
        GoogleAccount {
            id: id.into(),
            connected: true,
            ..GoogleAccount::default()
        }
    }

    fn event(account_id: &str, calendar_id: &str, id: &str) -> GoogleEvent {
        GoogleEvent {
            account_id: account_id.into(),
            calendar_id: calendar_id.into(),
            id: id.into(),
            ical_uid: Some(format!("{id}@example.com")),
            title: id.into(),
            description: None,
            location: None,
            start: "2026-10-28T09:00:00Z".into(),
            end: "2026-10-28T10:00:00Z".into(),
            all_day: false,
            status: "confirmed".into(),
            etag: None,
            updated: None,
            recurring_event_id: None,
            original_start: None,
        }
    }

    fn event_batch(
        full_sync: bool,
        changes: Vec<EventChange>,
        next_sync_token: &str,
    ) -> SyncBatch<EventChange> {
        SyncBatch {
            full_sync,
            collection: Collection {
                changes,
                next_sync_token: next_sync_token.into(),
            },
        }
    }

    #[test]
    fn initial_sync_replaces_only_the_calendar_and_saves_checkpoint() {
        let mut data = GoogleData {
            accounts: vec![account("a"), account("b")],
            events: vec![
                event("a", "primary", "stale"),
                event("b", "primary", "kept"),
            ],
            ..GoogleData::default()
        };
        assert!(apply_events(
            &mut data,
            "a",
            "primary",
            event_batch(
                true,
                vec![EventChange::Upsert(event("a", "primary", "new"))],
                "first-checkpoint",
            ),
        ));
        assert_eq!(data.events.len(), 2);
        assert!(data.events.iter().any(|event| event.id == "new"));
        assert!(data.events.iter().any(|event| event.id == "kept"));
        assert_eq!(
            data.accounts[0]
                .sync_tokens
                .get("calendar:primary")
                .map(String::as_str),
            Some("first-checkpoint")
        );
    }

    #[test]
    fn incremental_sync_applies_cancellations_without_removing_other_occurrences() {
        let series = event("a", "primary", "series");
        let mut occurrence = event("a", "primary", "occurrence");
        occurrence.recurring_event_id = Some("series".into());
        let mut data = GoogleData {
            accounts: vec![account("a")],
            events: vec![
                series.clone(),
                occurrence.clone(),
                event("a", "primary", "other"),
            ],
            ..GoogleData::default()
        };
        assert!(apply_events(
            &mut data,
            "a",
            "primary",
            event_batch(
                false,
                vec![EventChange::Delete {
                    id: "occurrence".into(),
                    recurring_event_id: Some("series".into()),
                }],
                "incremental-1",
            ),
        ));
        assert!(!data.events.iter().any(|event| event.id == "occurrence"));
        assert!(data.events.iter().any(|event| event.id == "series"));

        assert!(apply_events(
            &mut data,
            "a",
            "primary",
            event_batch(
                false,
                vec![EventChange::Delete {
                    id: "series".into(),
                    recurring_event_id: None,
                }],
                "incremental-2",
            ),
        ));
        assert!(
            !data.events.iter().any(|event| event.id == "series"
                || event.recurring_event_id.as_deref() == Some("series"))
        );
        assert!(data.events.iter().any(|event| event.id == "other"));
    }

    #[test]
    fn calendar_updates_are_isolated_by_account() {
        let mut data = GoogleData {
            accounts: vec![account("a"), account("b")],
            calendars: vec![
                GoogleCalendar {
                    account_id: "a".into(),
                    id: "primary".into(),
                    ..GoogleCalendar::default()
                },
                GoogleCalendar {
                    account_id: "b".into(),
                    id: "primary".into(),
                    ..GoogleCalendar::default()
                },
            ],
            events: vec![
                event("a", "primary", "a-event"),
                event("b", "primary", "b-event"),
            ],
            ..GoogleData::default()
        };
        assert!(apply_calendars(
            &mut data,
            "a",
            SyncBatch {
                full_sync: false,
                collection: Collection {
                    changes: vec![CalendarChange::Upsert(GoogleCalendar {
                        account_id: "a".into(),
                        id: "primary".into(),
                        summary: "Renamed".into(),
                        ..GoogleCalendar::default()
                    })],
                    next_sync_token: "account-a-token".into(),
                },
            },
        ));
        assert_eq!(
            data.calendars
                .iter()
                .find(|calendar| calendar.account_id == "b")
                .unwrap()
                .summary,
            ""
        );
        assert!(data.events.iter().any(|event| event.id == "b-event"));
    }

    fn mock_api(responses: Vec<(u16, &'static str)>) -> (CalendarApi, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let count = stream.read(&mut chunk).unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..count]);
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).into_owned());
                let reason = if status == 200 { "OK" } else { "Gone" };
                write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let base = Url::parse(&format!("http://{address}/calendar/v3/")).unwrap();
        (CalendarApi::at(base), requests)
    }

    #[tokio::test]
    async fn expired_checkpoint_retries_full_sync() {
        let (api, requests) = mock_api(vec![
            (410, r#"{"error":{"code":410}}"#),
            (200, r#"{"items":[],"nextSyncToken":"renewed"}"#),
        ]);
        let batch = fetch_events(&api, "a", "primary", "token", Some("expired"))
            .await
            .unwrap();
        assert!(batch.full_sync);
        assert_eq!(batch.collection.next_sync_token, "renewed");
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("syncToken=expired"));
        assert!(!requests[1].contains("syncToken="));
    }

    #[tokio::test]
    async fn offline_fetch_failure_does_not_change_cached_data() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let api = CalendarApi::at(Url::parse(&format!("http://{address}/calendar/v3/")).unwrap());
        let data = GoogleData {
            accounts: vec![account("a")],
            events: vec![event("a", "primary", "cached")],
            ..GoogleData::default()
        };
        let before = data.clone();
        assert!(matches!(
            fetch_events(&api, "a", "primary", "token", None).await,
            Err(ApiError::Network)
        ));
        assert_eq!(data, before);
    }
}
