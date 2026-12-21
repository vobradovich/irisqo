use std::{collections::HashMap, sync::Arc};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    MAX_JOBS,
    db::{self, Batch, BatchCreate, BatchCreateRow, BatchMeta, BatchQuery, BatchState, Find},
};
use crate::{
    db::{
        jobqueue::{self, Freed},
        jobview::{self, JobStatus, JobView},
    },
    handlers::{
        extract::{Path, Query},
        http::{Created, parse_body},
        job_request::{Errors, JobRequest, check_callback},
    },
    models::{
        AppState, CursorPage, Error, FromQuery, JobCallback, JobCreate, JobKey, JobMeta, NewJob,
        PageSize, ParamError, Params, Problem, TargetPolicy, WorkerOptions,
    },
};

pub fn routes(state: Arc<AppState>) -> Router {
    let limit = state.options.max_batch_body_size;
    Router::new()
        .route("/batches", post(create).layer(DefaultBodyLimit::max(limit)))
        .route("/batches", get(list))
        .route("/batches/{id}", get(get_by_id))
        .route("/batches/{id}/jobs", get(jobs))
        .route("/batches/{id}/cancel", post(cancel_by_id))
        .with_state(state)
}

/// Jobs queued together, with one callback when all of them have ended (docs/batches.md).
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct BatchRequest {
    /// 1 to 255 visible ASCII characters, no space. A repeated key returns the existing batch while
    /// it is kept.
    key: Option<String>,
    /// The jobs, without a schedule (`cron`, `interval`, `tz`, `until`). A `key` that another job
    /// has refuses the batch.
    // read one by one: every job that is not valid is reported, not only the first
    #[schema(value_type = Vec<JobRequest>, min_items = 1, max_items = 1000)]
    jobs: Vec<Box<RawValue>>,
    /// A request that irisqo makes once, when every job has ended (`irisqo.batch.finished`). Its
    /// `url` is required; it has no `types`.
    #[schema(value_type = Option<JobCallback>)]
    callback: Option<Box<RawValue>>,
}

impl BatchRequest {
    fn validate(
        self,
        options: &WorkerOptions,
        targets: &TargetPolicy,
        max_body_size: usize,
        now: DateTime<Utc>,
    ) -> Result<BatchCreate, Error> {
        if self.jobs.len() > MAX_JOBS {
            return Err(Error::TooManyJobs(self.jobs.len()));
        }
        let mut errors = Vec::new();
        let key = self.key.and_then(|key| {
            JobKey::try_from(key)
                .map_err(|rule| errors.push(ParamError::new("key", rule)))
                .ok()
        });
        if self.jobs.is_empty() {
            errors.push(ParamError::new("jobs", "must have at least 1 job"));
        }
        let mut jobs = Vec::with_capacity(self.jobs.len());
        let mut keys: HashMap<JobKey, usize> = HashMap::new();
        for (index, job) in self.jobs.iter().enumerate() {
            let parent = format!("jobs[{index}]");
            match read_job(job, &parent, options, targets, max_body_size, now) {
                Ok(job) => {
                    if let Some(key) = &job.key
                        && let Some(first) = keys.insert(key.clone(), index)
                    {
                        errors.push(ParamError::new(
                            format!("{parent}.key"),
                            format!("is the key of jobs[{first}] too"),
                        ));
                    }
                    jobs.push(job);
                }
                Err(found) => errors.extend(found),
            }
        }
        let callback = self.callback.and_then(|callback| {
            read_callback(&callback, targets)
                .map_err(|found| errors.extend(found))
                .ok()
        });
        if !errors.is_empty() {
            return Err(Error::InvalidParams(errors));
        }
        // the timeout of the callback and the trace go by the rules of a job
        let JobMeta {
            callback,
            traceparent,
            tracestate,
            ..
        } = JobMeta {
            callback,
            ..JobMeta::default()
        }
        .normalized(options);
        Ok(BatchCreate {
            key,
            meta: BatchMeta {
                callback,
                traceparent,
                tracestate,
            },
            jobs,
        })
    }
}

/// `parent` is the place of the job in the request, `jobs[3]`: the errors are named by it.
fn read_job(
    job: &RawValue,
    parent: &str,
    options: &WorkerOptions,
    targets: &TargetPolicy,
    max_body_size: usize,
    now: DateTime<Utc>,
) -> Result<JobCreate, Vec<ParamError>> {
    let mut job: JobRequest = serde_json::from_str(job.get()).map_err(|err| {
        vec![ParamError::new(
            parent.to_owned(),
            format!("is not a valid job: {err}"),
        )]
    })?;
    let mut errors = Errors::default();
    let scheduled = [
        ("cron", job.cron.take().is_some()),
        ("interval", job.interval.take().is_some()),
        ("tz", job.tz.take().is_some()),
        ("until", job.until.take().is_some()),
    ];
    for (field, _) in scheduled.into_iter().filter(|&(_, set)| set) {
        errors.add(field, "is for a schedule: a job of a batch runs once");
    }
    match job.validate(options, targets, now) {
        Ok(NewJob::Job(job)) => {
            if job.body.len() > max_body_size {
                errors.add("body", format!("must be at most {max_body_size} bytes"));
            }
            if errors.0.is_empty() {
                return Ok(job);
            }
        }
        // its fields were taken out above
        Ok(NewJob::Schedule(_)) => errors.add("cron", "is for a schedule"),
        Err(found) => errors.0.extend(found),
    }
    Err(errors.0.into_iter().map(|err| err.under(parent)).collect())
}

fn read_callback(
    callback: &RawValue,
    targets: &TargetPolicy,
) -> Result<JobCallback, Vec<ParamError>> {
    let callback: JobCallback = serde_json::from_str(callback.get()).map_err(|err| {
        vec![ParamError::new(
            "callback",
            format!("is not a valid callback: {err}"),
        )]
    })?;
    let mut errors = Errors::default();
    if callback.types.is_some() {
        errors.add(
            "callback.types",
            "is not for a batch: it has one type, irisqo.batch.finished",
        );
    }
    let callback = check_callback(callback, targets, &mut errors);
    if errors.0.is_empty() {
        Ok(callback)
    } else {
        Err(errors.0)
    }
}

/// Creates a batch: all its jobs are queued, or none. A repeated batch `key` returns the existing
/// batch while it is kept, whatever the jobs.
#[utoipa::path(
    post,
    path = "/api/v1/batches",
    operation_id = "create_batch",
    tag = "batches",
    request_body = BatchRequest,
    responses(
        (status = 201, description = "The new batch", body = BatchCreateRow),
        (status = 200, description = "The existing batch of the key", body = BatchCreateRow),
        (status = 400, description = "Invalid fields: `errors` name them, `jobs[3].url`", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "Other jobs have keys of its jobs: `errors` name them, `jobs[3].key`", body = Problem, content_type = "application/problem+json"),
        (status = 413, description = "Over 1000 jobs, or over the size of a request"),
        (status = 503, description = "The database was locked or too slow: retry after `Retry-After`", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<impl IntoResponse, Problem> {
    let options = &state.options;
    let batch = parse_body::<BatchRequest>(&body, "batch")?.validate(
        &options.worker,
        &state.targets,
        options.max_body_size,
        Utc::now(),
    )?;
    let mut conn = state.pool.acquire().await.map_err(Error::from)?;
    let (row, stored) = db::create(&mut conn, &batch, &state.instance_id).await?;
    drop(conn);
    if stored.queued {
        for job in &batch.jobs {
            Created::of(job).notify(&state);
        }
    }
    let location = [("location", format!("/api/v1/batches/{}", row.id))];
    Ok((stored.status(), location, Json(row)))
}

#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct BatchesFilter {
    /// `open` or `finished`; both when absent.
    #[param(inline)]
    state: Option<BatchState>,
    /// The whole key: at most one batch.
    #[param(value_type = Option<String>)]
    key: Option<JobKey>,
    /// The size of a page: 10 when absent, 100 at most.
    #[param(value_type = i32, minimum = 1, maximum = 100, required = false)]
    limit: PageSize<100, 10>,
    /// The `next_cursor` of the previous page.
    #[param(minimum = 1)]
    cursor: Option<i64>,
}

impl FromQuery for BatchesFilter {
    fn from_query(p: &mut Params<'_>) -> Self {
        BatchesFilter {
            state: p.one_of("state", &BatchState::ALL, BatchState::as_str),
            key: JobKey::read(p),
            limit: PageSize::read(p),
            cursor: p.number("cursor", 1..=i64::MAX),
        }
    }
}

/// A page of the batches, newest first.
#[utoipa::path(
    get,
    path = "/api/v1/batches",
    operation_id = "list_batches",
    tag = "batches",
    params(BatchesFilter),
    responses(
        (status = 200, description = "A page of batches", body = CursorPage<Batch>),
        (status = 400, description = "Invalid parameters", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Query(filter): Query<BatchesFilter>,
) -> Result<Json<CursorPage<Batch>>, Problem> {
    let query = BatchQuery {
        state: filter.state,
        find: filter.key.as_deref().map(Find::Key),
        before: filter.cursor,
        limit: filter.limit.with_next(),
    };
    let batches = db::list(&state.pool, &query).await?;
    let page = CursorPage::new(filter.limit, filter.cursor, batches);
    Ok(Json(page))
}

/// A batch with its counters: of the moment it finished, or of now while it is open.
#[utoipa::path(
    get,
    path = "/api/v1/batches/{id}",
    operation_id = "get_batch",
    tag = "batches",
    params(("id" = i64, Path, description = "The id of the batch")),
    responses(
        (status = 200, description = "The batch", body = Batch),
        (status = 404, description = "No such batch", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_by_id(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Batch>, Problem> {
    Ok(Json(find(&state, id).await?))
}

async fn find(state: &AppState, id: i64) -> Result<Batch, Error> {
    db::get(&state.pool, id)
        .await?
        .ok_or(Error::BatchNotFound(id))
}

#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct BatchJobsFilter {
    /// The jobs of one status; all when absent.
    #[param(inline)]
    status: Option<JobStatus>,
    /// The `next_cursor` of the previous page.
    #[param(minimum = 1)]
    cursor: Option<i64>,
    /// The size of a page: 100 when absent, 1000 at most.
    #[param(value_type = i32, minimum = 1, maximum = 1000, required = false)]
    limit: PageSize<1000, 100>,
}

impl FromQuery for BatchJobsFilter {
    fn from_query(p: &mut Params<'_>) -> Self {
        BatchJobsFilter {
            status: p.one_of("status", &JobStatus::ALL, JobStatus::as_str),
            cursor: p.number("cursor", 1..=i64::MAX),
            limit: PageSize::read(p),
        }
    }
}

/// The jobs of a batch as they are now, oldest first, without their `body`.
#[utoipa::path(
    get,
    path = "/api/v1/batches/{id}/jobs",
    operation_id = "list_batch_jobs",
    tag = "batches",
    params(("id" = i64, Path, description = "The id of the batch"), BatchJobsFilter),
    responses(
        (status = 200, description = "The jobs of the batch", body = CursorPage<JobView>),
        (status = 400, description = "Invalid parameters", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such batch", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn jobs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(filter): Query<BatchJobsFilter>,
) -> Result<Json<CursorPage<JobView>>, Problem> {
    let jobs = jobview::batch_jobs(
        &state.pool,
        id,
        filter.status,
        filter.cursor,
        i64::from(filter.limit.with_next()),
    )
    .await?;
    if jobs.is_empty() {
        find(&state, id).await?;
    }
    Ok(Json(CursorPage::new(filter.limit, filter.cursor, jobs)))
}

/// Cancels the jobs of the batch that wait, each as `POST /jobs/{id}/cancel` does; a running one
/// goes on. The answer is the batch after it.
#[utoipa::path(
    post,
    path = "/api/v1/batches/{id}/cancel",
    operation_id = "cancel_batch",
    tag = "batches",
    params(("id" = i64, Path, description = "The id of the batch")),
    responses(
        (status = 200, description = "The batch after the cancel", body = Batch),
        (status = 404, description = "No such batch", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The batch is finished", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn cancel_by_id(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Batch>, Problem> {
    Ok(Json(cancel(&state, id).await?))
}

/// Cancels the jobs of an open batch that wait, each in a transaction of its own.
pub async fn cancel(state: &AppState, id: i64) -> Result<Batch, Error> {
    if find(state, id).await?.finished_at.is_some() {
        return Err(Error::BatchFinished(id));
    }
    let jobs = jobview::batch_jobs(&state.pool, id, None, None, MAX_JOBS as i64).await?;
    let mut conn = state.pool.acquire().await?;
    let mut cancelled = false;
    let mut freed = Vec::new();
    for job in jobs.iter().filter(|job| job.status.is_pending()) {
        // none: it started or ended meanwhile
        let Freed(flows) = jobqueue::cancel(&mut conn, job.id, &state.instance_id, None).await?;
        if let Some(flows) = flows {
            cancelled = true;
            freed.extend(flows);
        }
    }
    drop(conn);
    // once, not per job: the callbacks of the cancel, the freed places of the flows
    if cancelled {
        state.wake_workers();
        state.wake_promoter(freed);
    }
    find(state, id).await
}
