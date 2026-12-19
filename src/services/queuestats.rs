use std::{num::NonZeroU16, time::Duration};

use tokio::{select, time};
use tracing::{debug, error, info};

use crate::{
    db,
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
    let counted = app_state.service_pool.run(async |conn| {
        let stats = db::stats::queue_stats(&mut *conn).await?;
        Ok((stats, db::stats::queue_waits(conn).await?))
    });
    let Ok((stats, waits)) = counted.await.inspect_err(|err| {
        error!(
            { instance_id = app_state.instance_id },
            "queue_stats error {:?}", err
        )
    }) else {
        metrics.queue.set(None);
        return;
    };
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
    metrics.queue.set(Some((stats, waits)));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::stats::{QueueStats, QueueWaits},
        otel::prometheus,
    };
    use ::prometheus::Registry;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::SdkMeterProvider;

    /// On a meter of its own: the global gauges are shared by the tests of the process.
    #[test]
    fn every_number_of_the_queue_goes_to_its_own_gauge() {
        let registry = Registry::new();
        let provider = SdkMeterProvider::builder()
            .with_reader(prometheus::reader(&registry).expect("reader"))
            .build();
        let stats = QueueStats {
            scheduled: 1,
            waiting: 2,
            enqueued: 3,
            processing: 4,
            lag: 5.0,
        };
        let waits = QueueWaits {
            active: 6.0,
            paused: 7.0,
        };
        Metrics::new(&provider.meter("test"))
            .queue
            .set(Some((stats, waits)));

        let text = prometheus::render(&registry).expect("text");
        for line in [
            r#"irisqo_queue_depth{state="scheduled",otel_scope_name="test"} 1"#,
            r#"irisqo_queue_depth{state="waiting",otel_scope_name="test"} 2"#,
            r#"irisqo_queue_depth{state="enqueued",otel_scope_name="test"} 3"#,
            r#"irisqo_queue_depth{state="processing",otel_scope_name="test"} 4"#,
            r#"irisqo_queue_lag_seconds{otel_scope_name="test"} 5"#,
            r#"irisqo_queue_wait_seconds{flow_paused="false",otel_scope_name="test"} 6"#,
            r#"irisqo_queue_wait_seconds{flow_paused="true",otel_scope_name="test"} 7"#,
        ] {
            assert!(text.lines().any(|l| l == line), "no {line:?} in\n{text}");
        }
    }
}
