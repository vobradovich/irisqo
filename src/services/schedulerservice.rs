use tokio::{select, time};
#[allow(unused_imports)]
use tracing::{debug, error, info, trace, warn};

use crate::{
    db::{self, pool::Operation},
    models::{AppState, INSTANCE_EXPIRE},
    otel::metrics::metrics,
    services::drain_batches,
};
use std::{num::NonZeroU16, sync::Arc};

/// Lock reaper batch: stuck locks are rare, a few per tick is enough.
const REAP_LIMIT: i32 = 1000;

#[derive(Debug)]
pub struct SchedulerService {
    app_state: Arc<AppState>,
}

impl SchedulerService {
    pub fn new(app_state: Arc<AppState>) -> Self {
        Self { app_state }
    }

    pub async fn run(&self) {
        let instance_id = &self.app_state.instance_id;
        info!({ instance_id }, "start");
        // exported as 0 before the first expiry: `increase` does not see a counter that starts at 1
        metrics().locks_expired.add(0, &[]);
        metrics().instances_expired.add(0, &[]);
        let mut interval = time::interval(self.app_state.options.scheduler.poll_interval);
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        while !self.app_state.shutdown_token.is_cancelled() {
            self.tick().await;
            select!(
                biased;
                () = self.app_state.shutdown_token.cancelled() => {}
                _ = interval.tick() => {},
            );
        }
        info!({ instance_id }, "stop");
    }

    /// One pass; every step runs (and logs its error) on its own.
    pub async fn tick(&self) {
        let instance_id = &self.app_state.instance_id;
        let pool = &self.app_state.service_pool;
        trace!({ instance_id }, "tick");
        _ = pool
            .run(Operation::ExpireInstances, async |conn| {
                db::instances::kill_expired(conn, INSTANCE_EXPIRE, instance_id).await
            })
            .await
            .inspect(|&expired| {
                if expired > 0 {
                    metrics().instances_expired.add(expired, &[]);
                    warn!({ instance_id, expired }, "expired instances killed");
                    // their jobs are back in the queue
                    self.app_state.wake_workers();
                }
            })
            .inspect_err(|err| error!({ instance_id }, "kill_expired error {:?}", err));
        _ = pool
            .run(Operation::ExpireLocks, async |conn| {
                db::jobqueue::reap_expired_locks(conn, instance_id, REAP_LIMIT).await
            })
            .await
            .inspect(|&reaped| {
                if reaped > 0 {
                    metrics().locks_expired.add(reaped, &[]);
                    warn!({ instance_id, reaped }, "expired locks released");
                    self.app_state.wake_workers();
                }
            })
            .inspect_err(|err| error!({ instance_id }, "reap_expired_locks error {:?}", err));
        self.enqueue_due().await;
        self.promote_flows_sweep().await;
    }

    /// Repeats `promote_sweep` while it moves jobs, until the next tick.
    async fn promote_flows_sweep(&self) {
        let state = &self.app_state;
        let budget = state.options.scheduler.poll_interval;
        // a pass may find few free flows among busy ones, with more further along the walk
        let total = drain_batches(state, "promote", NonZeroU16::MIN, budget, || async move {
            // each pass commits on its own: its jobs are claimable at once
            state
                .service_pool
                .run(Operation::PromoteSweep, async |conn| {
                    db::jobqueue::promote_sweep(conn, &state.instance_id).await
                })
                .await
                .map(|moved| {
                    if moved > 0 {
                        state.wake_workers();
                    }
                    u64::try_from(moved).unwrap_or_default()
                })
        })
        .await;
        if total > 0 {
            debug!({ instance_id = state.instance_id, total }, "promoted waiting jobs");
        }
    }

    /// Moves the due jobs to the queue, `prefetch` at a time, for up to `poll_interval`: a steady
    /// stream of due jobs leaves the promotion its turn.
    async fn enqueue_due(&self) {
        let state = &self.app_state;
        let limit = NonZeroU16::new(state.options.scheduler.prefetch).unwrap_or(NonZeroU16::MIN);
        let rows = i32::from(limit.get());
        let budget = state.options.scheduler.poll_interval;
        let total = drain_batches(state, "enqueue_scheduled", limit, budget, || async move {
            // each batch is committed on its own: its jobs are claimable before the next one
            state
                .service_pool
                .run(Operation::EnqueueScheduled, async |conn| {
                    db::jobqueue::enqueue_scheduled(conn, &state.instance_id, rows).await
                })
                .await
                .inspect(|&queued| {
                    if queued > 0 {
                        state.wake_workers();
                    }
                })
        })
        .await;
        if total > 0 {
            debug!({ instance_id = state.instance_id, total }, "enqueued scheduled jobs");
        }
    }
}
