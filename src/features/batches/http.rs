use std::{collections::HashMap, sync::Arc};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    MAX_JOBS,
    db::{self, Batch, BatchCreate, BatchCreateRow, BatchMeta, BatchQuery, BatchState, Find},
};
use crate::{
    db::{
        jobqueue::{self, Freed},
        jobview::{self, JobStatus},
    },
    features::PagingResult,
    handlers::{
        http::{Created, KEY_RULE, is_key, parse_body},
        job_request::{Errors, JobRequest, check_callback},
    },
    models::{
        AppState, Error, JobCallback, JobCreate, JobMeta, NewJob, ParamError, Problem,
        TargetPolicy, WorkerOptions,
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
        if self.key.as_deref().is_some_and(|key| !is_key(key)) {
            errors.push(ParamError::new("key", KEY_RULE));
        }
        if self.jobs.is_empty() {
            errors.push(ParamError::new("jobs", "must have at least 1 job"));
        }
        let mut jobs = Vec::with_capacity(self.jobs.len());
        let mut keys: HashMap<String, usize> = HashMap::new();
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
            key: self.key,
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

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct BatchesFilter {
    /// `open` or `finished`; both when absent.
    #[param(inline)]
    state: Option<BatchState>,
    /// The whole key: at most one batch.
    key: Option<String>,
    /// The size of a page: 10 when absent, 100 at most.
    #[param(minimum = 1, maximum = 100)]
    limit: Option<i32>,
    /// Rows to skip, 0 when absent.
    offset: Option<i32>,
}

/// A page of the batches, newest first.
#[utoipa::path(
    get,
    path = "/api/v1/batches",
    operation_id = "list_batches",
    tag = "batches",
    params(BatchesFilter),
    responses((status = 200, description = "A page of batches", body = PagingResult<Batch>))
)]
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Query(filter): Query<BatchesFilter>,
) -> Result<impl IntoResponse, Problem> {
    let limit = filter.limit.unwrap_or(10).clamp(1, 100);
    let offset = filter.offset.unwrap_or(0).max(0);
    let query = BatchQuery {
        state: filter.state,
        find: filter.key.as_deref().map(Find::Key),
        before: None,
        limit,
        offset,
    };
    let data = db::list(&state.pool, &query).await?;
    Ok(Json(PagingResult {
        limit,
        offset,
        data,
    }))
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

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct BatchJobsFilter {
    /// The jobs of one status; all when absent.
    #[param(inline)]
    status: Option<JobStatus>,
    /// The id of the last job of the previous page: the page starts after it.
    after: Option<i64>,
    /// The size of a page: 100 when absent, 1000 at most.
    #[param(minimum = 1, maximum = 1000)]
    limit: Option<i64>,
}

/// A job of a batch, as it is now.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct BatchJobRow {
    id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    status: JobStatus,
}

/// The jobs of a batch with their status, by id. A page with fewer jobs than `limit` is the last
/// one; otherwise the next page is the one `after` the last job of this one.
#[utoipa::path(
    get,
    path = "/api/v1/batches/{id}/jobs",
    operation_id = "list_batch_jobs",
    tag = "batches",
    params(("id" = i64, Path, description = "The id of the batch"), BatchJobsFilter),
    responses(
        (status = 200, description = "The jobs of the batch", body = Vec<BatchJobRow>),
        (status = 404, description = "No such batch", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn jobs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(filter): Query<BatchJobsFilter>,
) -> Result<impl IntoResponse, Problem> {
    let limit = filter.limit.unwrap_or(100).clamp(1, 1000);
    let jobs = jobview::batch_jobs(&state.pool, id, filter.status, filter.after, limit).await?;
    if jobs.is_empty() {
        find(&state, id).await?;
    }
    let jobs: Vec<_> = jobs
        .into_iter()
        .map(|job| BatchJobRow {
            id: job.id,
            key: job.key,
            status: job.status,
        })
        .collect();
    Ok(Json(jobs))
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
