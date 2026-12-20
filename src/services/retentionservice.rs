use std::{sync::Arc, time::Duration};

use tokio::{
    select,
    time::{self, Instant},
};
use tracing::{debug, error, info};

use opentelemetry::KeyValue;

use crate::{
    db::{
        self,
        pool::Operation,
        retention::{Cursor, Purged},
    },
    models::{AppState, CallbackType, Error},
    otel::metrics::metrics,
};

const RETENTION_INTERVAL: Duration = Duration::from_secs(60);
const PURGE_BATCH: i32 = 1000;
/// Per class and run: a backlog is caught up over the next runs and does not hold back the others.
const CLASS_BUDGET: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct RetentionService {
    app_state: Arc<AppState>,
    cursors: Cursors,
}

/// Where the purge of each class stopped when its time was up; `None`: it starts at the oldest.
#[derive(Debug, Default)]
struct Cursors {
    completed: Option<Cursor>,
    cancelled: Option<Cursor>,
    failed: Option<Cursor>,
    batches: Option<Cursor>,
}

impl RetentionService {
    pub fn new(app_state: Arc<AppState>) -> Self {
        Self {
            app_state,
            cursors: Cursors::default(),
        }
    }

    pub async fn run(&mut self) {
        let state = Arc::clone(&self.app_state);
        let instance_id = &state.instance_id;
        let retention = &state.options.retention;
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
                () = state.shutdown_token.cancelled() => break,
                _ = interval.tick() => {},
            );
            self.purge().await;
        }
        info!({ instance_id }, "stop");
    }

    /// Deletes what is older than the retention period of its class; `None` keeps the class.
    pub async fn purge(&mut self) {
        let state = &self.app_state;
        let instance_id = &state.instance_id;
        let pool = &state.service_pool;
        let retention = &state.options.retention;
        let cursors = &mut self.cursors;
        let mut counts = Vec::new();
        for (end, period, cursor) in [
            (
                CallbackType::Completed,
                retention.jobs,
                &mut cursors.completed,
            ),
            (
                CallbackType::Cancelled,
                retention.jobs,
                &mut cursors.cancelled,
            ),
            (CallbackType::Failed, retention.failed, &mut cursors.failed),
        ] {
            if let Some(period) = period {
                let count = walk(state, "purge_processed", cursor, |after| {
                    pool.run(Operation::PurgeJobs, async move |conn| {
                        db::retention::purge_processed(conn, end, period, after, PURGE_BATCH).await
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
        // a batch goes after its jobs, so none is due before the shorter of the periods
        if let Some(period) = [retention.jobs, retention.failed]
            .into_iter()
            .flatten()
            .min()
        {
            let count = walk(state, "purge_batches", &mut cursors.batches, |after| {
                pool.run(Operation::PurgeBatches, async move |conn| {
                    db::retention::purge_batches(conn, period, after, PURGE_BATCH).await
                })
            })
            .await;
            counts.push(("batches", count));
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

/// Repeats `purge` from the cursor on, to the last row or for up to [`CLASS_BUDGET`]; how many
/// rows it deleted. A page that deletes nothing (jobs of open batches) does not stop it.
async fn walk<Fut>(
    state: &AppState,
    what: &str,
    cursor: &mut Option<Cursor>,
    purge: impl Fn(Option<Cursor>) -> Fut,
) -> u64
where
    Fut: Future<Output = Result<Purged, Error>>,
{
    let instance_id = &state.instance_id;
    let deadline = Instant::now() + CLASS_BUDGET;
    let mut deleted = 0;
    while !state.shutdown_token.is_cancelled() {
        let Ok(page) = purge(*cursor)
            .await
            .inspect_err(|err| error!({ instance_id }, "{what} error {:?}", err))
        else {
            break;
        };
        deleted += page.deleted;
        // after the last row the next walk starts at the oldest again
        *cursor = page.cursor().filter(|_| page.seen >= PURGE_BATCH as u64);
        if cursor.is_none() || Instant::now() >= deadline {
            break;
        }
    }
    deleted
}
