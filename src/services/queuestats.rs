use std::{num::NonZeroU16, time::Duration};

use opentelemetry::KeyValue;
use tokio::{select, time};
use tracing::{debug, error, info};

use crate::{db, models::AppState, otel::metrics::metrics, services::drain_batches};

/// `count(*)` over the queue tables: often enough for a dashboard, rare enough for the db; a
/// bucket of the statistics is closed soon after its margin.
const STATS_INTERVAL: Duration = Duration::from_secs(15);

/// How long a tick goes on starting buckets: a catch-up after a pause leaves the database idle
/// most of the time. The first always runs, however slow.
const CLOSE_BUDGET: Duration = Duration::from_secs(1);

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
        close_buckets(app_state, CLOSE_BUDGET).await;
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

/// Closes the buckets of the statistics that are due, one after the other, each in its own
/// transaction, until none is left, another instance closes them, or `budget` is spent.
pub async fn close_buckets(app_state: &AppState, budget: Duration) {
    let instance_id = &app_state.instance_id;
    let total = drain_batches(app_state, "stats", NonZeroU16::MIN, budget, || async move {
        app_state
            .service_pool
            .run(async |conn| db::stats::close_bucket(conn).await)
            .await
            .map(u64::from)
    })
    .await;
    if total > 0 {
        debug!({ instance_id, total }, "closed stats buckets");
    }
}
