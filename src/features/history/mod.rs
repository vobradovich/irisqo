use crate::handlers::extract::{Path, Query};
use crate::models::Problem;
use crate::models::{AppState, Error};
use axum::{Json, Router, extract::State, response::IntoResponse, routing::get};
use sqlx::{Pool, Postgres};
use std::sync::Arc;

pub use jobhistory::{HistoryKind, JobHistoryRow};

use crate::models::{CursorPage, FromQuery, PageSize, Params};

mod jobhistory;

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/jobs/{id}/history", get(get_history_by_id))
        .with_state(state)
}

/// The page of the history of a job.
#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct HistoryPaging {
    /// The `next_cursor` of the previous page.
    #[param(minimum = 1)]
    cursor: Option<i64>,
    /// The size of a page: 100 when absent, 1000 at most.
    #[param(value_type = i32, minimum = 1, maximum = 1000, required = false)]
    limit: PageSize<1000, 100>,
}

impl FromQuery for HistoryPaging {
    fn from_query(p: &mut Params<'_>) -> Self {
        HistoryPaging {
            cursor: p.number("cursor", 1..=i64::MAX),
            limit: PageSize::read(p),
        }
    }
}

/// The steps of a job, oldest first: scheduled, enqueued, claimed, completed...
#[utoipa::path(
    get,
    path = "/api/v1/jobs/{id}/history",
    operation_id = "get_job_history",
    tag = "jobs",
    params(("id" = i64, Path, description = "The id of the job"), HistoryPaging),
    responses(
        (status = 200, description = "A page of the history", body = CursorPage<JobHistoryRow>),
        (status = 400, description = "Invalid parameters", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_history_by_id(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(paging): Query<HistoryPaging>,
) -> Result<impl IntoResponse, Problem> {
    let limit = paging.limit;
    let rows = get_by_id(&state.pool, id, paging.cursor, limit.with_next()).await?;
    Ok(Json(CursorPage::new(limit, paging.cursor, rows)))
}

pub async fn get_by_id(
    pool: &Pool<Postgres>,
    job_id: i64,
    after: Option<i64>,
    limit: i32,
) -> Result<Vec<JobHistoryRow>, Error> {
    const SQL: &str = "SELECT seq, id, attempt, coalesce(instance_id, '')::text AS instance_id, kind, at, message FROM history WHERE id = $1 AND seq > coalesce($2, 0) ORDER BY seq LIMIT $3";
    let history = sqlx::query_as::<_, JobHistoryRow>(SQL)
        .bind(job_id)
        .bind(after)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(history)
}
