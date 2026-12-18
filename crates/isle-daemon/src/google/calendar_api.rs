// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! The Google Calendar v3 read API and its paginated collection responses.

use std::time::Duration;

use isle_core::google::{GoogleCalendar, GoogleEvent};
use serde::Deserialize;
use tokio::task::JoinError;
use url::Url;
use zeroize::Zeroizing;

const API_ROOT: &str = "https://www.googleapis.com/calendar/v3/";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CALENDAR_PAGE_SIZE: &str = "250";
const EVENT_PAGE_SIZE: &str = "2500";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiError {
    InvalidSyncToken,
    Unauthorized,
    Forbidden,
    Network,
    InvalidResponse,
    Rejected,
}

impl ApiError {
    pub fn public_message(self) -> &'static str {
        match self {
            Self::InvalidSyncToken => "Google's sync checkpoint expired; a full sync is required.",
            Self::Unauthorized => "Google authorization expired; reconnect the account.",
            Self::Forbidden => {
                "Google denied Calendar access; reconnect to grant Calendar-list access."
            }
            Self::Network => "Google Calendar could not be reached. Cached events are unchanged.",
            Self::InvalidResponse => "Google Calendar returned data Isle could not read.",
            Self::Rejected => "Google Calendar rejected the synchronization request.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarChange {
    Upsert(GoogleCalendar),
    Delete { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventChange {
    Upsert(GoogleEvent),
    Delete {
        id: String,
        recurring_event_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection<T> {
    pub changes: Vec<T>,
    pub next_sync_token: String,
}

#[derive(Clone)]
pub struct CalendarApi {
    base_url: Url,
}

impl Default for CalendarApi {
    fn default() -> Self {
        Self {
            base_url: Url::parse(API_ROOT).expect("Google Calendar API root is valid"),
        }
    }
}

impl CalendarApi {
    #[cfg(test)]
    pub(super) fn at(base_url: Url) -> Self {
        Self { base_url }
    }

    /// Fetches every page while keeping the same list parameters for sync-token validity.
    pub async fn calendar_list(
        &self,
        account_id: &str,
        token: &str,
        sync_token: Option<&str>,
    ) -> Result<Collection<CalendarChange>, ApiError> {
        let mut page_token: Option<String> = None;
        let mut changes = Vec::new();
        loop {
            let mut url = self
                .base_url
                .join("users/me/calendarList")
                .map_err(|_| ApiError::InvalidResponse)?;
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("maxResults", CALENDAR_PAGE_SIZE)
                    .append_pair("showDeleted", "true")
                    .append_pair("showHidden", "true");
                if let Some(sync_token) = sync_token {
                    query.append_pair("syncToken", sync_token);
                }
                if let Some(page_token) = &page_token {
                    query.append_pair("pageToken", page_token);
                }
            }
            let response: CalendarListResponse = get_json(url, token).await?;
            for item in response.items {
                if item.deleted.unwrap_or(false) {
                    changes.push(CalendarChange::Delete { id: item.id });
                } else {
                    changes.push(CalendarChange::Upsert(item.into_calendar(account_id)));
                }
            }
            if let Some(next) = response.next_page_token {
                page_token = Some(next);
            } else {
                return Ok(Collection {
                    changes,
                    next_sync_token: response
                        .next_sync_token
                        .filter(|token| !token.is_empty())
                        .ok_or(ApiError::InvalidResponse)?,
                });
            }
        }
    }

    /// Fetches every page with recurring instances expanded and deleted instances included.
    ///
    /// `timeMin`/`timeMax` are intentionally omitted: Google forbids them with `syncToken`.
    pub async fn events(
        &self,
        account_id: &str,
        calendar_id: &str,
        token: &str,
        sync_token: Option<&str>,
    ) -> Result<Collection<EventChange>, ApiError> {
        let mut page_token: Option<String> = None;
        let mut changes = Vec::new();
        loop {
            let mut url = self
                .base_url
                .join("calendars/")
                .map_err(|_| ApiError::InvalidResponse)?;
            url.path_segments_mut()
                .map_err(|_| ApiError::InvalidResponse)?
                .pop_if_empty()
                .push(calendar_id)
                .push("events");
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("maxResults", EVENT_PAGE_SIZE)
                    .append_pair("showDeleted", "true")
                    .append_pair("singleEvents", "true");
                if let Some(sync_token) = sync_token {
                    query.append_pair("syncToken", sync_token);
                }
                if let Some(page_token) = &page_token {
                    query.append_pair("pageToken", page_token);
                }
            }
            let response: EventsResponse = get_json(url, token).await?;
            for item in response.items {
                changes.push(item.into_change(account_id, calendar_id)?);
            }
            if let Some(next) = response.next_page_token {
                page_token = Some(next);
            } else {
                return Ok(Collection {
                    changes,
                    next_sync_token: response
                        .next_sync_token
                        .filter(|token| !token.is_empty())
                        .ok_or(ApiError::InvalidResponse)?,
                });
            }
        }
    }
}

async fn get_json<T>(url: Url, token: &str) -> Result<T, ApiError>
where
    T: for<'de> Deserialize<'de> + Send + 'static,
{
    let url = url.to_string();
    let token = Zeroizing::new(token.to_owned());
    tokio::task::spawn_blocking(move || get_json_blocking(&url, token.as_str()))
        .await
        .map_err(map_join_error)?
}

fn get_json_blocking<T>(url: &str, token: &str) -> Result<T, ApiError>
where
    T: for<'de> Deserialize<'de>,
{
    let authorization = Zeroizing::new(format!("Bearer {token}"));
    let response = ureq::get(url)
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .header("Authorization", authorization.as_str())
        .call()
        .map_err(|_| ApiError::Network)?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(match status {
            401 => ApiError::Unauthorized,
            403 => ApiError::Forbidden,
            410 => ApiError::InvalidSyncToken,
            _ => ApiError::Rejected,
        });
    }
    response
        .into_body()
        .read_json()
        .map_err(|_| ApiError::InvalidResponse)
}

fn map_join_error(_error: JoinError) -> ApiError {
    ApiError::Network
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CalendarListResponse {
    #[serde(default)]
    items: Vec<CalendarListItem>,
    next_page_token: Option<String>,
    next_sync_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CalendarListItem {
    id: String,
    summary: Option<String>,
    description: Option<String>,
    time_zone: Option<String>,
    background_color: Option<String>,
    foreground_color: Option<String>,
    selected: Option<bool>,
    primary: Option<bool>,
    access_role: Option<String>,
    etag: Option<String>,
    deleted: Option<bool>,
}

impl CalendarListItem {
    fn into_calendar(self, account_id: &str) -> GoogleCalendar {
        GoogleCalendar {
            account_id: account_id.to_owned(),
            summary: self.summary.unwrap_or_else(|| self.id.clone()),
            id: self.id,
            description: self.description,
            time_zone: self.time_zone,
            background_color: self.background_color,
            foreground_color: self.foreground_color,
            selected: self.selected.unwrap_or(true),
            primary: self.primary.unwrap_or(false),
            access_role: self.access_role,
            etag: self.etag,
            updated: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsResponse {
    #[serde(default)]
    items: Vec<ApiEvent>,
    next_page_token: Option<String>,
    next_sync_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiEvent {
    id: String,
    #[serde(rename = "iCalUID")]
    i_cal_uid: Option<String>,
    summary: Option<String>,
    description: Option<String>,
    location: Option<String>,
    start: Option<ApiEventTime>,
    end: Option<ApiEventTime>,
    status: Option<String>,
    etag: Option<String>,
    updated: Option<String>,
    recurring_event_id: Option<String>,
    original_start_time: Option<ApiEventTime>,
}

impl ApiEvent {
    fn into_change(self, account_id: &str, calendar_id: &str) -> Result<EventChange, ApiError> {
        let status = self.status.unwrap_or_else(|| "confirmed".into());
        if status == "cancelled" {
            return Ok(EventChange::Delete {
                id: self.id,
                recurring_event_id: self.recurring_event_id,
            });
        }
        let start = self.start.ok_or(ApiError::InvalidResponse)?;
        let end = self.end.ok_or(ApiError::InvalidResponse)?;
        let all_day = start.date.is_some();
        let original_start = self.original_start_time.and_then(ApiEventTime::value);
        Ok(EventChange::Upsert(GoogleEvent {
            account_id: account_id.to_owned(),
            calendar_id: calendar_id.to_owned(),
            id: self.id,
            ical_uid: self.i_cal_uid,
            title: self.summary.unwrap_or_else(|| "Untitled".into()),
            description: self.description,
            location: self.location,
            start: start.value().ok_or(ApiError::InvalidResponse)?,
            end: end.value().ok_or(ApiError::InvalidResponse)?,
            all_day,
            status,
            etag: self.etag,
            updated: self.updated,
            recurring_event_id: self.recurring_event_id,
            original_start,
        }))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiEventTime {
    date: Option<String>,
    date_time: Option<String>,
}

impl ApiEventTime {
    fn value(self) -> Option<String> {
        self.date_time.or(self.date)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;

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
    async fn calendar_list_follows_pages_and_uses_the_final_sync_token() {
        let (api, requests) = mock_api(vec![
            (
                200,
                r#"{"items":[{"id":"primary","summary":"Home","selected":true}],"nextPageToken":"next"}"#,
            ),
            (
                200,
                r#"{"items":[{"id":"work","summary":"Work","selected":false}],"nextSyncToken":"checkpoint"}"#,
            ),
        ]);
        let result = api.calendar_list("account", "token", None).await.unwrap();
        assert_eq!(result.changes.len(), 2);
        assert_eq!(result.next_sync_token, "checkpoint");
        let calendars = result
            .changes
            .into_iter()
            .map(|change| match change {
                CalendarChange::Upsert(calendar) => calendar,
                CalendarChange::Delete { .. } => panic!("unexpected deleted calendar"),
            })
            .collect::<Vec<_>>();
        assert!(calendars[0].selected);
        assert!(!calendars[1].selected);

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("GET /calendar/v3/users/me/calendarList?"));
        assert!(requests[0].contains("showDeleted=true"));
        assert!(requests[1].contains("pageToken=next"));
    }

    #[tokio::test]
    async fn event_pages_expand_recurring_instances_and_include_cancellations() {
        let (api, requests) = mock_api(vec![
            (
                200,
                r#"{"items":[{"id":"instance-1","iCalUID":"series@example.com","summary":"Standup","start":{"dateTime":"2026-10-28T09:00:00-07:00"},"end":{"dateTime":"2026-10-28T09:30:00-07:00"},"recurringEventId":"series","originalStartTime":{"dateTime":"2026-10-28T09:00:00-07:00"}}],"nextPageToken":"next"}"#,
            ),
            (
                200,
                r#"{"items":[{"id":"instance-2","status":"cancelled","recurringEventId":"series"}],"nextSyncToken":"event-checkpoint"}"#,
            ),
        ]);
        let result = api
            .events("account", "primary", "token", None)
            .await
            .unwrap();
        assert_eq!(result.next_sync_token, "event-checkpoint");
        assert_eq!(result.changes.len(), 2);
        match &result.changes[0] {
            EventChange::Upsert(event) => {
                assert_eq!(event.ical_uid.as_deref(), Some("series@example.com"));
                assert_eq!(event.recurring_event_id.as_deref(), Some("series"));
                assert_eq!(
                    event.original_start.as_deref(),
                    Some("2026-10-28T09:00:00-07:00")
                );
                assert_eq!(event.status, "confirmed");
            }
            EventChange::Delete { .. } => panic!("unexpected deleted event"),
        }
        assert!(matches!(
            &result.changes[1],
            EventChange::Delete { id, recurring_event_id }
                if id == "instance-2" && recurring_event_id.as_deref() == Some("series")
        ));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("singleEvents=true"));
        assert!(requests[0].contains("showDeleted=true"));
        assert!(!requests[0].contains("timeMin="));
        assert!(requests[1].contains("pageToken=next"));
    }

    #[tokio::test]
    async fn expired_sync_token_is_reported_for_recovery() {
        let (api, _) = mock_api(vec![(410, r#"{"error":{"code":410}}"#)]);
        assert_eq!(
            api.events("account", "primary", "token", Some("expired"))
                .await,
            Err(ApiError::InvalidSyncToken)
        );
    }
}
