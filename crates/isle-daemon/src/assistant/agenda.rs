// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! The user's own to-dos, events and reminders, plus the active Google account's cached tasks and
//! calendar events, summed up for the AI so it can answer "what do I have today?".

use std::collections::HashSet;
use std::fmt::Write;

use isle_core::calendar::Event;
use isle_core::google::{GoogleData, GoogleEvent, GoogleTask};
use isle_core::reminders::Reminder;
use isle_core::todo::TodoItem;
use jiff::civil::Date;
use jiff::{Timestamp, ToSpan, ZonedDateTime};
use zbus::object_server::InterfaceRef;

use crate::calendar::CalendarService;
use crate::google::GoogleService;
use crate::reminders::RemindersService;
use crate::todo::TodoService;

/// Each list shows at most this many items.
const MAX_ITEMS: usize = 15;
/// A longer title is cut to this many characters.
const MAX_TITLE_CHARS: usize = 100;
/// Events are listed for today and this many days after.
const DAYS_AHEAD: i64 = 6;

/// The services that keep the user's data.
pub struct Sources {
    pub todo: InterfaceRef<TodoService>,
    pub calendar: InterfaceRef<CalendarService>,
    pub google: InterfaceRef<GoogleService>,
    pub reminders: InterfaceRef<RemindersService>,
}

impl Sources {
    /// The summary as of now.
    pub async fn summary(&self) -> String {
        let todo = self.todo.get().await;
        let calendar = self.calendar.get().await;
        let google = self.google.get().await.assistant_data();
        let reminders = self.reminders.get().await;
        let now = crate::clock::local_now();
        let mut text = summary(
            todo.list().items(),
            calendar.calendar().events(),
            reminders.reminders().items(),
            &now,
        );
        let google = google_summary(&google, &now);
        if !google.is_empty() {
            text.push('\n');
            text.push_str(&google);
        }
        text
    }
}

/// Open to-dos, events from today to six days on, and pending reminders, in plain text.
pub fn summary(
    todos: &[TodoItem],
    events: &[Event],
    reminders: &[Reminder],
    now: &ZonedDateTime,
) -> String {
    let mut text = String::new();

    let open = todos.iter().filter(|todo| !todo.done);
    list(
        &mut text,
        "Open to-dos",
        open.map(|todo| format!("[#{}] {}", todo.id, title(&todo.title))),
    );

    let today = now.date();
    let last = today.checked_add(DAYS_AHEAD.days()).unwrap_or(today);
    let mut coming: Vec<(Date, &Event)> = events
        .iter()
        .filter_map(|event| {
            let day = Date::strptime("%Y-%m-%d", &event.date).ok()?;
            (today..=last).contains(&day).then_some((day, event))
        })
        .collect();
    // All-day events (no start) come first in their day.
    coming.sort_by(|(a_day, a), (b_day, b)| (a_day, &a.start).cmp(&(b_day, &b.start)));
    let heading = format!("Calendar, {today} to {last}");
    list(
        &mut text,
        &heading,
        coming.into_iter().map(|(day, event)| {
            let time = match (&event.start, &event.end) {
                (Some(start), Some(end)) => format!("{start}-{end}"),
                (Some(start), None) => start.clone(),
                (None, _) => "all day".into(),
            };
            format!(
                "[#{}] {}, {time}: {}",
                event.id,
                day.strftime("%a %Y-%m-%d"),
                title(&event.title)
            )
        }),
    );

    let timezone = now.time_zone();
    list(
        &mut text,
        "Reminders",
        reminders.iter().filter_map(|reminder| {
            let due = Timestamp::from_millisecond(reminder.due_ms)
                .ok()?
                .to_zoned_datetime(timezone.clone());
            let due = due.strftime("%a %Y-%m-%d %H:%M");
            Some(format!(
                "[#{}] {due}: {}",
                reminder.id,
                title(&reminder.text)
            ))
        }),
    );
    text.truncate(text.trim_end().len());
    text
}

/// Open tasks from the active Google account's selected task lists, and events from its selected
/// calendars from today to six days on, in plain text. Empty when there is no active Google account.
pub fn google_summary(data: &GoogleData, now: &ZonedDateTime) -> String {
    let Some(active_id) = data.active_account_id.as_deref() else {
        return String::new();
    };
    if !data.accounts.iter().any(|account| account.id == active_id) {
        return String::new();
    }
    let mut text = String::new();

    let selected_lists: HashSet<&str> = data
        .task_lists
        .iter()
        .filter(|list| list.account_id == active_id && list.selected)
        .map(|list| list.id.as_str())
        .collect();
    let mut tasks: Vec<&GoogleTask> = data
        .tasks
        .iter()
        .filter(|task| {
            task.account_id == active_id
                && selected_lists.contains(task.task_list_id.as_str())
                && !task.hidden
                && !task.completed
        })
        .collect();
    tasks.sort_by(|left, right| {
        left.due_date
            .is_none()
            .cmp(&right.due_date.is_none())
            .then_with(|| left.due_date.cmp(&right.due_date))
    });
    list(
        &mut text,
        "Google Tasks",
        tasks.into_iter().map(|task| {
            let due = task
                .due_date
                .as_deref()
                .map_or_else(|| "no due date".to_owned(), |date| format!("due {date}"));
            format!("{due}: {}", title(&task.title))
        }),
    );

    let selected_calendars: HashSet<&str> = data
        .calendars
        .iter()
        .filter(|calendar| calendar.account_id == active_id && calendar.selected)
        .map(|calendar| calendar.id.as_str())
        .collect();
    let today = now.date();
    let last = today.checked_add(DAYS_AHEAD.days()).unwrap_or(today);
    let timezone = now.time_zone();
    let mut coming: Vec<(Date, String, &GoogleEvent)> = data
        .events
        .iter()
        .filter(|event| {
            event.account_id == active_id
                && selected_calendars.contains(event.calendar_id.as_str())
                && event.status != "cancelled"
        })
        .filter_map(|event| {
            if event.all_day {
                let day = Date::strptime("%Y-%m-%d", &event.start).ok()?;
                // All-day ends are exclusive dates.
                let ends_after_today = Date::strptime("%Y-%m-%d", &event.end)
                    .ok()
                    .is_none_or(|end| end > today);
                (day <= last && ends_after_today).then(|| (day, String::new(), event))
            } else {
                let start = event
                    .start
                    .parse::<Timestamp>()
                    .ok()?
                    .to_zoned_datetime(timezone.clone());
                let day = start.date();
                if !(today..=last).contains(&day) {
                    return None;
                }
                let from = start.strftime("%H:%M").to_string();
                let time = event
                    .end
                    .parse::<Timestamp>()
                    .ok()
                    .map(|end| end.to_zoned_datetime(timezone.clone()))
                    .filter(|end| end.date() == day)
                    .map_or_else(|| from.clone(), |end| format!("{from}-{}", end.strftime("%H:%M")));
                Some((day, time, event))
            }
        })
        .collect();
    coming.sort_by(|(a_day, a_start, a), (b_day, b_start, b)| {
        (a_day, a_start, &a.title).cmp(&(b_day, b_start, &b.title))
    });
    let heading = format!("Google Calendar, {today} to {last}");
    list(
        &mut text,
        &heading,
        coming.into_iter().map(|(day, time, event)| {
            let time = if event.all_day {
                "all day".to_owned()
            } else {
                time
            };
            format!(
                "{}, {}: {}",
                day.strftime("%a %Y-%m-%d"),
                time,
                title(&event.title)
            )
        }),
    );
    text.truncate(text.trim_end().len());
    text
}

/// Writes a heading and up to [`MAX_ITEMS`] items, or "none".
fn list(text: &mut String, heading: &str, items: impl Iterator<Item = String>) {
    let items: Vec<String> = items.collect();
    if items.is_empty() {
        let _ = writeln!(text, "{heading}: none");
        return;
    }
    let _ = writeln!(text, "{heading}:");
    for item in items.iter().take(MAX_ITEMS) {
        let _ = writeln!(text, "- {item}");
    }
    if items.len() > MAX_ITEMS {
        let _ = writeln!(text, "- and {} more", items.len() - MAX_ITEMS);
    }
}

/// One line, cut to [`MAX_TITLE_CHARS`].
fn title(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MAX_TITLE_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use jiff::tz::{Offset, TimeZone};

    use super::*;

    fn todo(id: u64, title: &str, done: bool) -> TodoItem {
        TodoItem {
            id,
            title: title.into(),
            done,
            done_at_ms: None,
        }
    }

    fn event(id: u64, date: &str, start: Option<&str>, end: Option<&str>, title: &str) -> Event {
        Event {
            id,
            title: title.into(),
            date: date.into(),
            start: start.map(Into::into),
            end: end.map(Into::into),
            send: None,
        }
    }

    /// Wednesday 2026-10-21 10:00 in UTC+7.
    fn now() -> ZonedDateTime {
        let zone = TimeZone::fixed(Offset::constant(7));
        jiff::civil::date(2026, 10, 21)
            .at(10, 0, 0, 0)
            .to_zoned_datetime(zone)
            .unwrap()
    }

    #[test]
    fn says_none_for_empty_lists() {
        assert_eq!(
            summary(&[], &[], &[], &now()),
            "Open to-dos: none\nCalendar, 2026-10-21 to 2026-10-27: none\nReminders: none"
        );
    }

    #[test]
    fn lists_open_todos_the_coming_week_and_reminders_in_local_time() {
        let todos = [todo(1, "Buy milk", false), todo(2, "Done already", true)];
        let events = [
            event(1, "2026-10-20", None, None, "Yesterday"),
            event(2, "2026-10-21", Some("09:00"), Some("09:15"), "Standup"),
            event(3, "2026-10-21", None, None, "Holiday"),
            event(4, "2026-10-27", Some("20:00"), None, "Dinner"),
            event(5, "2026-10-28", None, None, "Too far"),
        ];
        // 2026-10-21 07:30 UTC is 14:30 in UTC+7.
        let due = now().timestamp().as_millisecond() + 4 * 3600 * 1000 + 30 * 60 * 1000;
        let reminders = [Reminder {
            id: 1,
            text: "Tea\nnow".into(),
            due_ms: due,
        }];
        assert_eq!(
            summary(&todos, &events, &reminders, &now()),
            "Open to-dos:\n\
             - [#1] Buy milk\n\
             Calendar, 2026-10-21 to 2026-10-27:\n\
             - [#3] Wed 2026-10-21, all day: Holiday\n\
             - [#2] Wed 2026-10-21, 09:00-09:15: Standup\n\
             - [#4] Tue 2026-10-27, 20:00: Dinner\n\
             Reminders:\n\
             - [#1] Wed 2026-10-21 14:30: Tea now"
        );
    }

    #[test]
    fn caps_long_lists_and_titles() {
        let todos: Vec<TodoItem> = (0..20).map(|id| todo(id, "x", false)).collect();
        let text = summary(&todos, &[], &[], &now());
        assert_eq!(text.matches("] x\n").count(), MAX_ITEMS);
        assert!(text.contains("- and 5 more\n"));
        assert_eq!(title(&"a".repeat(150)), format!("{}…", "a".repeat(100)));
    }

    fn calendar(account: &str, id: &str, selected: bool) -> isle_core::google::GoogleCalendar {
        isle_core::google::GoogleCalendar {
            account_id: account.into(),
            id: id.into(),
            summary: id.into(),
            selected,
            ..Default::default()
        }
    }

    fn task_list(account: &str, id: &str, selected: bool) -> isle_core::google::GoogleTaskList {
        isle_core::google::GoogleTaskList {
            account_id: account.into(),
            id: id.into(),
            title: id.into(),
            selected,
            etag: None,
            updated: None,
        }
    }

    fn google_task(
        account: &str,
        list: &str,
        text: &str,
        due: Option<&str>,
        completed: bool,
        hidden: bool,
    ) -> GoogleTask {
        GoogleTask {
            account_id: account.into(),
            task_list_id: list.into(),
            id: text.into(),
            title: text.into(),
            notes: None,
            due_date: due.map(Into::into),
            completed,
            hidden,
            completed_at: None,
            etag: None,
            updated: None,
            parent_id: None,
            position: None,
        }
    }

    fn google_event(
        account: &str,
        calendar: &str,
        text: &str,
        start: &str,
        end: &str,
        all_day: bool,
        status: &str,
    ) -> GoogleEvent {
        GoogleEvent {
            account_id: account.into(),
            calendar_id: calendar.into(),
            id: text.into(),
            ical_uid: None,
            title: text.into(),
            description: None,
            location: None,
            start: start.into(),
            end: end.into(),
            all_day,
            status: status.into(),
            etag: None,
            updated: None,
            recurring_event_id: None,
            original_start: None,
        }
    }

    #[test]
    fn reads_google_tasks_and_events_for_the_active_account() {
        let account = isle_core::google::GoogleAccount {
            id: "a".into(),
            connected: true,
            ..Default::default()
        };
        let other = isle_core::google::GoogleAccount {
            id: "b".into(),
            connected: true,
            ..Default::default()
        };
        let data = GoogleData {
            accounts: vec![account, other],
            active_account_id: Some("a".into()),
            calendars: vec![
                calendar("a", "primary", true),
                calendar("a", "hidden", false),
                calendar("b", "other", true),
            ],
            events: vec![
                google_event("a", "primary", "Standup", "2026-10-21T02:00:00Z", "2026-10-21T02:30:00Z", false, "confirmed"),
                google_event("a", "primary", "Holiday", "2026-10-22", "2026-10-23", true, "confirmed"),
                google_event("a", "primary", "Dinner", "2026-10-27T20:00:00+07:00", "2026-10-27T21:00:00+07:00", false, "confirmed"),
                google_event("a", "primary", "Yesterday", "2026-10-20T02:00:00Z", "2026-10-20T02:30:00Z", false, "confirmed"),
                google_event("a", "primary", "Ended holiday", "2026-10-20", "2026-10-21", true, "confirmed"),
                google_event("a", "primary", "Cancelled", "2026-10-21T03:00:00Z", "2026-10-21T04:00:00Z", false, "cancelled"),
                google_event("a", "hidden", "Hidden calendar", "2026-10-21T03:00:00Z", "2026-10-21T04:00:00Z", false, "confirmed"),
                google_event("b", "other", "Other account", "2026-10-21T03:00:00Z", "2026-10-21T04:00:00Z", false, "confirmed"),
                google_event("a", "primary", "Too far", "2026-10-28", "2026-10-29", true, "confirmed"),
            ],
            task_lists: vec![
                task_list("a", "selected", true),
                task_list("a", "unselected", false),
                task_list("b", "other-list", true),
            ],
            tasks: vec![
                google_task("a", "selected", "No due", None, false, false),
                google_task("a", "selected", "Buy milk", Some("2026-10-21"), false, false),
                google_task("a", "selected", "Done", None, true, false),
                google_task("a", "selected", "Hidden", None, false, true),
                google_task("a", "unselected", "Unselected list", None, false, false),
                google_task("b", "other-list", "Other account task", None, false, false),
            ],
        };
        assert_eq!(
            google_summary(&data, &now()),
            "Google Tasks:\n\
             - due 2026-10-21: Buy milk\n\
             - no due date: No due\n\
             Google Calendar, 2026-10-21 to 2026-10-27:\n\
             - Wed 2026-10-21, 09:00-09:30: Standup\n\
             - Thu 2026-10-22, all day: Holiday\n\
             - Tue 2026-10-27, 20:00-21:00: Dinner"
        );
    }

    #[test]
    fn google_summary_is_empty_without_an_active_account_and_says_none_when_empty() {
        assert_eq!(google_summary(&GoogleData::default(), &now()), "");
        let data = GoogleData {
            accounts: vec![isle_core::google::GoogleAccount {
                id: "a".into(),
                connected: true,
                ..Default::default()
            }],
            active_account_id: Some("a".into()),
            ..Default::default()
        };
        assert_eq!(
            google_summary(&data, &now()),
            "Google Tasks: none\nGoogle Calendar, 2026-10-21 to 2026-10-27: none"
        );
    }
}
