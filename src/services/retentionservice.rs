use std::{num::NonZeroU16, sync::Arc, time::Duration};

use tokio::{select, time};
use tracing::{debug, error, info};

use opentelemetry::KeyValue;

use crate::{
    db::{self, pool::Operation},
    models::{AppState, CallbackType},
    otel::metrics::metrics,
    services::drain_batches,
};

const RETENTION_INTERVAL: Duration = Duration::from_secs(60);
const PURGE_BATCH: NonZeroU16 = NonZeroU16::new(1000).unwrap();
/// Per class and run: a backlog is caught up over the next runs and does not hold back the others.
const CLASS_BUDGET: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct RetentionService {
    app_state: Arc<AppState>,
}

impl RetentionService {
    pub fn new(app_state: Arc<AppState>) -> Self {
        Self { app_state }
    }

    pub async fn run(&self) {
        let instance_id = &self.app_state.instance_id;
        let retention = &self.app_state.options.retention;
        if !retention.retains() {
            info!({ instance_id }, "disabled");
            return;
        }
        info!(
            {
                instance_id,
                jobs_secs = retention.jobs.map(|d| d.as_secs()),
                failed_secs = retention.failed.map(|d| d.as_secs()),
            },
            "start"
        );
        let mut interval = time::interval(RETENTION_INTERVAL);
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            select!(
                biased;
                () = self.app_state.shutdown_token.cancelled() => break,
                _ = interval.tick() => {},
            );
            self.purge().await;
        }
        info!({ instance_id }, "stop");
    }

    /// Deletes what is older than the retention period of its class; `None` keeps the class.
    pub async fn purge(&self) {
        let state = &self.app_state;
        let instance_id = &state.instance_id;
        let pool = &state.service_pool;
        let retention = &state.options.retention;
        let batch = i32::from(PURGE_BATCH.get());
        let mut counts = Vec::new();
        for (end, period) in [
            (CallbackType::Completed, retention.jobs),
            (CallbackType::Cancelled, retention.jobs),
            (CallbackType::Failed, retention.failed),
        ] {
            if let Some(period) = period {
                let count =
                    drain_batches(state, "purge_processed", PURGE_BATCH, CLASS_BUDGET, || {
                        pool.run(Operation::PurgeJobs, async move |conn| {
                            db::retention::purge_processed(conn, end, period, batch).await
                        })
                    })
                    .await;
                counts.push((end.status(), count));
            }
        }
        let jobs: u64 = counts.iter().map(|&(_, count)| count).sum();
        // schedules lose their last jobs only when jobs are purged
        if jobs > 0 {
            let count = pool
                .run(Operation::PurgeSchedules, async |conn| {
                    db::retention::purge_schedules(conn).await
                })
                .await
                .inspect_err(|err| error!({ instance_id }, "purge_schedules error {:?}", err))
                .unwrap_or_default();
            counts.push(("schedules", count));
        }
        if let Some(period) = retention.jobs {
            let count = pool
                .run(Operation::PurgeInstances, async |conn| {
                    db::retention::purge_instances(conn, period).await
                })
                .await
                .inspect_err(|err| error!({ instance_id }, "purge_instances error {:?}", err))
                .unwrap_or_default();
            counts.push(("instances", count));
        }
        let deleted = &metrics().retention_deleted;
        counts.retain(|&(_, count)| count > 0);
        for &(kind, count) in &counts {
            deleted.add(count, &[KeyValue::new("retention.kind", kind)]);
        }
        if !counts.is_empty() {
            debug!({ instance_id, ?counts }, "purged");
        }
    }
}
