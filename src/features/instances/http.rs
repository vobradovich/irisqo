use super::db::InstanceRow;
use crate::handlers::extract::Query;
use crate::models::AppState;
use crate::models::Problem;
use crate::models::{CursorPage, NamePaging};
use axum::Json;
use axum::{Router, extract::State, response::IntoResponse, routing::get};
use std::sync::Arc;

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/instances", get(get_all))
        .with_state(state)
}

/// A page of the instances, newest id first.
#[utoipa::path(
    get,
    path = "/api/v1/instances",
    operation_id = "list_instances",
    tag = "instances",
    params(NamePaging),
    responses(
        (status = 200, description = "A page of instances", body = CursorPage<InstanceRow>),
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
