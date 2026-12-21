//! Jobs: the live list, a job page and its actions.

use std::sync::Arc;

use askama::Template;
use askama_web::WebTemplate;
use axum::{
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use chrono::Utc;
use url::form_urlencoded;

use super::{
    FilterLink, Live, Nav, PAGE_SIZE, is_htmx, not_found, query_pairs, redirect, server_error,
    views::{JobDetailView, JobRowView, filters, relative},
};
use crate::models::cut_page;
use crate::{
    db::{
        self,
        jobqueue::ActionOutcome,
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

/// The list as the request asks for it, and the links to change it.
pub struct JobsList {
    pub status: &'static str,
    pub source: &'static str,
    pub q: String,
    pub live: bool,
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
struct ListParams {
    status: StatusFilter,
    source: SourceFilter,
    q: String,
    before: Option<i64>,
    live: bool,
}

impl Default for ListParams {
    fn default() -> Self {
        ListParams {
            status: StatusFilter::default(),
            source: SourceFilter::default(),
            q: String::new(),
            before: None,
            live: true,
        }
    }
}

impl ListParams {
    fn parse(query: Option<&str>) -> Self {
        let mut params = ListParams::default();
        for (key, value) in query_pairs(query) {
            match key.as_ref() {
                "status" => params.status = StatusFilter::parse(&value).unwrap_or_default(),
                "source" => params.source = SourceFilter::parse(&value).unwrap_or_default(),
                "q" => params.q = value.trim().to_owned(),
                "cursor" => params.before = value.parse().ok(),
                "live" => params.live = value != "0",
                _ => {}
            }
        }
        params
    }

    /// The search, once it is one: a number (an id) or 3 characters at least. Less matches nearly
    /// every URL: the whole list, while the live search waits for more.
    fn search(&self) -> Option<&str> {
        let q = self.q.as_str();
        (is_number(q) || q.chars().count() >= SEARCH_MIN_CHARS).then_some(q)
    }

    fn query(&self, status: StatusFilter, before: Option<i64>, live: bool) -> String {
        let mut out = form_urlencoded::Serializer::new(String::new());
        out.append_pair("status", status.as_str());
        if self.source != SourceFilter::Any {
            out.append_pair("source", self.source.as_str());
        }
        if !self.q.is_empty() {
            out.append_pair("q", &self.q);
        }
        if let Some(before) = before {
            out.append_pair("cursor", &before.to_string());
        }
        if !live {
            out.append_pair("live", "0");
        }
        out.finish()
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
    // live updates only on the first page
    let live = params.live && params.before.is_none();
    let page_from = |before: i64| {
        format!(
            "/ui/jobs?{}",
            params.query(params.status, Some(before), params.live)
        )
    };
    let older_href = more
        .then(|| rows.last().map(|last| page_from(last.id)))
        .flatten();
    let further = page.searched_from.filter(|_| !more);
    let further_href = further.map(page_from);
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
            href: format!("/ui/jobs?{}", params.query(filter, None, params.live)),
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
        source: params.source.as_str(),
        q: params.q.clone(),
        live,
        pause_href: format!(
            "/ui/jobs?{}",
            params.query(params.status, params.before, false)
        ),
        resume_href: format!("/ui/jobs?{}", params.query(params.status, None, true)),
        newest_href: params.before.map(|_| {
            format!(
                "/ui/jobs?{}",
                params.query(params.status, None, params.live)
            )
        }),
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
