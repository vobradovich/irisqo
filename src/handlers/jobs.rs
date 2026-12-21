use super::{
    extract::{Path, Query},
    http::{create_job, job_headers, parse_body},
    job_request::JobRequest,
};
use crate::{
    db::{
        self,
        jobqueue::ActionOutcome,
        jobview::{self, JobList, JobQuery, JobRows, JobView, SourceFilter, StatusFilter},
    },
    models::{
        AppState, CursorPage, Error, FromQuery, JobCreateRow, JobKey, PageSize, Params, Problem,
    },
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use std::sync::Arc;

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/jobs",
            post(create).layer(DefaultBodyLimit::max(state.options.max_body_size)),
        )
        .route("/jobs", get(list))
        .route("/jobs/{id}", get(get_by_id).delete(delete_by_id))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/jobs/{id}/retry", post(retry))
        .route("/jobs/{id}/run", post(run))
        .with_state(state)
}

/// Creates a job from JSON, or declares a schedule with `cron` or `interval`.
/// A repeated job `key` returns the existing job while it is kept (`--retention`,
/// `--retention-failed` for a failed one); a schedule `key` works as `PUT /api/v1/schedules/{id}`. Job identifiers are in the body and in the headers.
#[utoipa::path(
    post,
    path = "/api/v1/jobs",
    operation_id = "create_job",
    tag = "jobs",
    request_body = JobRequest,
    responses(
        (status = 201, description = "The new job or the first run of a new schedule", body = JobCreateRow),
        (status = 200, description = "The existing job, or the run of a schedule declared again", body = JobCreateRow),
        (status = 400, description = "Invalid fields (RFC 9457 problem with `errors`)", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The database was locked or too slow: retry after `Retry-After`", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<impl IntoResponse, Problem> {
    let job = parse_body::<JobRequest>(&body, "job")?
        .validate(&state.options.worker, &state.targets, Utc::now())
        .map_err(Error::InvalidParams)?;
    let (job, stored) = create_job(&state, job).await?;
    Ok((stored.status(), job_headers(&job), Json(job)))
}

#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct JobsFilter {
    /// The jobs of one status, the `active` ones (not finished yet) or `all`, as when absent.
    #[param(inline, required = false)]
    status: StatusFilter,
    /// The runs of schedules, the callbacks (of jobs and batches), the jobs that are neither
    /// (`direct`) or `any`, as when absent. The runs of a deleted schedule are `direct`.
    #[param(inline, required = false)]
    source: SourceFilter,
    /// The whole key: at most one job.
    #[param(value_type = Option<String>)]
    key: Option<JobKey>,
    /// A part of the URL.
    url: Option<String>,
    /// The callbacks of this job.
    #[param(minimum = 1)]
    parent_id: Option<i64>,
    /// The runs of this schedule, a run now too.
    schedule_id: Option<String>,
    /// The `next_cursor` of the previous page.
    #[param(minimum = 1)]
    cursor: Option<i64>,
    /// The size of a page: 100 when absent, 1000 at most.
    #[param(value_type = i32, minimum = 1, maximum = 1000, required = false)]
    limit: PageSize<1000, 100>,
}

impl FromQuery for JobsFilter {
    fn from_query(p: &mut Params<'_>) -> Self {
        JobsFilter {
            status: p
                .one_of("status", &StatusFilter::ALL, StatusFilter::as_str)
                .unwrap_or(StatusFilter::All),
            source: p
                .one_of("source", &SourceFilter::ALL, SourceFilter::as_str)
                .unwrap_or_default(),
            key: JobKey::read(p),
            url: p.text("url"),
            parent_id: p.number("parent_id", 1..=i64::MAX),
            schedule_id: p.text("schedule_id"),
            cursor: p.number("cursor", 1..=i64::MAX),
            limit: PageSize::read(p),
        }
    }
}

/// List the jobs, newest first, without their `body`.
///
/// A search by a part of the URL among finished jobs reads a window of ids at a time, unless
/// `schedule_id` is given: its page may have fewer jobs than `limit`, even none, and still a
/// `next_cursor`.
#[utoipa::path(
    get,
    path = "/api/v1/jobs",
    operation_id = "list_jobs",
    tag = "jobs",
    params(JobsFilter),
    responses(
        (status = 200, description = "A page of jobs", body = CursorPage<JobView>),
        (status = 400, description = "Invalid parameters, or the list took too long: narrow it", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Query(filter): Query<JobsFilter>,
) -> Result<Json<CursorPage<JobView>>, Problem> {
    let slow = match (&filter.url, &filter.key, &filter.schedule_id) {
        (Some(_), _, _) => "url",
        (None, Some(_), _) => "key",
        (None, None, Some(_)) => "schedule_id",
        (None, None, None) => "source",
    };
    let query = JobQuery {
        status: filter.status,
        source: filter.source,
        key: filter.key,
        url: filter.url,
        search: None,
        parent_id: filter.parent_id,
        schedule_id: filter.schedule_id,
        before: filter.cursor,
        limit: filter.limit.with_next(),
    };
    let JobList::Page(JobRows {
        jobs,
        searched_from,
    }) = jobview::list(&state.pool, &query).await?
    else {
        return Err(Error::invalid(slow, "took too long: narrow it by other filters").into());
    };
    let page = CursorPage::new(filter.limit, filter.cursor, jobs);
    // a search by URL: the next window
    Ok(Json(page.or_next(searched_from)))
}

/// Deletes the job with its history and result; `204` also when there is no such job.
#[utoipa::path(
    delete,
    path = "/api/v1/jobs/{id}",
    operation_id = "delete_job",
    tag = "jobs",
    params(("id" = i64, Path, description = "The id of the job")),
    responses((status = 204, description = "Deleted"))
)]
pub(crate) async fn delete_by_id(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, Problem> {
    let _ = db::jobqueue::delete(&state.pool, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The job as it is stored, with its status; the values of the headers meant for the target are hidden.
#[utoipa::path(
    get,
    path = "/api/v1/jobs/{id}",
    operation_id = "get_job",
    tag = "jobs",
    params(("id" = i64, Path, description = "The id of the job")),
    responses(
        (status = 200, description = "The job", body = JobView),
        (status = 404, description = "No such job", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_by_id(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Response, Problem> {
    let job = jobview::get(&state.pool, id)
        .await?
        .ok_or(Error::JobNotFound(id))?;
    Ok(Json(job).into_response())
}

/// `refused`: why a job is not in the state the action needs.
fn action_status(
    id: i64,
    outcome: ActionOutcome,
    refused: &'static str,
) -> Result<StatusCode, Problem> {
    match outcome {
        ActionOutcome::Done => Ok(StatusCode::NO_CONTENT),
        ActionOutcome::Conflict => {
            Err(Problem::new(StatusCode::CONFLICT).with_detail(format!("Job {id} {refused}.")))
        }
        ActionOutcome::NotFound => Err(Error::JobNotFound(id).into()),
    }
}

/// Cancels a pending job; 409 when it is running or already processed.
#[utoipa::path(
    post,
    path = "/api/v1/jobs/{id}/cancel",
    operation_id = "cancel_job",
    tag = "jobs",
    params(("id" = i64, Path, description = "The id of the job")),
    responses(
        (status = 204, description = "Cancelled"),
        (status = 409, description = "The job is running or already processed", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such job", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn cancel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, Problem> {
    let done = db::jobqueue::cancel_job(&state.pool, id, &state.instance_id).await?;
    action_status(
        id,
        state.wake_after(done),
        "is running or already processed",
    )
}

/// Runs a scheduled or retrying job now; 409 in any other status. A job of a flow still waits for
/// its place; the next run of a schedule keeps its time.
#[utoipa::path(
    post,
    path = "/api/v1/jobs/{id}/run",
    operation_id = "run_job",
    tag = "jobs",
    params(("id" = i64, Path, description = "The id of the job")),
    responses(
        (status = 204, description = "Queued to run now"),
        (status = 409, description = "The job is queued, running or processed, or is being changed right now", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such job", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, Problem> {
    let done = db::jobqueue::run_job_now(&state.pool, id, &state.instance_id).await?;
    action_status(
        id,
        state.wake_after(done),
        "is already queued, running or processed, or is being changed right now",
    )
}

/// Runs a processed job once more; 409 when it is still pending or running.
#[utoipa::path(
    post,
    path = "/api/v1/jobs/{id}/retry",
    operation_id = "retry_job",
    tag = "jobs",
    params(("id" = i64, Path, description = "The id of the job")),
    responses(
        (status = 204, description = "Queued once more"),
        (status = 409, description = "The job is still pending or running", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such job", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn retry(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, Problem> {
    let done = db::jobqueue::requeue_job(&state.pool, id, &state.instance_id).await?;
    action_status(id, state.wake_after(done), "is still pending or running")
}
