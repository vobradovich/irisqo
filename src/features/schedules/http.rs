use super::ScheduleRow;
use crate::handlers::{
    extract::{Path, Query},
    http::{Created, create_job, job_headers, parse_body},
    job_request::JobRequest,
};
use crate::models::{Error, JobCreateRow, Problem};
use crate::{
    models::AppState,
    models::{CursorPage, NamePaging},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use std::sync::Arc;

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/schedules/{id}",
            get(get_by_id)
                .put(upsert)
                .delete(delete)
                .layer(DefaultBodyLimit::max(state.options.max_body_size)),
        )
        .route("/schedules/{id}/pause", post(pause))
        .route("/schedules/{id}/resume", post(resume))
        .route("/schedules/{id}/run", post(run))
        .route("/schedules", get(get_all))
        .with_state(state)
}

/// Creates or updates a schedule: an unchanged declaration changes nothing, a changed one keeps
/// the pause. The same as `POST /api/v1/jobs` with the id as `key` (docs/json-v1.md).
#[utoipa::path(
    put,
    path = "/api/v1/schedules/{id}",
    operation_id = "put_schedule",
    tag = "schedules",
    params(("id" = String, Path, description = "The id of the schedule")),
    request_body = JobRequest,
    responses(
        (status = 201, description = "The first run of a new schedule", body = JobCreateRow),
        (status = 200, description = "The new run, or the last one when none was created", body = JobCreateRow),
        (status = 400, description = "Invalid fields (RFC 9457 problem with `errors`)", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn upsert(
    State(state): State<Arc<AppState>>,
    Path(schedule_id): Path<String>,
    body: Bytes,
) -> Result<impl IntoResponse, Problem> {
    let mut request = parse_body::<JobRequest>(&body, "schedule")?;
    if request.cron.is_none() && request.interval.is_none() {
        Err(Error::invalid("cron", "cron or interval is required"))?;
    }
    // the key is the id of the path, and its error is the error of "id"
    request.key = Some(schedule_id.clone());
    let job = request
        .validate(&state.options.worker, &state.targets, Utc::now())
        .map_err(|mut errors| {
            for e in errors.iter_mut().filter(|e| e.parameter == "key") {
                e.parameter = "id".into();
            }
            Error::InvalidParams(errors)
        })?;
    let (run, stored) = create_job(&state, job).await?;
    let mut headers = job_headers(&run);
    // the schedule is what was declared
    if let Ok(location) = HeaderValue::from_str(&format!(
        "/api/v1/schedules/{}",
        super::path_segment(&schedule_id)
    )) {
        headers.insert("location", location);
    }
    Ok((stored.status(), headers, Json(run)))
}

/// A page of the schedules, by id; the cursor is an id.
#[utoipa::path(
    get,
    path = "/api/v1/schedules",
    operation_id = "list_schedules",
    tag = "schedules",
    params(NamePaging),
    responses(
        (status = 200, description = "A page of schedules", body = CursorPage<ScheduleRow>),
        (status = 400, description = "Invalid parameters", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_all(
    State(state): State<Arc<AppState>>,
    Query(paging): Query<NamePaging>,
) -> Result<impl IntoResponse, Problem> {
    let rows = super::db::get_all(
        &state.pool,
        paging.cursor.as_deref(),
        paging.limit.with_next(),
    )
    .await?;
    Ok(Json(paging.page(rows)))
}

/// A schedule with its rule and the run that is next.
#[utoipa::path(
    get,
    path = "/api/v1/schedules/{id}",
    operation_id = "get_schedule",
    tag = "schedules",
    params(("id" = String, Path, description = "The id of the schedule")),
    responses(
        (status = 200, description = "The schedule", body = ScheduleRow),
        (status = 404, description = "No such schedule", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_by_id(
    State(state): State<Arc<AppState>>,
    Path(schedule_id): Path<String>,
) -> Result<Response, Problem> {
    let schedule = super::db::get_by_id(&state.pool, &schedule_id)
        .await?
        .ok_or(Error::ScheduleNotFound(schedule_id))?;
    Ok(Json(schedule).into_response())
}

/// Pauses the schedule and cancels its pending run; a running job and its retries finish.
#[utoipa::path(
    post,
    path = "/api/v1/schedules/{id}/pause",
    operation_id = "pause_schedule",
    tag = "schedules",
    params(("id" = String, Path, description = "The id of the schedule")),
    responses(
        (status = 204, description = "Paused"),
        (status = 404, description = "No such schedule", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn pause(
    State(state): State<Arc<AppState>>,
    Path(schedule_id): Path<String>,
) -> Result<StatusCode, Problem> {
    let found = super::db::pause(&state.pool, &schedule_id, &state.instance_id).await?;
    found_status(found, schedule_id)
}

fn found_status(found: bool, schedule_id: String) -> Result<StatusCode, Problem> {
    if found {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error::ScheduleNotFound(schedule_id).into())
    }
}

/// Resumes a paused or stopped schedule; a finished one stays finished.
#[utoipa::path(
    post,
    path = "/api/v1/schedules/{id}/resume",
    operation_id = "resume_schedule",
    tag = "schedules",
    params(("id" = String, Path, description = "The id of the schedule")),
    responses(
        (status = 204, description = "Resumed"),
        (status = 404, description = "No such schedule", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn resume(
    State(state): State<Arc<AppState>>,
    Path(schedule_id): Path<String>,
) -> Result<StatusCode, Problem> {
    let found = super::db::resume(
        &state.pool,
        &schedule_id,
        chrono::Utc::now(),
        &state.instance_id,
    )
    .await?;
    found_status(found, schedule_id)
}

/// Runs the schedule now as a new job, also when paused or finished. The next run keeps its time.
#[utoipa::path(
    post,
    path = "/api/v1/schedules/{id}/run",
    operation_id = "run_schedule",
    tag = "schedules",
    params(("id" = String, Path, description = "The id of the schedule")),
    responses(
        (status = 201, description = "The run, queued", body = JobCreateRow),
        (status = 404, description = "No such schedule", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn run(
    State(state): State<Arc<AppState>>,
    Path(schedule_id): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    let run = run_now(&state, &schedule_id)
        .await?
        .ok_or(Error::ScheduleNotFound(schedule_id))?;
    Ok((StatusCode::CREATED, job_headers(&run), Json(run)))
}

/// Runs the schedule now, counted and woken as a new job.
pub(crate) async fn run_now(
    state: &AppState,
    schedule_id: &str,
) -> Result<Option<JobCreateRow>, Error> {
    let Some(super::db::RunNow { run, flow_key }) =
        super::db::run_now(&state.pool, schedule_id, &state.instance_id).await?
    else {
        return Ok(None);
    };
    Created::Immediate { flow_key }.notify(state);
    Ok(Some(run))
}

/// Deletes the schedule with its pending run (the runs that are done stay); `204` also when there is
/// no such schedule.
#[utoipa::path(
    delete,
    path = "/api/v1/schedules/{id}",
    operation_id = "delete_schedule",
    tag = "schedules",
    params(("id" = String, Path, description = "The id of the schedule")),
    responses(
        (status = 204, description = "Deleted"),
    )
)]
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Path(schedule_id): Path<String>,
) -> Result<StatusCode, Problem> {
    super::db::delete(&state.pool, &schedule_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
