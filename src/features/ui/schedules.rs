//! Schedules: the list with pause, resume and delete.

use std::sync::Arc;

use askama::Template;
use askama_web::WebTemplate;
use axum::{
    extract::{Path, RawQuery, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
};
use chrono::{DateTime, Utc};
use url::form_urlencoded;

use super::{
    Live, Nav, current_query, is_htmx, server_error,
    views::{filters, relative, utc},
};
use crate::{
    db::jobview::JobStatus,
    features::schedules::{self, JobSchedule, ScheduleRule, ScheduleView},
    models::{AppState, Error, JobSink},
};

pub struct ScheduleRowView {
    pub id: String,
    pub method: String,
    pub url: String,
    pub rule: String,
    pub rule_hint: String,
    pub next: String,
    pub next_title: String,
    /// The status class and the label of the last processed run.
    pub run_status: &'static str,
    pub run_label: &'static str,
    pub run_at: String,
    pub run_id: Option<i64>,
    pub state: ScheduleState,
}

/// What a schedule does now, from the row alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScheduleState {
    Paused,
    /// No time left (`next_at` is `NULL`); a resume does nothing.
    Finished,
    Active,
    /// Time left but no run pending or running (it was cancelled or deleted, or the rule does not
    /// parse); a resume goes on.
    Stopped,
}

impl ScheduleState {
    fn of(view: &ScheduleView) -> Self {
        if view.paused {
            Self::Paused
        } else if view.next_at.is_none() {
            Self::Finished
        } else if view.pending {
            Self::Active
        } else {
            Self::Stopped
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Paused => "Paused",
            Self::Finished => "Finished",
            Self::Active => "Active",
            Self::Stopped => "Stopped",
        }
    }

    /// The class of the label: green when active.
    pub fn class(self) -> &'static str {
        match self {
            Self::Active => "state-active",
            Self::Paused | Self::Finished | Self::Stopped => "muted",
        }
    }

    pub fn can_pause(self) -> bool {
        self == Self::Active
    }

    pub fn can_resume(self) -> bool {
        matches!(self, Self::Paused | Self::Stopped)
    }
}

fn rule_hint(rule: &str, tz: &str, until: Option<DateTime<Utc>>) -> String {
    let base = match JobSchedule::from_row(rule, tz, until) {
        Ok(JobSchedule {
            rule: ScheduleRule::Interval(interval),
            ..
        }) => match interval {
            i if i % 86_400 == 0 => format!("every {} d", i / 86_400),
            i if i % 3600 == 0 => format!("every {} h", i / 3600),
            i if i % 60 == 0 => format!("every {} min", i / 60),
            i => format!("every {i} s"),
        },
        Ok(JobSchedule { tz, .. }) => format!("cron, {}", JobSchedule::zone_name(&tz)),
        Err(_) => "invalid".into(),
    };
    match until {
        Some(until) => format!("{base}, until {}", until.format("%Y-%m-%d %H:%M")),
        None => base,
    }
}

impl ScheduleRowView {
    fn new(view: &ScheduleView, now: DateTime<Utc>) -> Self {
        let (method, url) = match &view.meta.sink {
            JobSink::Http(http) => (http.method.to_string(), http.url.to_string()),
            JobSink::Noop => ("-".into(), "noop".into()),
        };
        let state = ScheduleState::of(view);
        let (next, next_title) = match (view.pending, view.next_at) {
            // overdue: how long ago it was due, until the scheduler picks it up
            (true, Some(at)) => (relative((at - now).num_seconds()), utc(at)),
            (true, None) => ("pending".into(), String::new()),
            (false, _) => {
                let title = match state {
                    ScheduleState::Paused => "paused",
                    ScheduleState::Stopped => "stopped: resume to run",
                    ScheduleState::Finished | ScheduleState::Active => "no next run",
                };
                ("-".into(), title.into())
            }
        };
        let (run_status, run_label) = match view.run_status.clone().map(JobStatus::from) {
            Some(status) => (status.as_str(), status.label()),
            None => (JobStatus::Cancelled.as_str(), "Not yet"),
        };
        ScheduleRowView {
            id: view.schedule_id.clone(),
            method,
            url,
            rule: view.rule.clone(),
            rule_hint: rule_hint(&view.rule, &view.tz, view.until),
            next,
            next_title,
            run_status,
            run_label,
            run_at: view
                .run_at
                .map(|at| relative((at - now).num_seconds()))
                .unwrap_or_default(),
            run_id: view.run_id,
            state,
        }
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/schedules.html")]
pub struct SchedulesPage {
    nav: Nav,
    rows: Vec<ScheduleRowView>,
    /// Refreshed every 2 s unless the updates are paused (`?live=0`).
    live: bool,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/partials/schedules_table.html")]
pub struct SchedulesPartial {
    rows: Vec<ScheduleRowView>,
    /// Refreshes itself every 2 s unless the updates are paused (`?live=0`).
    live: bool,
}

async fn load(state: &AppState) -> Result<Vec<ScheduleRowView>, Error> {
    let now = Utc::now();
    let rows = schedules::list_view(&state.pool, 200).await?;
    Ok(rows
        .iter()
        .map(|row| ScheduleRowView::new(row, now))
        .collect())
}

/// `?live=0` pauses the updates of the page.
fn live_param(query: Option<&str>) -> bool {
    !form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .any(|(key, value)| key == "live" && value == "0")
}

pub async fn schedules_page(
    State(state): State<Arc<AppState>>,
    RawQuery(query): RawQuery,
) -> Response {
    let live = live_param(query.as_deref());
    match load(&state).await {
        Ok(rows) => SchedulesPage {
            nav: Nav::new(&state, "schedules").with_live(Live::new(
                live,
                2,
                "/ui/schedules?live=0",
                "/ui/schedules",
            )),
            rows,
            live,
        }
        .into_response(),
        Err(err) => server_error(&err),
    }
}

/// The table alone, polled by the page (morphed in place).
pub async fn schedules_table(State(state): State<Arc<AppState>>) -> Response {
    match load(&state).await {
        Ok(rows) => SchedulesPartial { rows, live: true }.into_response(),
        Err(err) => server_error(&err),
    }
}

#[derive(Clone, Copy)]
enum Action {
    Pause,
    Resume,
    Delete,
}

async fn act(state: &AppState, id: &str, headers: &HeaderMap, action: Action) -> Response {
    let done = match action {
        Action::Pause => schedules::pause(&state.pool, id, &state.instance_id)
            .await
            .map(drop),
        Action::Resume => schedules::resume(&state.pool, id, Utc::now(), &state.instance_id)
            .await
            .map(drop),
        Action::Delete => schedules::db::delete(&state.pool, id).await.map(drop),
    };
    if let Err(err) = done {
        return server_error(&err);
    }
    if !is_htmx(headers) {
        return Redirect::to("/ui/schedules").into_response();
    }
    let live = live_param(current_query(headers).as_deref());
    match load(state).await {
        Ok(rows) => SchedulesPartial { rows, live }.into_response(),
        Err(err) => server_error(&err),
    }
}

pub async fn schedule_pause(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    act(&state, &id, &headers, Action::Pause).await
}

pub async fn schedule_resume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    act(&state, &id, &headers, Action::Resume).await
}

pub async fn schedule_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    act(&state, &id, &headers, Action::Delete).await
}
