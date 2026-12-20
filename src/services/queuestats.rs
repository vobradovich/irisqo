use std::{num::NonZeroU16, time::Duration};

use tokio::{select, time};
use tracing::{debug, error, info};

use crate::{
    db::{self, pool::Operation},
    models::AppState,
    otel::metrics::{Metrics, metrics},
    services::drain_batches,
};

/// `count(*)` over the queue tables: often enough for a dashboard, rare enough for the db; a
/// bucket of the statistics is closed soon after its margin.
const STATS_INTERVAL: Duration = Duration::from_secs(15);

/// How long a tick goes on starting buckets: a catch-up after a pause leaves the database idle
/// most of the time. The first always runs, however slow.
const CLOSE_BUDGET: Duration = Duration::from_secs(1);

/// Records `irisqo.queue.depth`, `irisqo.queue.lag` and `irisqo.queue.wait`, and closes the buckets of the statistics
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
        record(app_state, metrics()).await;
        close_buckets(app_state, CLOSE_BUDGET).await;
    }
    info!({ instance_id }, "stop");
}

/// Counts the queue for the gauges of `metrics`; after an error they export nothing.
pub async fn record(app_state: &AppState, metrics: &Metrics) {
    let counted = app_state
        .service_pool
        .run(Operation::CountQueue, async |conn| {
            let stats = db::stats::queue_stats(&mut *conn).await?;
            Ok((stats, db::stats::queue_waits(conn).await?))
        });
    let counted = counted
        .await
        .inspect_err(|err| {
            error!(
                { instance_id = app_state.instance_id },
                "queue_stats error {:?}", err
            )
        })
        .ok();
    metrics.queue.set(counted);
    if let Some((stats, waits)) = counted {
        info!(
            {
                instance_id = app_state.instance_id,
                scheduled = stats.scheduled,
                waiting = stats.waiting,
                enqueued = stats.enqueued,
                processing = stats.processing,
                lag = stats.lag,
                wait = waits.active,
                wait_paused = waits.paused,
            },
            "queue"
        );
    }
}

/// Closes the buckets of the statistics that are due, one after the other, each in its own
/// transaction, until none is left, another instance closes them, or `budget` is spent.
pub async fn close_buckets(app_state: &AppState, budget: Duration) {
    let instance_id = &app_state.instance_id;
    let total = drain_batches(app_state, "stats", NonZeroU16::MIN, budget, || async move {
        app_state
            .service_pool
            .run(Operation::CloseStats, async |conn| {
                db::stats::close_bucket(conn).await
            })
            .await
            .map(u64::from)
    })
    .await;
    if total > 0 {
        debug!({ instance_id, total }, "closed stats buckets");
    }
}
