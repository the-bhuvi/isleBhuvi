// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Google Tasks v1 read/write API. Requests run on blocking workers because ureq is synchronous.

use std::time::Duration;

use isle_core::google::{GoogleTask, GoogleTaskList};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::task::JoinError;
use url::Url;
use zeroize::Zeroizing;

const API_ROOT: &str = "https://tasks.googleapis.com/tasks/v1/";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const TASK_LIST_PAGE_SIZE: &str = "1000";
const TASK_PAGE_SIZE: &str = "100";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiError {
    Unauthorized,
    Forbidden,
    Conflict,
    NotFound,
    Network,
    InvalidResponse,
    InvalidInput,
    Rejected,
}

impl ApiError {
    pub fn public_message(self) -> &'static str {
        match self {
            Self::Unauthorized => "Google authorization expired; reconnect the account.",
            Self::Forbidden => "Google denied access to Tasks.",
            Self::Conflict => {
                "This Google task changed elsewhere. Refresh before editing it again."
            }
            Self::NotFound => "The Google task or task list no longer exists.",
            Self::Network => "Google Tasks could not be reached. Cached tasks are unchanged.",
            Self::InvalidResponse => "Google Tasks returned data Isle could not read.",
            Self::InvalidInput => "The task title, notes or date is invalid.",
            Self::Rejected => "Google Tasks rejected the request.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskChange {
    Upsert(GoogleTask),
    Delete { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCollection {
    pub changes: Vec<TaskChange>,
}

#[derive(Clone)]
pub struct TasksApi {
    base_url: Url,
}

impl Default for TasksApi {
    fn default() -> Self {
        Self {
            base_url: Url::parse(API_ROOT).expect("Google Tasks API root is valid"),
        }
    }
}

impl TasksApi {
    #[cfg(test)]
    pub(super) fn at(base_url: Url) -> Self {
        Self { base_url }
    }

    pub async fn task_lists(
        &self,
        account_id: &str,
        token: &str,
    ) -> Result<Vec<GoogleTaskList>, ApiError> {
        let mut page_token: Option<String> = None;
        let mut lists = Vec::new();
        loop {
            let mut url = self.endpoint(&["users", "@me", "lists"])?;
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("maxResults", TASK_LIST_PAGE_SIZE);
                if let Some(page_token) = &page_token {
                    query.append_pair("pageToken", page_token);
                }
            }
            let response: TaskListResponse = get_json(url, token).await?;
            lists.extend(
                response
                    .items
                    .into_iter()
                    .map(|list| list.into_list(account_id)),
            );
            if let Some(next) = response.next_page_token {
                page_token = Some(next);
            } else {
                return Ok(lists);
            }
        }
    }

    pub async fn create_task_list(
        &self,
        account_id: &str,
        token: &str,
        title: &str,
    ) -> Result<GoogleTaskList, ApiError> {
        let body = task_list_body(title)?;
        let response: ApiTaskList = send_json(
            self.endpoint(&["users", "@me", "lists"])?,
            token,
            None,
            &body,
            "POST",
        )
        .await?;
        Ok(response.into_list(account_id))
    }

    pub async fn rename_task_list(
        &self,
        account_id: &str,
        list_id: &str,
        token: &str,
        expected_etag: &str,
        title: &str,
    ) -> Result<GoogleTaskList, ApiError> {
        if expected_etag.is_empty() || title.trim().is_empty() || title.chars().count() > 1024 {
            return Err(ApiError::InvalidInput);
        }
        let current: ApiTaskList =
            get_json(self.endpoint(&["users", "@me", "lists", list_id])?, token).await?;
        if current.etag.as_deref() != Some(expected_etag) {
            return Err(ApiError::Conflict);
        }
        let body = task_list_body(title)?;
        let response: ApiTaskList = send_json(
            self.endpoint(&["users", "@me", "lists", list_id])?,
            token,
            Some(expected_etag),
            &body,
            "PUT",
        )
        .await?;
        Ok(response.into_list(account_id))
    }

    pub async fn delete_task_list(
        &self,
        list_id: &str,
        token: &str,
        expected_etag: &str,
    ) -> Result<(), ApiError> {
        let current: ApiTaskList =
            get_json(self.endpoint(&["users", "@me", "lists", list_id])?, token).await?;
        if expected_etag.is_empty() || current.etag.as_deref() != Some(expected_etag) {
            return Err(ApiError::Conflict);
        }
        delete(
            self.endpoint(&["users", "@me", "lists", list_id])?,
            token,
            expected_etag,
        )
        .await
    }

    /// Fetches a full list on first sync/full reconciliation, or changes since `updated_min_ms`.
    /// Tasks has no sync-token parameter; deleted and hidden tasks are explicitly included.
    pub async fn tasks(
        &self,
        account_id: &str,
        list_id: &str,
        token: &str,
        updated_min_ms: Option<i64>,
    ) -> Result<TaskCollection, ApiError> {
        let mut page_token: Option<String> = None;
        let mut changes = Vec::new();
        loop {
            let mut url = self.endpoint(&["lists", list_id, "tasks"])?;
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("maxResults", TASK_PAGE_SIZE)
                    .append_pair("showCompleted", "true")
                    .append_pair("showDeleted", "true")
                    .append_pair("showHidden", "true");
                if let Some(updated_min_ms) = updated_min_ms {
                    let updated_min = jiff::Timestamp::from_millisecond(updated_min_ms)
                        .map_err(|_| ApiError::InvalidInput)?
                        .to_string();
                    query.append_pair("updatedMin", &updated_min);
                }
                if let Some(page_token) = &page_token {
                    query.append_pair("pageToken", page_token);
                }
            }
            let response: TaskResponse = get_json(url, token).await?;
            for task in response.items {
                changes.push(task.into_change(account_id, list_id)?);
            }
            if let Some(next) = response.next_page_token {
                page_token = Some(next);
            } else {
                return Ok(TaskCollection { changes });
            }
        }
    }

    pub async fn create_task(
        &self,
        account_id: &str,
        list_id: &str,
        token: &str,
        title: &str,
        notes: &str,
        due_date: Option<&str>,
        parent_id: Option<&str>,
    ) -> Result<GoogleTask, ApiError> {
        let body = task_body(Some(title), Some(notes), due_date, None)?;
        let mut url = self.endpoint(&["lists", list_id, "tasks"])?;
        if let Some(parent_id) = parent_id {
            url.query_pairs_mut().append_pair("parent", parent_id);
        }
        let response: TaskResource = send_json(url, token, None, &body, "POST").await?;
        response.into_task(account_id, list_id)
    }

    pub async fn move_task(
        &self,
        account_id: &str,
        list_id: &str,
        task_id: &str,
        token: &str,
        parent_id: Option<&str>,
        previous_id: Option<&str>,
    ) -> Result<GoogleTask, ApiError> {
        if parent_id == Some(task_id) || previous_id == Some(task_id) {
            return Err(ApiError::InvalidInput);
        }
        let mut url = self.endpoint(&["lists", list_id, "tasks", task_id, "move"])?;
        {
            let mut query = url.query_pairs_mut();
            if let Some(parent_id) = parent_id {
                query.append_pair("parent", parent_id);
            }
            if let Some(previous_id) = previous_id {
                query.append_pair("previous", previous_id);
            }
        }
        let task: TaskResource = post_empty_json(url, token).await?;
        task.into_task(account_id, list_id)
    }

    pub async fn update_task(
        &self,
        account_id: &str,
        list_id: &str,
        task_id: &str,
        token: &str,
        expected_etag: &str,
        title: &str,
        notes: &str,
        due_date: Option<&str>,
    ) -> Result<GoogleTask, ApiError> {
        let current = self.get_task(list_id, task_id, token).await?;
        if expected_etag.is_empty() || current.etag.as_deref() != Some(expected_etag) {
            return Err(ApiError::Conflict);
        }
        let body = task_body(Some(title), Some(notes), due_date, None)?;
        let url = self.endpoint(&["lists", list_id, "tasks", task_id])?;
        let response: TaskResource =
            send_json(url, token, Some(expected_etag), &body, "PATCH").await?;
        response.into_task(account_id, list_id)
    }

    pub async fn set_completed(
        &self,
        account_id: &str,
        list_id: &str,
        task_id: &str,
        token: &str,
        expected_etag: &str,
        completed: bool,
    ) -> Result<GoogleTask, ApiError> {
        let current = self.get_task(list_id, task_id, token).await?;
        if expected_etag.is_empty() || current.etag.as_deref() != Some(expected_etag) {
            return Err(ApiError::Conflict);
        }
        let body = serde_json::json!({
            "status": if completed { "completed" } else { "needsAction" }
        });
        let url = self.endpoint(&["lists", list_id, "tasks", task_id])?;
        let response: TaskResource =
            send_json(url, token, Some(expected_etag), &body, "PATCH").await?;
        response.into_task(account_id, list_id)
    }

    pub async fn delete_task(
        &self,
        list_id: &str,
        task_id: &str,
        token: &str,
        expected_etag: &str,
    ) -> Result<(), ApiError> {
        let current = self.get_task(list_id, task_id, token).await?;
        if expected_etag.is_empty() || current.etag.as_deref() != Some(expected_etag) {
            return Err(ApiError::Conflict);
        }
        let url = self
            .endpoint(&["lists", list_id, "tasks", task_id])?
            .to_string();
        let token = Zeroizing::new(token.to_owned());
        let expected_etag = expected_etag.to_owned();
        tokio::task::spawn_blocking(move || {
            let authorization = Zeroizing::new(format!("Bearer {}", token.as_str()));
            let response = ureq::delete(&url)
                .config()
                .http_status_as_error(false)
                .timeout_global(Some(REQUEST_TIMEOUT))
                .build()
                .header("Authorization", authorization.as_str())
                .header("If-Match", &expected_etag)
                .call()
                .map_err(|_| ApiError::Network)?;
            check_status(response.status().as_u16())
        })
        .await
        .map_err(map_join_error)?
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url, ApiError> {
        let mut url = self.base_url.clone();
        let mut path = url
            .path_segments_mut()
            .map_err(|_| ApiError::InvalidResponse)?;
        path.pop_if_empty();
        for segment in segments {
            path.push(segment);
        }
        drop(path);
        Ok(url)
    }

    async fn get_task(
        &self,
        list_id: &str,
        task_id: &str,
        token: &str,
    ) -> Result<TaskResource, ApiError> {
        get_json(self.endpoint(&["lists", list_id, "tasks", task_id])?, token).await
    }
}

fn task_body(
    title: Option<&str>,
    notes: Option<&str>,
    due_date: Option<&str>,
    status: Option<&str>,
) -> Result<Value, ApiError> {
    if title.is_some_and(|title| title.trim().is_empty())
        || title.is_some_and(|title| title.chars().count() > 1024)
        || notes.is_some_and(|notes| notes.chars().count() > 8192)
    {
        return Err(ApiError::InvalidInput);
    }
    if let Some(date) = due_date.filter(|date| !date.is_empty()) {
        date.parse::<jiff::civil::Date>()
            .map_err(|_| ApiError::InvalidInput)?;
    }
    let mut body = serde_json::Map::new();
    if let Some(title) = title {
        body.insert("title".into(), Value::String(title.trim().into()));
    }
    if let Some(notes) = notes {
        body.insert("notes".into(), Value::String(notes.into()));
    }
    if let Some(due_date) = due_date {
        body.insert(
            "due".into(),
            if due_date.is_empty() {
                Value::Null
            } else {
                Value::String(format!("{due_date}T00:00:00.000Z"))
            },
        );
    }
    if let Some(status) = status {
        body.insert("status".into(), Value::String(status.into()));
    }
    Ok(Value::Object(body))
}

fn task_list_body(title: &str) -> Result<Value, ApiError> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 1024 {
        return Err(ApiError::InvalidInput);
    }
    Ok(serde_json::json!({"title": title}))
}

async fn delete(url: Url, token: &str, etag: &str) -> Result<(), ApiError> {
    let url = url.to_string();
    let token = Zeroizing::new(token.to_owned());
    let etag = etag.to_owned();
    tokio::task::spawn_blocking(move || {
        let authorization = Zeroizing::new(format!("Bearer {}", token.as_str()));
        let response = ureq::delete(&url)
            .config()
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .header("Authorization", authorization.as_str())
            .header("If-Match", &etag)
            .call()
            .map_err(|_| ApiError::Network)?;
        check_status(response.status().as_u16())
    })
    .await
    .map_err(map_join_error)?
}

async fn post_empty_json<T>(url: Url, token: &str) -> Result<T, ApiError>
where
    T: for<'de> Deserialize<'de> + Send + 'static,
{
    let url = url.to_string();
    let token = Zeroizing::new(token.to_owned());
    tokio::task::spawn_blocking(move || {
        let authorization = Zeroizing::new(format!("Bearer {}", token.as_str()));
        let response = ureq::post(&url)
            .config()
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .header("Authorization", authorization.as_str())
            .send_empty()
            .map_err(|_| ApiError::Network)?;
        check_status(response.status().as_u16())?;
        response
            .into_body()
            .read_json()
            .map_err(|_| ApiError::InvalidResponse)
    })
    .await
    .map_err(map_join_error)?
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
    check_status(response.status().as_u16())?;
    response
        .into_body()
        .read_json()
        .map_err(|_| ApiError::InvalidResponse)
}

async fn send_json<T>(
    url: Url,
    token: &str,
    etag: Option<&str>,
    body: &Value,
    method: &str,
) -> Result<T, ApiError>
where
    T: for<'de> Deserialize<'de> + Send + 'static,
{
    let url = url.to_string();
    let token = Zeroizing::new(token.to_owned());
    let etag = etag.map(str::to_owned);
    let body = body.clone();
    let method = method.to_owned();
    tokio::task::spawn_blocking(move || {
        let authorization = Zeroizing::new(format!("Bearer {}", token.as_str()));
        let mut request = match method.as_str() {
            "POST" => ureq::post(&url),
            "PUT" => ureq::put(&url),
            _ => ureq::patch(&url),
        }
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .header("Authorization", authorization.as_str());
        if let Some(etag) = etag.as_deref() {
            request = request.header("If-Match", etag);
        }
        let response = request.send_json(body).map_err(|_| ApiError::Network)?;
        check_status(response.status().as_u16())?;
        response
            .into_body()
            .read_json()
            .map_err(|_| ApiError::InvalidResponse)
    })
    .await
    .map_err(map_join_error)?
}

fn check_status(status: u16) -> Result<(), ApiError> {
    match status {
        200..=299 => Ok(()),
        401 => Err(ApiError::Unauthorized),
        403 => Err(ApiError::Forbidden),
        404 => Err(ApiError::NotFound),
        409 | 412 => Err(ApiError::Conflict),
        _ => Err(ApiError::Rejected),
    }
}

fn map_join_error(_error: JoinError) -> ApiError {
    ApiError::Network
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskListResponse {
    #[serde(default)]
    items: Vec<ApiTaskList>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiTaskList {
    id: String,
    title: Option<String>,
    etag: Option<String>,
    updated: Option<String>,
}

impl ApiTaskList {
    fn into_list(self, account_id: &str) -> GoogleTaskList {
        GoogleTaskList {
            account_id: account_id.into(),
            title: self.title.unwrap_or_else(|| self.id.clone()),
            id: self.id,
            selected: true,
            etag: self.etag,
            updated: self.updated,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskResponse {
    #[serde(default)]
    items: Vec<TaskResource>,
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskResource {
    id: String,
    title: Option<String>,
    notes: Option<String>,
    due: Option<String>,
    status: Option<String>,
    completed: Option<String>,
    deleted: Option<bool>,
    hidden: Option<bool>,
    etag: Option<String>,
    updated: Option<String>,
    parent: Option<String>,
    position: Option<String>,
}

impl TaskResource {
    fn into_change(self, account_id: &str, list_id: &str) -> Result<TaskChange, ApiError> {
        if self.deleted.unwrap_or(false) {
            return Ok(TaskChange::Delete { id: self.id });
        }
        Ok(TaskChange::Upsert(self.into_task(account_id, list_id)?))
    }

    fn into_task(self, account_id: &str, list_id: &str) -> Result<GoogleTask, ApiError> {
        let due_date = self
            .due
            .map(|due| {
                let date = due.split('T').next().unwrap_or_default();
                date.parse::<jiff::civil::Date>()
                    .map_err(|_| ApiError::InvalidResponse)?;
                Ok(date.to_owned())
            })
            .transpose()?;
        Ok(GoogleTask {
            account_id: account_id.into(),
            task_list_id: list_id.into(),
            id: self.id,
            title: self.title.unwrap_or_else(|| "Untitled".into()),
            notes: self.notes,
            due_date,
            completed: self.status.as_deref() == Some("completed"),
            hidden: self.hidden.unwrap_or(false),
            completed_at: self.completed,
            etag: self.etag,
            updated: self.updated,
            parent_id: self.parent,
            position: self.position,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;

    fn mock_api(responses: Vec<(u16, &'static str)>) -> (TasksApi, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                loop {
                    let count = stream.read(&mut chunk).unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..count]);
                    let header_end = request
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .map(|index| index + 4);
                    if let Some(header_end) = header_end {
                        let header = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = header
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= header_end + content_length {
                            break;
                        }
                    }
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).into_owned());
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    404 => "Not Found",
                    412 => "Precondition Failed",
                    _ => "Error",
                };
                write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let base = Url::parse(&format!("http://{address}/tasks/v1/")).unwrap();
        (TasksApi::at(base), requests)
    }

    fn request_body(request: &str) -> Value {
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(body).unwrap()
    }

    const TASK: &str = r#"{"id":"task-1","title":"Read","notes":"Chapter 2","due":"2026-12-10T00:00:00.000Z","status":"needsAction","etag":"etag-1","updated":"2026-12-09T12:00:00Z"}"#;

    #[tokio::test]
    async fn task_lists_follow_pagination() {
        let (api, requests) = mock_api(vec![
            (
                200,
                r#"{"items":[{"id":"list-a","title":"Personal","etag":"list-etag"}],"nextPageToken":"next"}"#,
            ),
            (200, r#"{"items":[{"id":"list-b","title":"Work"}]}"#),
        ]);
        let lists = api.task_lists("account-a", "access").await.unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].account_id, "account-a");
        assert!(lists[0].selected);
        assert_eq!(lists[0].etag.as_deref(), Some("list-etag"));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("GET /tasks/v1/users/"));
        assert!(requests[1].contains("pageToken=next"));
    }

    #[tokio::test]
    async fn tasks_include_hidden_completed_and_deleted_records_across_pages() {
        let (api, requests) = mock_api(vec![
            (
                200,
                r#"{"items":[{"id":"task-1","title":"Read","status":"completed","hidden":true,"completed":"2026-12-09T12:00:00Z","due":"2026-12-10T00:00:00Z","etag":"e1"}],"nextPageToken":"next"}"#,
            ),
            (200, r#"{"items":[{"id":"task-2","deleted":true}]}"#),
        ]);
        let result = api
            .tasks("account-a", "list-a", "access", Some(1_798_900_000_000))
            .await
            .unwrap();
        assert_eq!(result.changes.len(), 2);
        match &result.changes[0] {
            TaskChange::Upsert(task) => {
                assert!(task.completed);
                assert!(task.hidden);
                assert_eq!(task.due_date.as_deref(), Some("2026-12-10"));
            }
            TaskChange::Delete { .. } => panic!("expected completed task"),
        }
        assert!(matches!(&result.changes[1], TaskChange::Delete { id } if id == "task-2"));
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("showCompleted=true"));
        assert!(requests[0].contains("showDeleted=true"));
        assert!(requests[0].contains("showHidden=true"));
        assert!(requests[0].contains("updatedMin="));
        assert!(requests[1].contains("pageToken=next"));
        assert!(!requests[0].contains("syncToken="));
    }

    #[tokio::test]
    async fn create_preserves_date_only_due_dates() {
        let (api, requests) = mock_api(vec![(
            200,
            r#"{"id":"task-1","title":"Read","notes":"Chapter 2","due":"2026-12-10T00:00:00.000Z","status":"needsAction","etag":"etag-1","parent":"parent-1","position":"00000000000000000001"}"#,
        )]);
        let task = api
            .create_task(
                "account-a",
                "list-a",
                "access",
                " Read ",
                "Chapter 2",
                Some("2026-12-10"),
                Some("parent-1"),
            )
            .await
            .unwrap();
        assert_eq!(task.title, "Read");
        assert_eq!(task.due_date.as_deref(), Some("2026-12-10"));
        assert_eq!(task.parent_id.as_deref(), Some("parent-1"));
        assert_eq!(task.position.as_deref(), Some("00000000000000000001"));
        let requests = requests.lock().unwrap();
        assert!(requests[0].starts_with("POST "));
        assert!(requests[0].contains("parent=parent-1"));
        assert_eq!(
            request_body(&requests[0])["due"],
            "2026-12-10T00:00:00.000Z"
        );
    }

    #[tokio::test]
    async fn task_list_crud_uses_google_resources_and_etags() {
        let (api, requests) = mock_api(vec![
            (200, r#"{"id":"list-a","title":"Personal","etag":"list-1"}"#),
            (200, r#"{"id":"list-a","title":"Personal","etag":"list-1"}"#),
            (200, r#"{"id":"list-a","title":"Work","etag":"list-2"}"#),
            (200, r#"{"id":"list-a","title":"Work","etag":"list-2"}"#),
            (204, ""),
        ]);
        let created = api
            .create_task_list("account-a", "access", "Personal")
            .await
            .unwrap();
        assert_eq!(created.title, "Personal");
        let renamed = api
            .rename_task_list("account-a", "list-a", "access", "list-1", "Work")
            .await
            .unwrap();
        assert_eq!(renamed.title, "Work");
        api.delete_task_list("list-a", "access", "list-2")
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert!(requests[0].starts_with("POST /tasks/v1/users/"));
        assert_eq!(request_body(&requests[0])["title"], "Personal");
        assert!(requests[1].starts_with("GET /tasks/v1/users/"));
        assert!(requests[2].starts_with("PUT /tasks/v1/users/"));
        assert!(
            requests[2]
                .to_ascii_lowercase()
                .contains("if-match: list-1")
        );
        assert!(requests[3].starts_with("GET /tasks/v1/users/"));
        assert!(requests[4].starts_with("DELETE /tasks/v1/users/"));
    }

    #[tokio::test]
    async fn move_task_supports_subtask_parent_and_ordering_query() {
        let (api, requests) = mock_api(vec![(
            200,
            r#"{"id":"task-1","title":"Read","parent":"parent-1","position":"00000000000000000002"}"#,
        )]);
        let moved = api
            .move_task(
                "account-a",
                "list-a",
                "task-1",
                "access",
                Some("parent-1"),
                Some("sibling-1"),
            )
            .await
            .unwrap();
        assert_eq!(moved.parent_id.as_deref(), Some("parent-1"));
        assert_eq!(moved.position.as_deref(), Some("00000000000000000002"));
        let requests = requests.lock().unwrap();
        assert!(requests[0].starts_with("POST /tasks/v1/lists/list-a/tasks/task-1/move?"));
        assert!(requests[0].contains("parent=parent-1"));
        assert!(requests[0].contains("previous=sibling-1"));
    }

    #[tokio::test]
    async fn edit_uses_etag_and_rejects_a_stale_remote_task() {
        let (api, requests) = mock_api(vec![
            (200, TASK),
            (
                200,
                r#"{"id":"task-1","title":"Read more","notes":"Chapter 3","status":"needsAction","etag":"etag-2"}"#,
            ),
        ]);
        let updated = api
            .update_task(
                "account-a",
                "list-a",
                "task-1",
                "access",
                "etag-1",
                "Read more",
                "Chapter 3",
                None,
            )
            .await
            .unwrap();
        assert_eq!(updated.title, "Read more");
        let requests = requests.lock().unwrap();
        assert!(requests[0].starts_with("GET "));
        assert!(requests[1].starts_with("PATCH "));
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("if-match: etag-1")
        );

        let (api, requests) = mock_api(vec![(
            200,
            r#"{"id":"task-1","title":"Remote edit","etag":"new-etag"}"#,
        )]);
        assert_eq!(
            api.update_task(
                "account-a",
                "list-a",
                "task-1",
                "access",
                "old-etag",
                "Local edit",
                "",
                None,
            )
            .await,
            Err(ApiError::Conflict)
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn completion_can_be_set_and_reopened_and_delete_is_conditional() {
        let (api, requests) = mock_api(vec![
            (200, TASK),
            (
                200,
                r#"{"id":"task-1","title":"Read","status":"completed","completed":"2026-12-10T00:00:00Z","etag":"etag-2"}"#,
            ),
            (
                200,
                r#"{"id":"task-1","title":"Read","status":"completed","completed":"2026-12-10T00:00:00Z","etag":"etag-2"}"#,
            ),
            (
                200,
                r#"{"id":"task-1","title":"Read","status":"needsAction","etag":"etag-3"}"#,
            ),
        ]);
        assert!(
            api.set_completed("account-a", "list-a", "task-1", "access", "etag-1", true)
                .await
                .unwrap()
                .completed
        );
        let reopened = api
            .set_completed("account-a", "list-a", "task-1", "access", "etag-2", false)
            .await
            .unwrap();
        assert!(!reopened.completed);
        let requests = requests.lock().unwrap();
        assert_eq!(request_body(&requests[1])["status"], "completed");
        assert_eq!(request_body(&requests[3])["status"], "needsAction");
        drop(requests);

        let (api, requests) = mock_api(vec![(200, TASK), (204, "")]);
        api.delete_task("list-a", "task-1", "access", "etag-1")
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert!(requests[1].starts_with("DELETE "));
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("if-match: etag-1")
        );
    }

    #[tokio::test]
    async fn invalid_due_dates_are_rejected_before_network_requests() {
        let (api, requests) = mock_api(Vec::new());
        assert_eq!(
            api.create_task(
                "account-a",
                "list-a",
                "access",
                "Read",
                "",
                Some("2026-02-30"),
                None,
            )
            .await,
            Err(ApiError::InvalidInput)
        );
        assert!(requests.lock().unwrap().is_empty());
    }

    #[test]
    fn api_errors_preserve_authentication_and_conflict_states() {
        assert_eq!(check_status(401), Err(ApiError::Unauthorized));
        assert_eq!(check_status(403), Err(ApiError::Forbidden));
        assert_eq!(check_status(404), Err(ApiError::NotFound));
        assert_eq!(check_status(409), Err(ApiError::Conflict));
        assert_eq!(check_status(412), Err(ApiError::Conflict));
        assert_eq!(check_status(500), Err(ApiError::Rejected));
    }
}
