//! Schedules: the list, the page of a schedule with its runs, and their actions.

use std::sync::Arc;

use askama::Template;
use askama_web::WebTemplate;
use axum::{
    extract::{Path, RawQuery, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use url::form_urlencoded;

use super::{
    Live, Nav, back, is_htmx, not_found, redirect, server_error,
    views::{BODY_MAX, JobRowView, RequestView, filters, method_url, relative, schedule_path, utc},
};
use crate::{
    db::{self, jobview::JobStatus},
    features::schedules::{self, JobSchedule, ScheduleRule, ScheduleView, db::ScheduleDetail},
    models::{AppState, Error},
};

pub struct ScheduleRowView {
    pub id: String,
    /// The page of the schedule; its actions are below it.
    pub href: String,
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
        let (method, url) = method_url(&view.meta.sink);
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
            href: schedule_path(&view.schedule_id),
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

async fn load(state: &AppState) -> Result<Vec<ScheduleRowView>, Error> {
    let now = Utc::now();
    let rows = schedules::list_view(&state.pool, 200).await?;
    Ok(rows
        .iter()
        .map(|row| ScheduleRowView::new(row, now))
        .collect())
}

pub async fn schedules_page(
    State(state): State<Arc<AppState>>,
    RawQuery(query): RawQuery,
) -> Response {
    let live = PageParams::parse(query.as_deref()).live;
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

#[derive(Clone, Copy)]
enum Action {
    Pause,
    Resume,
    Delete,
}

/// Runs per page.
const RUNS_PAGE: u8 = 50;

/// A run in the list of its schedule.
pub struct RunView {
    pub row: JobRowView,
    /// The time of the rule it runs for, or "run now".
    pub rule_at: String,
    pub rule_title: String,
}

/// The page of a schedule: its state, its declaration and its runs.
pub struct ScheduleDetailView {
    pub row: ScheduleRowView,
    pub request: RequestView,
    pub priority: i32,
    pub runs: Vec<RunView>,
    /// The first page refreshes itself, unless paused.
    pub live: bool,
    pub older_href: Option<String>,
    pub newest_href: Option<String>,
}

/// `?before=<job id>` pages the runs, `?live=0` pauses the updates.
#[derive(Clone, Copy)]
struct PageParams {
    before: Option<i64>,
    live: bool,
}

impl PageParams {
    fn parse(query: Option<&str>) -> Self {
        let mut params = PageParams {
            before: None,
            live: true,
        };
        for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match &*key {
                "before" => params.before = value.parse().ok(),
                "live" => params.live = value != "0",
                _ => {}
            }
        }
        params
    }

    /// The switch of the header: only the first page refreshes itself.
    fn live_switch(&self, id: &str) -> Option<Live> {
        let paused = PageParams {
            before: None,
            live: false,
        }
        .href(id);
        let live = PageParams {
            before: None,
            live: true,
        }
        .href(id);
        self.before
            .is_none()
            .then(|| Live::new(self.live, 2, &paused, &live))
    }

    /// The page of the schedule `id` with these parameters.
    fn href(&self, id: &str) -> String {
        let Self { before, live } = self;
        let mut query = form_urlencoded::Serializer::new(String::new());
        if let Some(before) = before {
            query.append_pair("before", &before.to_string());
        }
        if !live {
            query.append_pair("live", "0");
        }
        let path = schedule_path(id);
        match query.finish() {
            q if q.is_empty() => path,
            q => format!("{path}?{q}"),
        }
    }
}

impl ScheduleDetailView {
    fn new(
        detail: &ScheduleDetail,
        runs: &[db::jobview::JobView],
        params: &PageParams,
        now: DateTime<Utc>,
    ) -> Self {
        let view = &detail.view;
        let id = view.schedule_id.as_str();
        let page = usize::from(RUNS_PAGE);
        let more = runs.len() > page;
        let runs: Vec<RunView> = runs
            .iter()
            .take(page)
            .map(|job| {
                let (rule_at, rule_title) = match job.rule_at {
                    Some(at) => (relative((at - now).num_seconds()), utc(at)),
                    None => ("run now".into(), "started by hand, not by the rule".into()),
                };
                RunView {
                    row: JobRowView::new(job, now),
                    rule_at,
                    rule_title,
                }
            })
            .collect();
        let older_href = runs.last().filter(|_| more).map(|last| {
            let before = Some(last.row.id);
            PageParams { before, ..*params }.href(id)
        });
        let newest_href = params.before.is_some().then(|| {
            PageParams {
                before: None,
                ..*params
            }
            .href(id)
        });
        ScheduleDetailView {
            row: ScheduleRowView::new(view, now),
            request: RequestView::new(
                &view.meta,
                detail.headers.as_deref(),
                &detail.body,
                detail.body_size,
            ),
            priority: view.meta.priority.unwrap_or(0),
            runs,
            // live updates only on the first page
            live: params.live && params.before.is_none(),
            older_href,
            newest_href,
        }
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/schedule.html")]
pub struct SchedulePage {
    nav: Nav,
    s: ScheduleDetailView,
}

async fn load_detail(
    state: &AppState,
    id: &str,
    params: &PageParams,
) -> Result<Option<ScheduleDetailView>, Error> {
    let (detail, runs) = tokio::try_join!(
        // one byte more than shown: it tells that the body goes on
        schedules::db::get_detail(&state.pool, id, i32::from(BODY_MAX) + 1),
        // one more run than shown: it tells that an older page exists
        db::jobview::schedule_runs(&state.pool, id, params.before, i32::from(RUNS_PAGE) + 1),
    )?;
    Ok(detail.map(|detail| ScheduleDetailView::new(&detail, &runs, params, Utc::now())))
}

pub async fn schedule_page(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let params = PageParams::parse(query.as_deref());
    match load_detail(&state, &id, &params).await {
        Ok(Some(s)) => {
            let mut nav = Nav::new(&state, "schedules");
            nav.live = params.live_switch(&id);
            SchedulePage { nav, s }.into_response()
        }
        // deleted, from this page too: htmx goes to the list
        Ok(None) if is_htmx(&headers) => redirect(&headers, "/ui/schedules"),
        Ok(None) => not_found(&state, format!("Schedule {id}")),
        Err(err) => server_error(&err),
    }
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
    back(headers, "/ui/schedules")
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

/// Runs the schedule now and opens the new job; the list if the schedule is gone.
pub async fn schedule_run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let location = match schedules::http::run_now(&state, &id).await {
        Ok(Some(run)) => format!("/ui/jobs/{}", run.id),
        Ok(None) => "/ui/schedules".into(),
        Err(err) => return server_error(&err),
    };
    redirect(&headers, &location)
}

pub async fn schedule_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    act(&state, &id, &headers, Action::Delete).await
}
