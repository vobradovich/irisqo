use std::time::Duration;
use tokio::{select, time::Instant};
#[allow(unused_imports)]
use tracing::{debug, error, info, trace, warn};

use crate::{
    db::{self, pool::Operation},
    models::AppState,
};

/// Calls per pass: a stream of new keys lets the loop back to the retry of the locked flows.
const PASS_BATCHES: usize = 10;

/// The pause before a flow skipped on a lock is tried again: a holder is one promotion or one
/// change of the flow, milliseconds.
const LOCKED_RETRY: Duration = Duration::from_millis(50);

/// Promotes the flows named by [`AppState::wake_promoter`] until shutdown; what it misses (an
/// error) the scheduler's pass takes.
pub async fn run(state: &AppState) {
    let instance_id = &state.instance_id;
    info!({ instance_id }, "start promoter");
    // the holder of the lock may have counted before the place was freed: again once it commits
    let mut locked: Vec<String> = Vec::new();
    let mut retry_at = Instant::now();
    loop {
        // a due retry goes before a notification, which a stream of new keys keeps ready
        select!(
            biased;
            () = state.shutdown_token.cancelled() => break,
            () = tokio::time::sleep_until(retry_at), if !locked.is_empty() => {
                state.wake_promoter(locked.drain(..));
            },
            () = state.promoter_woken() => {},
        );
        let (_, skipped) = promote_pending(state).await;
        if locked.is_empty() && !skipped.is_empty() {
            retry_at = Instant::now() + LOCKED_RETRY;
        }
        locked.extend(skipped);
    }
}

/// Promotes the flows collected so far, a batch at a time, up to [`PASS_BATCHES`] (a key left
/// wakes the promoter again); returns how many jobs moved and the flows skipped as locked elsewhere.
pub async fn promote_pending(state: &AppState) -> (i32, Vec<String>) {
    let instance_id = &state.instance_id;
    let (mut total, mut locked) = (0, Vec::new());
    for _ in 0..PASS_BATCHES {
        let keys = state.take_promote_keys(db::jobqueue::PROMOTE_FLOWS as usize);
        if keys.is_empty() {
            return (total, locked);
        }
        let promoted = state.service_pool.run(Operation::Promote, async |conn| {
            db::jobqueue::promote_flows(conn, &keys).await
        });
        match promoted.await {
            Ok((moved, skipped)) => {
                total += moved;
                locked.extend(skipped);
                if moved > 0 {
                    state.wake_workers();
                }
                // the cap cut the batch short: its flows may have more places
                if moved >= db::jobqueue::PROMOTE_MAX {
                    state.wake_promoter(keys);
                }
            }
            Err(err) => error!(
                { instance_id },
                "db::jobqueue::promote_flows error {:?}", err
            ),
        }
        if state.shutdown_token.is_cancelled() {
            return (total, locked);
        }
    }
    state.wake_promoter(std::iter::empty::<String>());
    (total, locked)
}
