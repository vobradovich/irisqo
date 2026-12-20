use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use sqlx::PgConnection;

use crate::db::{
    pool::{self, Operation},
    setup,
};
use crate::models::{AppState, Error, Role};
use crate::otel::prometheus;

/// `/live`, `/ready` and `/metrics`: every instance serves them, whatever its roles.
pub fn probes(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/live", get(live))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics))
        .with_state(state)
}

/// `/`, for an instance that serves the API or the UI.
pub fn root_route(state: Arc<AppState>) -> Router {
    Router::new().route("/", get(root)).with_state(state)
}

/// A browser goes to the UI (when this instance has it); curl and the like get a hint on the API.
async fn root(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let browser = state.options.roles.contains(Role::Ui)
        && headers
            .get(header::ACCEPT)
            .and_then(|accept| accept.to_str().ok())
            .is_some_and(|accept| accept.contains("text/html"));
    if browser {
        Redirect::to("/ui/jobs").into_response()
    } else {
        (
            StatusCode::OK,
            "Use /to/* to queue a request, /ui for the UI.",
        )
            .into_response()
    }
}

async fn live() -> impl IntoResponse {
    StatusCode::OK
}

/// A 404 unless `prometheus` is in `OTEL_METRICS_EXPORTER`.
async fn metrics() -> Response {
    let Some(registry) = prometheus::registry() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match prometheus::render(registry) {
        Ok(text) => ([(header::CONTENT_TYPE, prometheus::CONTENT_TYPE)], text).into_response(),
        Err(err) => {
            tracing::error!("/metrics error {:?}", err);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Shorter than the pools' 10 s `acquire_timeout`.
const READY_TIMEOUT: Duration = Duration::from_secs(2);

/// 200 when both pools reach a writable server with the current schema, else 503.
async fn ready(State(state): State<Arc<AppState>>) -> StatusCode {
    let http = pool::bounded(&state.pool, READY_TIMEOUT, check);
    let services = state
        .service_pool
        .run_within(Operation::Ready, READY_TIMEOUT, check);
    // not `try_join!`: the first error would drop the other check, and it would not be timed
    let (http, services) = tokio::join!(http, services);
    match http.and(services) {
        Ok(_) => StatusCode::OK,
        Err(err) => {
            tracing::warn!("/ready: not ready: {err}");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

async fn check(conn: &mut PgConnection) -> Result<(), Error> {
    setup::refuse_read_only(conn).await?;
    Ok(setup::require_schema(conn).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // the unit tests never install the reader
    #[tokio::test]
    async fn metrics_is_not_found_without_the_prometheus_exporter() {
        assert_eq!(metrics().await.status(), StatusCode::NOT_FOUND);
    }
}
