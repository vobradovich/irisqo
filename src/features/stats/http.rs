use std::sync::Arc;

use axum::{Json, Router, extract::State, routing::get};
use chrono::{DateTime, Utc};
use serde::Serialize;
use utoipa::openapi::{Object, ObjectBuilder, Type};

use super::{Period, Slots, Totals};
use crate::{
    db::stats::{self, FailedSchedule, TopBy, TopJob},
    handlers::extract::{Path, Query},
    models::{AppState, Error, FromQuery, Params, Problem},
};

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/stats/queue", get(queue))
        .route("/stats/jobs", get(jobs))
        .route("/stats/top-jobs", get(top_jobs))
        .route("/stats/failing-schedules", get(failing_schedules))
        .route("/schedules/{id}/stats", get(schedule))
        .with_state(state)
}

/// `period` and `at` of a request: the period and the start of its first slot.
fn read_period(
    p: &mut Params<'_>,
    periods: &[Period],
    kept: Option<chrono::Duration>,
) -> (Period, DateTime<Utc>) {
    let now = Utc::now();
    let period = p
        .one_of("period", periods, Period::as_str)
        .unwrap_or_default();
    let latest = period.latest(now);
    let at = p.parse(
        "at",
        "must be an RFC 3339 time, as 2026-12-14T00:00:00Z",
        |at| DateTime::parse_from_rfc3339(at).ok(),
    );
    let Some(at) = at else {
        return (period, latest);
    };
    let since = period.cut(at.to_utc());
    let shown = |at: DateTime<Utc>| at.format("%Y-%m-%dT%H:%M:%SZ");
    if since > latest {
        p.error(
            "at",
            format!(
                "must not be after {}, the start of the latest period",
                shown(latest)
            ),
        );
    }
    if let Some(oldest) = kept.map(|kept| period.first_after(now - kept))
        && since < oldest
    {
        p.error(
            "at",
            format!(
                "must not be before {}: older ones are not kept",
                shown(oldest)
            ),
        );
    }
    (period, since)
}

#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct JobsPeriod {
    #[param(schema_with = jobs_period, required = false)]
    period: Period,
    /// The start of a past period, at most 30 days ago, rounded down to a UTC slot. The latest
    /// period when absent.
    #[param(required = false, nullable = false)]
    at: DateTime<Utc>,
}

impl FromQuery for JobsPeriod {
    fn from_query(p: &mut Params<'_>) -> Self {
        let (period, at) = read_period(p, &Period::ALL, Some(stats::STATS_KEPT));
        JobsPeriod { period, at }
    }
}

#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct TopPeriod {
    #[param(schema_with = top_by, required = false)]
    by: TopBy,
    #[param(schema_with = top_period, required = false)]
    period: Period,
    /// The start of a past period, at most 24 hours ago, rounded down to a UTC slot. The latest
    /// period when absent.
    #[param(required = false, nullable = false)]
    at: DateTime<Utc>,
}

impl FromQuery for TopPeriod {
    fn from_query(p: &mut Params<'_>) -> Self {
        let by = p
            .one_of("by", &TopBy::ALL, TopBy::as_str)
            .unwrap_or_default();
        let (period, at) = read_period(p, &Period::TOP, Some(stats::TOP_KEPT));
        TopPeriod { by, period, at }
    }
}

#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct RunsPeriod {
    #[param(schema_with = schedule_period, required = false)]
    period: Period,
    /// The start of a past period, rounded down to a UTC slot. The latest period when absent.
    #[param(required = false, nullable = false)]
    at: DateTime<Utc>,
}

impl FromQuery for RunsPeriod {
    fn from_query(p: &mut Params<'_>) -> Self {
        // no limit back: how long the runs are kept is an option of the retention
        let (period, at) = read_period(p, &Period::SCHEDULE, None);
        RunsPeriod { period, at }
    }
}

/// A value of `names`.
fn one_of(names: impl IntoIterator<Item = &'static str>) -> ObjectBuilder {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some(names))
}

/// The parameter `period`: described by its schema, as utoipa drops the doc of the field.
fn period_param(periods: &[Period]) -> Object {
    one_of(periods.iter().map(|period| period.as_str()))
        .default(Some(Period::default().as_str().into()))
        .build()
}

fn jobs_period() -> Object {
    period_param(&Period::ALL)
}

fn top_period() -> Object {
    period_param(&Period::TOP)
}

fn schedule_period() -> Object {
    period_param(&Period::SCHEDULE)
}

fn top_by() -> Object {
    one_of(TopBy::ALL.map(TopBy::as_str))
        .default(Some(TopBy::default().as_str().into()))
        .description(Some(
            "`duration`: the longest jobs. `attempt`: those with the most attempts, only the ones tried again.",
        ))
        .build()
}

/// The periods an answer may have.
fn top_periods() -> Object {
    one_of(Period::TOP.map(Period::as_str)).build()
}

fn schedule_periods() -> Object {
    one_of(Period::SCHEDULE.map(Period::as_str)).build()
}

/// The queue now: its jobs by state.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct QueueStats {
    /// When it was counted.
    at: DateTime<Utc>,
    /// Jobs that wait for their time, the retries too.
    scheduled: i64,
    /// Jobs that wait for a place in their flow.
    waiting: i64,
    /// Jobs ready for a worker.
    enqueued: i64,
    processing: i64,
    /// How long the oldest job ready for a worker has waited, 0 when none; `waiting` is no lag.
    lag_seconds: f64,
    /// Instances not stopped.
    instances: i64,
}

/// The finished jobs of a slot or of a period, by the time they finished.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct JobCounts {
    completed: i64,
    failed: i64,
    cancelled: i64,
    /// Attempts that failed and were tried again.
    retried: i64,
    /// Jobs a stopping instance gave back.
    released: i64,
    /// Of the last attempt; null when no job has a duration.
    #[schema(required = true)]
    duration_avg_seconds: Option<f64>,
    #[schema(required = true)]
    duration_max_seconds: Option<f64>,
}

impl From<&Totals> for JobCounts {
    fn from(totals: &Totals) -> Self {
        // every field: a new one must be added here or ignored by name
        let &Totals {
            completed,
            failed,
            cancelled,
            retried,
            released,
            manual: _,
            dur_sum: _,
            dur_count: _,
            dur_max: _,
        } = totals;
        JobCounts {
            completed,
            failed,
            cancelled,
            retried,
            released,
            duration_avg_seconds: totals.avg_seconds(),
            duration_max_seconds: totals.max_seconds(),
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct JobSlot {
    /// The start of the slot.
    at: DateTime<Utc>,
    #[serde(flatten)]
    counts: JobCounts,
}

/// The finished jobs of a period.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct JobStats {
    #[schema(inline)]
    period: Period,
    since: DateTime<Utc>,
    /// The end of the last slot: of the latest period, after now.
    until: DateTime<Utc>,
    step_seconds: i64,
    /// A slot that ends after this may still grow: `since` when no minute is closed yet.
    closed_until: DateTime<Utc>,
    totals: JobCounts,
    /// The empty ones too.
    slots: Vec<JobSlot>,
}

/// The finished runs of a slot or of a period, by the time they were due.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct RunCounts {
    completed: i64,
    failed: i64,
    cancelled: i64,
    /// Runs now, whatever their outcome; not in the counts above.
    manual: i64,
    /// Runs that needed a retry, not the retries.
    retried: i64,
    /// Of the last attempt; null when no run has a duration.
    #[schema(required = true)]
    duration_avg_seconds: Option<f64>,
    #[schema(required = true)]
    duration_max_seconds: Option<f64>,
}

impl From<&Totals> for RunCounts {
    fn from(totals: &Totals) -> Self {
        // every field: a new one must be added here or ignored by name
        let &Totals {
            completed,
            failed,
            cancelled,
            manual,
            retried,
            released: _,
            dur_sum: _,
            dur_count: _,
            dur_max: _,
        } = totals;
        RunCounts {
            completed,
            failed,
            cancelled,
            manual,
            retried,
            duration_avg_seconds: totals.avg_seconds(),
            duration_max_seconds: totals.max_seconds(),
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct RunSlot {
    /// The start of the slot.
    at: DateTime<Utc>,
    #[serde(flatten)]
    counts: RunCounts,
}

/// The finished runs of a schedule in a period.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct ScheduleStats {
    #[schema(schema_with = schedule_periods)]
    period: Period,
    since: DateTime<Utc>,
    /// The end of the last slot: of the latest period, after now.
    until: DateTime<Utc>,
    step_seconds: i64,
    totals: RunCounts,
    /// The empty ones too.
    slots: Vec<RunSlot>,
}

/// The first 20 jobs of a period.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct TopJobs {
    #[schema(inline)]
    by: TopBy,
    #[schema(schema_with = top_periods)]
    period: Period,
    since: DateTime<Utc>,
    /// The end of the last slot: of the latest period, after now.
    until: DateTime<Utc>,
    #[schema(max_items = 20)]
    data: Vec<TopJob>,
}

/// A schedule whose last finished run failed.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct FailingSchedule {
    schedule_id: String,
    /// The run that failed.
    job_id: i64,
    failed_at: DateTime<Utc>,
}

/// The schedules whose last finished run failed.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct FailingSchedules {
    #[schema(max_items = 50)]
    data: Vec<FailingSchedule>,
}

/// Get the statistics of the queue now.
///
/// Cached for a second.
#[utoipa::path(
    get,
    path = "/api/v1/stats/queue",
    operation_id = "get_queue_stats",
    tag = "stats",
    responses(
        (status = 200, description = "The counts", body = QueueStats),
        (status = 503, description = "The database failed or was too slow: retry after `Retry-After`", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn queue(State(state): State<Arc<AppState>>) -> Result<Json<QueueStats>, Problem> {
    let now = state.stats.queue(&state.pool).await?;
    let stats::QueueStats {
        scheduled,
        waiting,
        enqueued,
        processing,
        lag,
    } = now.queue;
    Ok(Json(QueueStats {
        at: now.at,
        scheduled,
        waiting,
        enqueued,
        processing,
        lag_seconds: lag,
        instances: now.recent.instances,
    }))
}

/// Get the statistics of the finished jobs over a period.
///
/// The jobs of the whole queue by slots: of `1h` a minute, `6h` 5 minutes, `24h` an hour, `7d`
/// 6 hours, `30d` a day. Cached for a second.
#[utoipa::path(
    get,
    path = "/api/v1/stats/jobs",
    operation_id = "get_job_stats",
    tag = "stats",
    params(JobsPeriod),
    responses(
        (status = 200, description = "The jobs of the period", body = JobStats),
        (status = 400, description = "Invalid parameters", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The database failed or was too slow: retry after `Retry-After`", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn jobs(
    State(state): State<Arc<AppState>>,
    Query(JobsPeriod { period, at: since }): Query<JobsPeriod>,
) -> Result<Json<JobStats>, Problem> {
    let jobs = state.stats.jobs(&state.pool, period, since).await?;
    let Slots { slots, totals } = &jobs.slots;
    Ok(Json(JobStats {
        period,
        since,
        until: period.until(since),
        step_seconds: period.slots().0.num_seconds(),
        closed_until: jobs.closed_until,
        totals: totals.into(),
        slots: slots
            .iter()
            .map(|(at, counts)| JobSlot {
                at: *at,
                counts: counts.into(),
            })
            .collect(),
    }))
}

/// List the jobs of a period by duration or attempts.
///
/// Up to 20 jobs, each once by its best run. Only of the closed minutes: the latest ones come a
/// little later. Cached for 15 seconds.
#[utoipa::path(
    get,
    path = "/api/v1/stats/top-jobs",
    operation_id = "list_top_jobs",
    tag = "stats",
    params(TopPeriod),
    responses(
        (status = 200, description = "The jobs, best first", body = TopJobs),
        (status = 400, description = "Invalid parameters", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The database failed or was too slow: retry after `Retry-After`", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn top_jobs(
    State(state): State<Arc<AppState>>,
    Query(TopPeriod {
        by,
        period,
        at: since,
    }): Query<TopPeriod>,
) -> Result<Json<TopJobs>, Problem> {
    let jobs = state.stats.top_jobs(&state.pool, by, period, since).await?;
    Ok(Json(TopJobs {
        by,
        period,
        since,
        until: period.until(since),
        data: jobs.to_vec(),
    }))
}

/// List the failing schedules.
///
/// Up to 50 active schedules whose last finished run failed, the latest failure first. It looks at
/// the last 10 runs of each and skips the cancelled ones. Cached for 15 seconds.
#[utoipa::path(
    get,
    path = "/api/v1/stats/failing-schedules",
    operation_id = "list_failing_schedules",
    tag = "stats",
    responses(
        (status = 200, description = "The failing schedules", body = FailingSchedules),
        (status = 503, description = "The database failed or was too slow: retry after `Retry-After`", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn failing_schedules(
    State(state): State<Arc<AppState>>,
) -> Result<Json<FailingSchedules>, Problem> {
    let schedules = state.stats.failing_schedules(&state.pool).await?;
    let data = schedules
        .iter()
        .map(
            |FailedSchedule {
                 schedule_id,
                 id,
                 at,
             }| FailingSchedule {
                schedule_id: schedule_id.clone(),
                job_id: *id,
                failed_at: *at,
            },
        )
        .collect();
    Ok(Json(FailingSchedules { data }))
}

/// Get the statistics of a schedule over a period.
///
/// Its finished runs by slots, of `1h` a minute, `6h` 5 minutes, `24h` an hour, `7d` 6 hours: only
/// the ones that the retention has not deleted. Cached for a second.
#[utoipa::path(
    get,
    path = "/api/v1/schedules/{id}/stats",
    operation_id = "get_schedule_stats",
    tag = "schedules",
    params(("id" = String, Path, description = "The id of the schedule"), RunsPeriod),
    responses(
        (status = 200, description = "The runs of the period", body = ScheduleStats),
        (status = 400, description = "Invalid parameters", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such schedule", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The database failed or was too slow: retry after `Retry-After`", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn schedule(
    State(state): State<Arc<AppState>>,
    Path(schedule_id): Path<String>,
    Query(RunsPeriod { period, at: since }): Query<RunsPeriod>,
) -> Result<Json<ScheduleStats>, Problem> {
    let runs = state
        .stats
        .schedule(&state.pool, &schedule_id, period, since)
        .await?;
    let Slots { slots, totals } = (*runs)
        .as_ref()
        .ok_or(Error::ScheduleNotFound(schedule_id))?;
    Ok(Json(ScheduleStats {
        period,
        since,
        until: period.until(since),
        step_seconds: period.slots().0.num_seconds(),
        totals: totals.into(),
        slots: slots
            .iter()
            .map(|(at, counts)| RunSlot {
                at: *at,
                counts: counts.into(),
            })
            .collect(),
    }))
}
