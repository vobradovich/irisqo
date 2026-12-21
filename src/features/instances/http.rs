use super::{InstanceCursor, InstanceFilter, InstanceRow};
use crate::handlers::extract::Query;
use crate::models::AppState;
use crate::models::Problem;
use crate::models::{CursorPage, FromQuery, PageSize, Params};
use axum::Json;
use axum::{Router, extract::State, response::IntoResponse, routing::get};
use std::sync::Arc;
use utoipa::openapi::{Object, ObjectBuilder, Type};

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/instances", get(get_all))
        .with_state(state)
}

/// The parameter `status`: utoipa makes an `allOf` of an inline enum with a default.
fn status() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some(InstanceFilter::ALL.map(InstanceFilter::as_str)))
        .default(Some(InstanceFilter::All.as_str().into()))
        .description(Some("`live`: the `running` and the `stale` ones."))
        .build()
}

#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct InstancesFilter {
    #[param(schema_with = status, required = false)]
    status: InstanceFilter,
    /// The `next_cursor` of the previous page.
    #[param(value_type = Option<String>)]
    cursor: Option<InstanceCursor>,
    /// The size of a page: 100 when absent, 1000 at most.
    #[param(value_type = i32, minimum = 1, maximum = 1000, required = false)]
    limit: PageSize<1000, 100>,
}

impl FromQuery for InstancesFilter {
    fn from_query(p: &mut Params<'_>) -> Self {
        InstancesFilter {
            status: p
                .one_of("status", &InstanceFilter::ALL, InstanceFilter::as_str)
                .unwrap_or(InstanceFilter::All),
            cursor: p.parse("cursor", InstanceCursor::RULE, InstanceCursor::parse),
            limit: PageSize::read(p),
        }
    }
}

/// List the instances.
///
/// The last started first.
#[utoipa::path(
    get,
    path = "/api/v1/instances",
    operation_id = "list_instances",
    tag = "instances",
    params(InstancesFilter),
    responses(
        (status = 200, description = "A page of instances", body = CursorPage<InstanceRow>),
        (status = 400, description = "Invalid parameters", body = Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_all(
    State(state): State<Arc<AppState>>,
    Query(filter): Query<InstancesFilter>,
) -> Result<impl IntoResponse, Problem> {
    let rows = super::list(
        &state.pool,
        filter.status,
        filter.cursor.as_ref(),
        filter.limit.with_next(),
    )
    .await?;
    let cursor = filter.cursor.map(|cursor| cursor.to_string());
    Ok(Json(CursorPage::new(filter.limit, cursor, rows)))
}
