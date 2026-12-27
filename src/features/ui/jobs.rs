//! Jobs: the live list, a job page and its actions.

use std::{collections::BTreeSet, sync::Arc};

use askama::Template;
use askama_web::WebTemplate;
use axum::{
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use chrono::Utc;
use serde::Serialize;
use url::form_urlencoded;

use super::{
    FilterLink, Live, Nav, PAGE_SIZE, is_htmx, not_found, query_pairs, redirect, refused,
    server_error,
    views::{JobDetailView, JobRowView, filters, relative},
};
use crate::models::cut_page;
use crate::{
    db::{
        self,
        jobqueue::{ActionOutcome, Seen},
        jobview::{JobList, JobQuery, JobRows, JobStatus, SourceFilter, StatusFilter, is_number},
    },
    features::{history, results, stats::QueueNow},
    models::{AppState, Error},
};

/// Seconds between the refreshes of the list; of a search by URL, which reads its window each time.
const EVERY: u32 = 2;
const EVERY_SEARCH: u32 = 5;
/// The shortest search but a number (an id).
const SEARCH_MIN_CHARS: usize = 3;

pub struct StatCard {
    pub label: &'static str,
    pub value: String,
    pub hint: String,
}

/// What an empty page of the list says.
#[derive(Debug, Clone, Copy)]
pub enum Empty {
    /// No job at all with these filters: it offers to queue one.
    NoJobs,
    /// A search found none, and nothing older is left to search.
    NoMatch,
    /// None past the first page: they were deleted or changed meanwhile, or the search ends here.
    NoOlder,
    /// A search by URL found none in its window, from this id on.
    NoMatchFrom(i64),
    PastDeadline,
}

impl Empty {
    pub fn text(self) -> String {
        match self {
            Empty::NoJobs => "No jobs here.".to_owned(),
            Empty::NoMatch => "No match.".to_owned(),
            Empty::NoOlder => "No older jobs.".to_owned(),
            Empty::NoMatchFrom(from) => format!("No match among the jobs from #{from} on."),
            Empty::PastDeadline => {
                "The list took too long: narrow it by the status, the source or a search."
                    .to_owned()
            }
        }
    }

    /// An empty list without a search offers to queue a job.
    pub const fn queues(self) -> bool {
        match self {
            Empty::NoJobs => true,
            Empty::NoMatch | Empty::NoOlder | Empty::NoMatchFrom(_) | Empty::PastDeadline => false,
        }
    }
}

impl JobsList {
    /// An action offered here applies to the job: it has a live checkbox.
    pub fn selectable(&self, job: &JobRowView) -> bool {
        self.actions.iter().any(|action| action.takes(job.status))
    }

    /// The `hx-sync` of what opens another list: it drops the refresh in flight, but waits for an
    /// action on the selected jobs, which would stop midway with nobody told.
    pub const fn sync(&self) -> &'static str {
        if self.select { "queue last" } else { "replace" }
    }
}

/// The list as the request asks for it, and the links to change it.
pub struct JobsList {
    pub status: &'static str,
    pub source: SourceFilter,
    pub q: String,
    pub live: bool,
    /// The updates are paused by the user, not by a page past the first or by Select.
    pub paused: bool,
    /// Select: the jobs have checkboxes, the list stands still.
    pub select: bool,
    /// Into Select or out of it; none where no action applies.
    pub select_href: Option<String>,
    /// What Select offers for the status of the list.
    pub actions: Vec<BulkAction>,
    /// An action on the jobs of every page is offered (`bulk.js`): not when this page has them all.
    pub on_all: bool,
    /// What it offers.
    pub all_actions: Vec<BulkAction>,
    /// The query of this page, to come back to after an action on the selected jobs.
    pub query: String,
    pub done: Option<BulkDone>,
    pub pause_href: String,
    pub resume_href: String,
    pub newest_href: Option<String>,
    pub older_href: Option<String>,
    /// A search by URL with fewer matches than a page in its window: the next window.
    pub further_href: Option<String>,
    /// Beside that link, when the page shows some: `Searched the jobs from #2512 on.`
    pub searched_note: Option<String>,
    /// What an empty page says.
    pub empty: Empty,
    /// Seconds between the refreshes: longer while a search by URL reads its window each time.
    pub every: u32,
    pub filters: Vec<FilterLink>,
    pub stats: Vec<StatCard>,
    pub rows: Vec<JobRowView>,
    /// Announced to screen readers when it changes (the list itself is not a live region:
    /// its times change every refresh).
    pub summary: String,
}

#[derive(Debug, Clone)]
pub(super) struct ListParams {
    pub(super) status: StatusFilter,
    pub(super) source: SourceFilter,
    pub(super) q: String,
    before: Option<i64>,
    live: bool,
    select: bool,
    /// What an action on the selected jobs did, for one page: no link carries it on.
    done: Option<BulkDone>,
}

impl Default for ListParams {
    fn default() -> Self {
        ListParams {
            status: StatusFilter::default(),
            source: SourceFilter::default(),
            q: String::new(),
            before: None,
            live: true,
            select: false,
            done: None,
        }
    }
}

impl ListParams {
    pub(super) fn parse(query: Option<&str>) -> Self {
        let mut params = ListParams::default();
        let (mut did, mut done, mut skipped) = (None, 0, 0);
        for (key, value) in query_pairs(query) {
            match key.as_ref() {
                "status" => params.status = StatusFilter::parse(&value).unwrap_or_default(),
                "source" => params.source = SourceFilter::parse(&value).unwrap_or_default(),
                "q" => params.q = value.trim().to_owned(),
                "cursor" => params.before = value.parse().ok(),
                "live" => params.live = value != "0",
                "select" => params.select = value == "1",
                "did" => did = BulkAction::parse(&value),
                "done" => done = value.parse().unwrap_or(0),
                "skipped" => skipped = value.parse().unwrap_or(0),
                _ => {}
            }
        }
        params.done = did.map(|action| BulkDone {
            action,
            done,
            skipped,
        });
        params
    }

    /// The search, once it is one: a number (an id) or 3 characters at least. Less matches nearly
    /// every URL: the whole list, while the live search waits for more.
    pub(super) fn search(&self) -> Option<&str> {
        let q = self.q.as_str();
        (is_number(q) || q.chars().count() >= SEARCH_MIN_CHARS).then_some(q)
    }

    /// The search is too short to be one: the list does not apply it.
    pub(super) fn search_ignored(&self) -> bool {
        !self.q.is_empty() && self.search().is_none()
    }

    fn query(&self) -> String {
        let mut out = form_urlencoded::Serializer::new(String::new());
        out.append_pair("status", self.status.as_str());
        if self.source != SourceFilter::Any {
            out.append_pair("source", self.source.as_str());
        }
        if !self.q.is_empty() {
            out.append_pair("q", &self.q);
        }
        if let Some(before) = self.before {
            out.append_pair("cursor", &before.to_string());
        }
        if !self.live {
            out.append_pair("live", "0");
        }
        if self.select {
            out.append_pair("select", "1");
        }
        out.finish()
    }

    fn href(&self) -> String {
        format!("/ui/jobs?{}", self.query())
    }
}

/// An action on the selected jobs of the list. No delete: the retention does it, and a job deleted
/// from an open batch makes the batch fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkAction {
    Run,
    Retry,
    Cancel,
}

impl BulkAction {
    const ALL: [BulkAction; 3] = [BulkAction::Run, BulkAction::Retry, BulkAction::Cancel];
    /// Not the completed ones: one click would send again what was delivered.
    const RETRIED: [JobStatus; 2] = [JobStatus::Failed, JobStatus::Cancelled];

    pub const fn as_str(self) -> &'static str {
        match self {
            BulkAction::Run => "run",
            BulkAction::Retry => "retry",
            BulkAction::Cancel => "cancel",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            BulkAction::Run => "Run now",
            BulkAction::Retry => "Retry",
            BulkAction::Cancel => "Cancel",
        }
    }

    /// What it did: `12 jobs cancelled`.
    pub const fn did(self) -> &'static str {
        match self {
            BulkAction::Run => "queued to run now",
            BulkAction::Retry => "queued again",
            BulkAction::Cancel => "cancelled",
        }
    }

    /// ui.js puts the number of them into "the selected jobs".
    pub const fn question(self) -> &'static str {
        match self {
            BulkAction::Run => {
                "Run the selected jobs now, before their time? Only scheduled and retrying ones are run."
            }
            BulkAction::Retry => {
                "Retry the selected jobs? They run now. Only failed and cancelled ones are retried."
            }
            BulkAction::Cancel => {
                "Cancel the selected jobs? They will not run. Those already running go on. A schedule stops when its current run is cancelled, until you resume it."
            }
        }
    }

    pub(super) fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.as_str() == value)
    }

    fn takes(self, status: JobStatus) -> bool {
        match self {
            BulkAction::Run => status.is_scheduled(),
            BulkAction::Retry => Self::RETRIED.contains(&status),
            BulkAction::Cancel => status.is_pending(),
        }
    }

    /// The actions that some job of the list can take.
    fn offered(filter: StatusFilter) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|action| match filter {
                StatusFilter::All => true,
                StatusFilter::Active => JobStatus::KNOWN
                    .iter()
                    .any(|status| !status.is_processed() && action.takes(*status)),
                StatusFilter::Only(status) => action.takes(status),
            })
            .collect()
    }

    /// The actions offered on all the jobs of a list at once: only where each job of it can take
    /// the action, so that their number is what the user reads.
    pub(super) fn offered_on_all(filter: StatusFilter) -> Vec<Self> {
        match filter {
            StatusFilter::All => Vec::new(),
            // of the pending jobs
            StatusFilter::Active => vec![BulkAction::Cancel],
            StatusFilter::Only(_) => Self::offered(filter),
        }
    }
}

/// What an action on the selected jobs did.
#[derive(Debug, Clone, Copy)]
pub struct BulkDone {
    action: BulkAction,
    done: u64,
    skipped: u64,
}

impl BulkDone {
    pub const fn class(self) -> &'static str {
        if self.done > 0 { "success" } else { "error" }
    }

    pub fn text(self) -> String {
        let did = self.action.did();
        let jobs = if self.done == 1 { "job" } else { "jobs" };
        let skipped = match self.skipped {
            0 => String::new(),
            n => format!(" {n} skipped."),
        };
        format!("{} {jobs} {did}.{skipped}", self.done)
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/jobs.html")]
pub struct JobsPage {
    nav: Nav,
    list: JobsList,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/partials/job_history.html")]
pub struct JobHistoryPartial {
    id: i64,
    history: Vec<history::JobHistoryRow>,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/job.html")]
pub struct JobPage {
    nav: Nav,
    job: JobDetailView,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/partials/job_detail.html")]
pub struct JobDetailPartial {
    job: JobDetailView,
}

async fn load_list(state: &AppState, params: &ListParams) -> Result<JobsList, Error> {
    let search = params.search();
    let query = JobQuery {
        status: params.status,
        source: params.source,
        // the one field of the UI: none of the API's own
        key: None,
        url: None,
        search: search.map(str::to_owned),
        parent_id: None,
        schedule_id: None,
        before: params.before,
        limit: i32::from(PAGE_SIZE) + 1,
    };
    let (jobs, counted) = tokio::try_join!(
        db::jobview::list(&state.pool, &query),
        state.stats.queue(&state.pool),
    )?;
    let QueueNow {
        at: _,
        queue,
        recent,
    } = *counted;
    let now = Utc::now();
    let (mut page, past_deadline) = match jobs {
        JobList::Page(page) => (page, false),
        JobList::PastDeadline => (
            JobRows {
                jobs: Vec::new(),
                searched_from: None,
            },
            true,
        ),
    };
    let more = cut_page(&mut page.jobs, PAGE_SIZE.into());
    let rows: Vec<JobRowView> = page
        .jobs
        .iter()
        .map(|job| JobRowView::new(job, now))
        .collect();
    // live updates only on the first page, and never under a selection
    let live = params.live && params.before.is_none() && !params.select;
    let actions = BulkAction::offered(params.status);
    let page_at = |before| {
        ListParams {
            before,
            ..params.clone()
        }
        .href()
    };
    let paged = more || params.before.is_some() || page.searched_from.is_some();
    let all_actions = BulkAction::offered_on_all(params.status);
    let on_all = paged && !params.search_ignored() && !all_actions.is_empty();
    let older_href = more
        .then(|| rows.last().map(|last| page_at(Some(last.id))))
        .flatten();
    let further = page.searched_from.filter(|_| !more);
    let further_href = further.map(|from| page_at(Some(from)));
    let searched_note = further
        .filter(|_| !rows.is_empty())
        .map(|from| format!("Searched the jobs from #{from} on."));
    let empty = match (past_deadline, page.searched_from, search) {
        (true, _, _) => Empty::PastDeadline,
        (false, Some(from), _) => Empty::NoMatchFrom(from),
        (false, None, _) if params.before.is_some() => Empty::NoOlder,
        (false, None, Some(_)) => Empty::NoMatch,
        (false, None, None) => Empty::NoJobs,
    };
    let filters = StatusFilter::ALL
        .into_iter()
        .map(|filter| FilterLink {
            label: filter.label(),
            href: ListParams {
                status: filter,
                before: None,
                ..params.clone()
            }
            .href(),
            current: filter == params.status,
        })
        .collect();
    let stats = vec![
        StatCard {
            label: "Scheduled",
            value: queue.scheduled.to_string(),
            hint: "waiting for their time".into(),
        },
        StatCard {
            label: "Queued",
            value: (queue.waiting + queue.enqueued).to_string(),
            hint: format!("{} ready · {} waiting", queue.enqueued, queue.waiting),
        },
        StatCard {
            label: "Processing",
            value: queue.processing.to_string(),
            hint: format!("on {} live instances", recent.instances),
        },
        StatCard {
            label: "Failed, 24 h",
            value: recent.failed_24h.to_string(),
            hint: format!("of {} processed", recent.processed_24h),
        },
        StatCard {
            label: "Queue lag",
            value: if queue.lag < 10.0 {
                format!("{:.1} s", queue.lag)
            } else {
                relative(-(queue.lag.max(0.0) as i64))
                    .trim_end_matches(" ago")
                    .to_owned()
            },
            hint: "oldest job ready for a worker".into(),
        },
    ];
    let status_word = match params.status {
        StatusFilter::All => String::new(),
        filter @ (StatusFilter::Active | StatusFilter::Only(_)) => format!("{} ", filter.as_str()),
    };
    Ok(JobsList {
        status: params.status.as_str(),
        source: params.source,
        q: params.q.clone(),
        live,
        paused: !params.live,
        select: params.select,
        select_href: (params.select || !actions.is_empty()).then(|| {
            ListParams {
                select: !params.select,
                ..params.clone()
            }
            .href()
        }),
        actions,
        on_all,
        all_actions,
        query: params.query(),
        done: params.done,
        pause_href: ListParams {
            live: false,
            ..params.clone()
        }
        .href(),
        // the live list has no selection
        resume_href: ListParams {
            select: false,
            before: None,
            live: true,
            ..params.clone()
        }
        .href(),
        newest_href: params.before.map(|_| page_at(None)),
        older_href,
        further_href,
        searched_note,
        every: if search.is_some_and(|q| !is_number(q)) {
            EVERY_SEARCH
        } else {
            EVERY
        },
        empty,
        filters,
        stats,
        summary: format!("{} {status_word}jobs shown", rows.len()),
        rows,
    })
}

pub async fn jobs_page(State(state): State<Arc<AppState>>, RawQuery(query): RawQuery) -> Response {
    let params = ListParams::parse(query.as_deref());
    match load_list(&state, &params).await {
        Ok(list) => JobsPage {
            nav: Nav::new(&state, "jobs").with_live(Live::new(
                list.live,
                list.every,
                &list.pause_href,
                &list.resume_href,
            )),
            list,
        }
        .into_response(),
        Err(err) => server_error(&err),
    }
}

pub async fn job_history(State(state): State<Arc<AppState>>, Path(id): Path<i64>) -> Response {
    match history::get_by_id(&state.pool, id, None, 200).await {
        Ok(history) => JobHistoryPartial { id, history }.into_response(),
        Err(err) => server_error(&err),
    }
}

async fn load_job(state: &AppState, id: i64) -> Result<Option<JobDetailView>, Error> {
    let (job, result, history, callbacks) = tokio::try_join!(
        db::jobview::get(&state.pool, id),
        results::get_by_id(&state.pool, id),
        history::get_by_id(&state.pool, id, None, 500),
        db::jobview::callbacks(&state.pool, id),
    )?;
    let Some(job) = job else {
        return Ok(None);
    };
    let result = result.map(results::JobResult::from);
    Ok(Some(JobDetailView::new(
        &job,
        result.as_ref(),
        history,
        state.options.trace_url.as_deref(),
        &callbacks,
        Utc::now(),
    )))
}

pub async fn job_page(State(state): State<Arc<AppState>>, Path(id): Path<i64>) -> Response {
    match load_job(&state, id).await {
        Ok(Some(job)) => JobPage {
            nav: Nav::new(&state, "jobs"),
            job,
        }
        .into_response(),
        Ok(None) => not_found(&state, format!("Job {id}")),
        Err(err) => server_error(&err),
    }
}

/// The job alone, for the Refresh button of its page.
pub async fn job_live(State(state): State<Arc<AppState>>, Path(id): Path<i64>) -> Response {
    match load_job(&state, id).await {
        Ok(Some(job)) => JobDetailPartial { job }.into_response(),
        // deleted meanwhile: the whole page says so, not a page inside the page
        Ok(None) => [("hx-redirect", format!("/ui/jobs/{id}"))].into_response(),
        Err(err) => server_error(&err),
    }
}

#[derive(Clone, Copy)]
enum Action {
    Retry,
    Run,
    Cancel,
}

async fn act(state: &AppState, id: i64, headers: &HeaderMap, action: Action) -> Response {
    let outcome = match action {
        Action::Retry => db::jobqueue::requeue_job(&state.pool, id, &state.instance_id).await,
        Action::Run => db::jobqueue::run_job_now(&state.pool, id, &state.instance_id).await,
        Action::Cancel => db::jobqueue::cancel_job(&state.pool, id, &state.instance_id).await,
    };
    let outcome = match outcome {
        Ok(done) => state.wake_after(done),
        Err(err) => return server_error(&err),
    };
    if !is_htmx(headers) {
        return Redirect::to(&format!("/ui/jobs/{id}")).into_response();
    }
    let job = match load_job(state, id).await {
        Ok(Some(job)) => job,
        Ok(None) => return not_found(state, format!("Job {id}")),
        Err(err) => return server_error(&err),
    };
    let notice = match (action, outcome) {
        (Action::Retry, ActionOutcome::Done) => {
            ("success", "Queued again: it runs now.".to_owned())
        }
        (Action::Run, ActionOutcome::Done) => ("success", "Queued to run now.".to_owned()),
        (Action::Cancel, ActionOutcome::Done) => ("success", "Cancelled.".to_owned()),
        (_, ActionOutcome::Conflict) => (
            "error",
            "Not possible any more: the job changed meanwhile.".to_owned(),
        ),
        (_, ActionOutcome::NotFound) => ("error", "The job does not exist.".to_owned()),
    };
    let status = match outcome {
        ActionOutcome::Done => StatusCode::OK,
        ActionOutcome::Conflict | ActionOutcome::NotFound => StatusCode::CONFLICT,
    };
    let mut job = job;
    job.notice = Some(notice);
    (status, JobDetailPartial { job }).into_response()
}

pub async fn job_retry(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    act(&state, id, &headers, Action::Retry).await
}

pub async fn job_run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    act(&state, id, &headers, Action::Run).await
}

pub async fn job_cancel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    act(&state, id, &headers, Action::Cancel).await
}

/// What an action on several jobs did.
#[derive(Serialize)]
pub(super) struct Acted {
    pub done: u64,
    /// An error ended it before the last job: those not done can be sent again.
    pub stopped: bool,
}

/// `retried`: the statuses that a retry takes. An error only when nothing was done.
pub(super) async fn act_on(
    state: &AppState,
    action: BulkAction,
    jobs: &[Seen],
    retried: &[JobStatus],
) -> Result<Acted, Error> {
    let (pool, instance_id) = (&state.pool, &state.instance_id);
    let (moved, ended) = match action {
        BulkAction::Run => (
            db::jobqueue::run_jobs_now(pool, jobs, instance_id).await?,
            Ok(()),
        ),
        BulkAction::Retry => (
            db::jobqueue::requeue_jobs(pool, jobs, retried, instance_id).await?,
            Ok(()),
        ),
        BulkAction::Cancel => db::jobqueue::cancel_jobs(pool, jobs, instance_id).await,
    };
    let done = state.wake_moved(moved);
    let stopped = match ended {
        Ok(()) => false,
        Err(err) if done == 0 => return Err(err),
        Err(err) => {
            tracing::error!("bulk cancel stopped after {done} jobs: {err:?}");
            true
        }
    };
    Ok(Acted { done, stopped })
}

/// An action on the jobs selected on a page of the list (`id`, one per job), then back to that
/// page (`page`, its query) with what was done.
pub async fn jobs_bulk(
    State(state): State<Arc<AppState>>,
    Path(action): Path<String>,
    body: Bytes,
) -> Response {
    let Some(action) = BulkAction::parse(&action) else {
        return not_found(&state, format!("Action {action}"));
    };
    let mut ids = BTreeSet::new();
    let mut page = ListParams::default();
    for (key, value) in form_urlencoded::parse(&body) {
        match key.as_ref() {
            "id" => ids.extend(value.parse::<i64>().ok()),
            "page" => page = ListParams::parse(Some(&value)),
            _ => {}
        }
    }
    let back = page.href();
    if ids.is_empty() {
        return Redirect::to(&back).into_response();
    }
    if ids.len() > usize::from(PAGE_SIZE) {
        return refused(format!("At most {PAGE_SIZE} jobs at once."));
    }
    let jobs: Vec<Seen> = ids.into_iter().map(Seen::any_attempt).collect();
    // stopped or not, the page says how many were done and how many were not
    let done = match act_on(&state, action, &jobs, &BulkAction::RETRIED).await {
        Ok(Acted { done, stopped: _ }) => done,
        Err(err) => return server_error(&err),
    };
    let skipped = (jobs.len() as u64).saturating_sub(done);
    let did = action.as_str();
    Redirect::to(&format!("{back}&did={did}&done={done}&skipped={skipped}")).into_response()
}

/// `DELETE` from htmx (then `HX-Redirect`), `POST .../delete` from a plain form.
pub async fn job_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = db::jobqueue::delete(&state.pool, id).await {
        return server_error(&err);
    }
    redirect(&headers, "/ui/jobs")
}

#[test]
fn bulk_actions_are_offered_by_status_of_list() {
    use BulkAction::{Cancel, Retry, Run};
    let offered = |status| BulkAction::offered(StatusFilter::Only(status));
    assert_eq!(offered(JobStatus::Scheduled), [Run, Cancel]);
    assert_eq!(offered(JobStatus::Retrying), [Run, Cancel]);
    assert_eq!(offered(JobStatus::Enqueued), [Cancel]);
    assert_eq!(offered(JobStatus::Processing), []);
    assert_eq!(offered(JobStatus::Completed), []);
    assert_eq!(offered(JobStatus::Failed), [Retry]);
    assert_eq!(BulkAction::offered(StatusFilter::Active), [Run, Cancel]);
    assert_eq!(BulkAction::offered(StatusFilter::All), [Run, Retry, Cancel]);
}
