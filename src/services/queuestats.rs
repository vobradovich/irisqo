use std::time::Duration;

use opentelemetry::KeyValue;
use tokio::{select, time};
use tracing::{debug, error, info};

use crate::{db, models::AppState, otel::metrics::metrics};

/// `count(*)` over the queue tables: often enough for a dashboard, rare enough for the db. A
/// bucket of the statistics a tick: soon after its margin, a catch-up 4 times faster than time.
const STATS_INTERVAL: Duration = Duration::from_secs(15);

/// Records `irisqo.queue.depth` and `irisqo.queue.lag`, and closes the buckets of the statistics
/// (`stats`, `stats_top`), until shutdown: one connection for both, one after the other.
pub async fn run(app_state: &AppState) {
    let instance_id = &app_state.instance_id;
    info!({ instance_id }, "start");
    let mut interval = time::interval(STATS_INTERVAL);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        select!(
            biased;
            () = app_state.shutdown_token.cancelled() => break,
            _ = interval.tick() => {},
        );
        record(app_state).await;
        close_bucket(app_state).await;
    }
    info!({ instance_id }, "stop");
}

pub async fn record(app_state: &AppState) {
    let stats = app_state
        .service_pool
        .run(async |conn| db::stats::queue_stats(conn).await);
    let Ok(stats) = stats.await.inspect_err(|err| {
        error!(
            { instance_id = app_state.instance_id },
            "queue_stats error {:?}", err
        )
    }) else {
        return;
    };
    let metrics = metrics();
    for (state, count) in [
        ("scheduled", stats.scheduled),
        ("waiting", stats.waiting),
        ("enqueued", stats.enqueued),
        ("processing", stats.processing),
    ] {
        metrics.queue_depth.record(
            u64::try_from(count).unwrap_or_default(),
            &[KeyValue::new("state", state)],
        );
    }
    metrics.queue_lag.record(stats.lag, &[]);
}

/// Closes the next bucket of the statistics, if one is due and no other instance does it.
pub async fn close_bucket(app_state: &AppState) {
    let instance_id = &app_state.instance_id;
    let closed = app_state
        .service_pool
        .run(async |conn| db::stats::close_bucket(conn).await)
        .await;
    match closed {
        Ok(None) => {}
        Ok(Some(bucket)) => debug!({ instance_id, %bucket }, "stats bucket closed"),
        Err(err) => error!({ instance_id }, "stats error {:?}", err),
    }
}
