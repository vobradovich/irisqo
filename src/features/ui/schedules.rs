//! Schedules: the list, the page of a schedule with its runs, and their actions.

use std::sync::Arc;

use askama::Template;
use askama_web::WebTemplate;
use axum::{
    extract::{Path, RawQuery, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, Utc};
use url::form_urlencoded;

use super::{
    FilterLink, Live, Nav, PAGE_SIZE, back, is_htmx, not_found, query_pairs, redirect,
    server_error,
    stats::{Chart, ChartOf, Step, steps, when},
    views::{
        BODY_MAX, JobRowView, RequestView, filters, method_url, relative, rule_time, schedule_path,
        utc,
    },
};
use crate::models::cut_page;
use crate::{
    db::{
        self,
        jobview::{JobStatus, RunsIn},
    },
    features::schedules::{
        self, JobSchedule, ScheduleQuery, ScheduleRule, ScheduleView, db::ScheduleDetail,
    },
    features::stats::{Period, Slots, Totals},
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
        }) => match interval.get() {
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

/// The clock of a schedule's runs: its zone and the day of `now` there.
struct RunClock<'a> {
    tz: &'a jiff::tz::TimeZone,
    zone: &'a str,
    today: Option<jiff::civil::Date>,
    now: DateTime<Utc>,
}

impl<'a> RunClock<'a> {
    fn new(tz: &'a jiff::tz::TimeZone, now: DateTime<Utc>) -> Self {
        RunClock {
            tz,
            zone: JobSchedule::zone_name(tz),
            today: on_clock(now, tz).map(|now| now.date()),
            now,
        }
    }

    /// The time of the rule of a run on this clock: `17:45:00` today, `Dec 15 17:45` on another
    /// day; the full time and how far it is in the title.
    fn rule_at(&self, at: Option<DateTime<Utc>>) -> (String, String) {
        let Some((at, ts)) =
            at.and_then(|at| Some((at, jiff::Timestamp::from_second(at.timestamp()).ok()?)))
        else {
            return rule_time(at, self.now);
        };
        let local = self.tz.to_datetime(ts);
        let text = if Some(local.date()) == self.today {
            local.strftime("%H:%M:%S").to_string()
        } else {
            local.strftime("%b %-d %H:%M").to_string()
        };
        // the offset tells apart the hour a clock turned back shows twice
        let title = format!(
            "{} {} ({}) · {}",
            local.strftime("%Y-%m-%d %H:%M:%S"),
            self.zone,
            utc_offset(self.tz.to_offset(ts).seconds()),
            relative((at - self.now).num_seconds())
        );
        (text, title)
    }
}

/// `+02:00`, `-03:30`: an offset from UTC as ISO 8601 writes it.
fn utc_offset(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.unsigned_abs() / 60;
    format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

fn on_clock(at: DateTime<Utc>, tz: &jiff::tz::TimeZone) -> Option<jiff::civil::DateTime> {
    jiff::Timestamp::from_second(at.timestamp())
        .ok()
        .map(|ts| tz.to_datetime(ts))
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

/// `?q=` searches the id and the URL, `?cursor=<schedule id>` pages the list, `?live=0` pauses
/// the updates.
#[derive(Debug, Clone)]
struct ListParams {
    q: String,
    after: Option<String>,
    live: bool,
}

impl ListParams {
    fn parse(query: Option<&str>) -> Self {
        let mut params = ListParams {
            q: String::new(),
            after: None,
            live: true,
        };
        for (key, value) in query_pairs(query) {
            match &*key {
                "q" => params.q = value.trim().to_owned(),
                "cursor" if !value.is_empty() => params.after = Some(value),
                "live" => params.live = value != "0",
                _ => {}
            }
        }
        params
    }

    fn href(&self) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        if !self.q.is_empty() {
            query.append_pair("q", &self.q);
        }
        if let Some(after) = &self.after {
            query.append_pair("cursor", after);
        }
        if !self.live {
            query.append_pair("live", "0");
        }
        match query.finish() {
            q if q.is_empty() => "/ui/schedules".to_owned(),
            q => format!("/ui/schedules?{q}"),
        }
    }

    /// The page of this search that starts after the schedule `after`.
    fn page(&self, after: Option<String>) -> String {
        ListParams {
            after,
            ..self.clone()
        }
        .href()
    }

    /// The switch of the header: this page with the updates on or off.
    fn live_switch(&self) -> Live {
        let paused = ListParams {
            live: false,
            ..self.clone()
        };
        let live = ListParams {
            live: true,
            ..self.clone()
        };
        Live::new(self.live, 2, &paused.href(), &live.href())
    }
}

/// The list as the request asks for it, and the links to change it.
pub struct SchedulesList {
    pub q: String,
    /// Refreshed every 2 s unless the updates are paused: a page starts after an id, so a new
    /// schedule does not move it.
    pub live: bool,
    /// This page: what it refreshes from.
    pub page_href: String,
    pub first_href: Option<String>,
    pub next_href: Option<String>,
    pub rows: Vec<ScheduleRowView>,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/schedules.html")]
pub struct SchedulesPage {
    nav: Nav,
    list: SchedulesList,
}

async fn load(state: &AppState, params: &ListParams) -> Result<SchedulesList, Error> {
    let now = Utc::now();
    let query = ScheduleQuery {
        search: &params.q,
        after: params.after.as_deref(),
        limit: i32::from(PAGE_SIZE) + 1,
    };
    let mut schedules = schedules::list_view(&state.pool, query).await?;
    let more = cut_page(&mut schedules, PAGE_SIZE.into());
    let rows: Vec<_> = schedules
        .iter()
        .map(|row| ScheduleRowView::new(row, now))
        .collect();
    Ok(SchedulesList {
        q: params.q.clone(),
        live: params.live,
        page_href: params.href(),
        first_href: params.after.is_some().then(|| params.page(None)),
        next_href: rows
            .last()
            .filter(|_| more)
            .map(|last| params.page(Some(last.id.clone()))),
        rows,
    })
}

pub async fn schedules_page(
    State(state): State<Arc<AppState>>,
    RawQuery(query): RawQuery,
) -> Response {
    let params = ListParams::parse(query.as_deref());
    match load(&state, &params).await {
        Ok(list) => SchedulesPage {
            nav: Nav::new(&state, "schedules").with_live(params.live_switch()),
            list,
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
    pub history: HistoryView,
    pub runs: Vec<RunView>,
    /// The zone the rule times of the runs are in: the schedule's.
    pub zone: String,
    /// The first page of the latest period refreshes itself, unless paused.
    pub live: bool,
    /// This page, with its period: what it refreshes from.
    pub page_href: String,
    pub older_href: Option<String>,
    pub newest_href: Option<String>,
}

/// `?period=&at=` the range of the history and of the runs, `?cursor=<job id>` pages the
/// runs, `?live=0` pauses the updates.
#[derive(Clone, Copy)]
struct PageParams {
    period: Period,
    at: Option<DateTime<Utc>>,
    before: Option<i64>,
    live: bool,
}

impl PageParams {
    fn parse(query: Option<&str>) -> Self {
        let (period, at) = Period::parse(query, &Period::SCHEDULE);
        let mut params = PageParams {
            period,
            at,
            before: None,
            live: true,
        };
        for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match &*key {
                "cursor" => params.before = value.parse().ok(),
                "live" => params.live = value != "0",
                _ => {}
            }
        }
        params
    }

    /// The latest period, first page: the one that refreshes itself.
    const fn is_latest(&self) -> bool {
        self.at.is_none() && self.before.is_none()
    }

    /// The switch of the header: only the latest period refreshes itself.
    fn live_switch(&self, id: &str) -> Option<Live> {
        let paused = PageParams {
            live: false,
            ..*self
        }
        .href(id);
        let live = PageParams {
            live: true,
            ..*self
        }
        .href(id);
        self.is_latest()
            .then(|| Live::new(self.live, 2, &paused, &live))
    }

    /// The first page of runs of `period` from `at` (the latest without it).
    fn range(&self, id: &str, period: Period, at: Option<DateTime<Utc>>) -> String {
        PageParams {
            period,
            at,
            before: None,
            ..*self
        }
        .href(id)
    }

    /// The page of the schedule `id` with these parameters.
    fn href(&self, id: &str) -> String {
        let Self {
            period,
            at,
            before,
            live,
        } = self;
        // every value is of safe characters: a time reads as in Stats, not as `%3A`
        let mut query = Vec::new();
        if *period != Period::default() {
            query.push(format!("period={}", period.as_str()));
        }
        if let Some(at) = at {
            query.push(format!("at={}", at.format("%Y-%m-%dT%H:%M:%SZ")));
        }
        if let Some(before) = before {
            query.push(format!("cursor={before}"));
        }
        if !live {
            query.push("live=0".to_owned());
        }
        let path = schedule_path(id);
        match query.join("&") {
            q if q.is_empty() => path,
            q => format!("{path}?{q}"),
        }
    }
}

/// How far back the history goes: failed runs are kept 30 days, completed 7.
const HISTORY_KEPT: Duration = Duration::days(30);

/// The runs of a period: the tiles, the bars and the links to the periods around it.
pub struct HistoryView {
    pub periods: Vec<FilterLink>,
    /// `last 24 hours`, or the time of a past period: `Dec 14 10:00 – 11:00 UTC`.
    pub range: String,
    pub totals: Totals,
    pub chart: Chart,
    /// Earlier (none past what is kept), later and the latest beside the periods.
    pub steps: [Step; 3],
}

impl HistoryView {
    fn new(
        id: &str,
        Slots { slots, totals }: &Slots,
        params: &PageParams,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Self {
        let period = params.period;
        let (step, n) = period.slots();
        let span = step * n;
        let past = since < period.latest(now);
        let range = if past {
            when(since, span)
        } else {
            format!("last {}", period.label())
        };
        HistoryView {
            periods: Period::SCHEDULE
                .into_iter()
                .map(|p| FilterLink {
                    label: p.label(),
                    href: params.range(id, p, None),
                    current: p == period && !past,
                })
                .collect(),
            totals: totals.clone(),
            // the latest period is counted live: its current bar may still grow
            chart: Chart::new(
                ChartOf::Runs,
                &range,
                slots,
                period,
                (!past).then_some(now),
                |p, at| params.range(id, p, Some(at)),
            ),
            range,
            steps: steps(period, since, now, HISTORY_KEPT, |at| {
                params.range(id, period, at)
            }),
        }
    }
}

impl ScheduleDetailView {
    fn new(
        detail: &ScheduleDetail,
        mut runs: Vec<db::jobview::JobView>,
        history: HistoryView,
        params: &PageParams,
        now: DateTime<Utc>,
    ) -> Self {
        let view = &detail.view;
        let id = view.schedule_id.as_str();
        let more = cut_page(&mut runs, PAGE_SIZE.into());
        let tz = JobSchedule::from_row(&view.rule, &view.tz, view.until)
            .map_or(jiff::tz::TimeZone::UTC, |schedule| schedule.tz);
        let clock = RunClock::new(&tz, now);
        let runs: Vec<RunView> = runs
            .iter()
            .map(|job| {
                let (rule_at, rule_title) = clock.rule_at(job.rule_at);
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
            zone: clock.zone.to_owned(),
            row: ScheduleRowView::new(view, now),
            request: RequestView::new(
                &view.meta,
                detail.headers.as_deref(),
                &detail.body,
                detail.body_size,
            ),
            priority: view.meta.priority.unwrap_or(0),
            history,
            runs,
            live: params.live && params.is_latest(),
            page_href: params.href(id),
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
    let now = Utc::now();
    let since = params.period.since(now, params.at);
    // the latest period has no end: its pending run is listed too
    let runs_in = RunsIn {
        since,
        until: (since < params.period.latest(now)).then(|| params.period.until(since)),
    };
    let (detail, runs, slots) = tokio::try_join!(
        // one byte more than shown: it tells that the body goes on
        schedules::db::get_detail(&state.pool, id, i32::from(BODY_MAX) + 1),
        // one more run than shown: it tells that an older page exists
        db::jobview::schedule_runs(
            &state.pool,
            id,
            params.before,
            runs_in,
            i32::from(PAGE_SIZE) + 1
        ),
        state.stats.schedule(&state.pool, id, params.period, since),
    )?;
    Ok(detail.map(|detail| {
        // none yet: they may be read just before the schedule was created
        let none = Slots::fill(params.period, since, []);
        let slots = (*slots).as_ref().unwrap_or(&none);
        let history = HistoryView::new(id, slots, params, since, now);
        ScheduleDetailView::new(&detail, runs, history, params, now)
    }))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().expect("time")
    }

    #[test]
    fn a_run_reads_its_rule_time_on_the_clock_of_its_schedule() {
        let now = at("2026-12-16T13:11:00Z");
        let berlin = jiff::tz::TimeZone::get("Europe/Berlin").expect("zone");
        let clock = RunClock::new(&berlin, now);
        let (text, title) = clock.rule_at(Some(at("2026-12-16T13:00:00Z")));
        assert_eq!(text, "14:00:00");
        assert_eq!(
            title,
            "2026-12-16 14:00:00 Europe/Berlin (+01:00) · 11 min ago"
        );
        // midnight in Berlin is the day after, though UTC is still on the 16th
        let (text, _) = clock.rule_at(Some(at("2026-12-16T23:30:00Z")));
        assert_eq!(text, "Dec 17 00:30");
        assert_eq!(clock.rule_at(None).0, "run now");
        // the night the clock turns back, 02:30 comes twice: the offset tells which
        let (first, second) = (
            clock.rule_at(Some(at("2026-10-25T00:30:00Z"))).1,
            clock.rule_at(Some(at("2026-10-25T01:30:00Z"))).1,
        );
        assert!(
            first.starts_with("2026-10-25 02:30:00 Europe/Berlin (+02:00)"),
            "{first}"
        );
        assert!(
            second.starts_with("2026-10-25 02:30:00 Europe/Berlin (+01:00)"),
            "{second}"
        );
    }

    #[test]
    fn history_steps_through_periods_back_to_what_is_kept() {
        let now = at("2026-12-16T13:11:00Z");
        let latest = PageParams::parse(None);
        let since = latest.period.since(now, None);
        let h = HistoryView::new(
            "s",
            &Slots::fill(latest.period, since, []),
            &latest,
            since,
            now,
        );
        let hrefs = |h: &HistoryView| h.steps.each_ref().map(|s| s.href.clone());
        let [earlier, later, newest] = hrefs(&h);
        assert_eq!(
            earlier.as_deref(),
            Some("/ui/schedules/s?at=2026-12-14T14:00:00Z")
        );
        assert_eq!((later, newest), (None, None), "the latest has no later");
        assert_eq!(h.range, "last 24 hours");

        let past = PageParams::parse(Some("period=1h&at=2026-12-16T11:00:00Z&cursor=7"));
        let since = past.period.since(now, past.at);
        let h = HistoryView::new("s", &Slots::fill(past.period, since, []), &past, since, now);
        let [_, later, newest] = hrefs(&h);
        assert_eq!(
            later.as_deref(),
            Some("/ui/schedules/s?period=1h&at=2026-12-16T12:00:00Z"),
            "a step drops the page of runs"
        );
        assert_eq!(newest.as_deref(), Some("/ui/schedules/s?period=1h"));
        assert_eq!(h.range, "Dec 16 11:00 – 12:00 UTC");

        let oldest = PageParams::parse(Some("period=24h&at=2026-11-16T14:00:00Z"));
        let since = oldest.period.since(now, oldest.at);
        let h = HistoryView::new(
            "s",
            &Slots::fill(oldest.period, since, []),
            &oldest,
            since,
            now,
        );
        assert_eq!(hrefs(&h)[0], None, "nothing is kept before 30 days");
    }

    #[test]
    fn a_bar_of_the_history_opens_its_hour_of_runs() {
        let now = at("2026-12-16T13:11:00Z");
        let params = PageParams::parse(None);
        let since = params.period.since(now, None);
        let h = HistoryView::new(
            "s",
            &Slots::fill(params.period, since, []),
            &params,
            since,
            now,
        );
        assert_eq!(
            h.chart.bars.first().and_then(|b| b.href.as_deref()),
            Some("/ui/schedules/s?period=1h&at=2026-12-15T14:00:00Z")
        );
        assert!(
            h.chart.bars.last().is_some_and(|b| b.open),
            "the current hour is live"
        );
    }
}
