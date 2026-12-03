use tokio::select;
#[allow(unused_imports)]
use tracing::{debug, error, info, trace, warn};

use crate::{db, models::AppState};

/// Flows per call: each holds an advisory lock until the commit (`max_locks_per_transaction`).
const BATCH: usize = 100;

/// Promotes the flows named by [`AppState::promote_later`] until shutdown; what it misses (an
/// error, a lock held elsewhere) the scheduler's pass takes.
pub async fn run(state: &AppState) {
    let instance_id = &state.instance_id;
    info!({ instance_id }, "start promoter");
    loop {
        select!(
            biased;
            () = state.shutdown_token.cancelled() => break,
            () = state.promote_woken() => {},
        );
        promote_pending(state).await;
    }
}

/// Promotes every flow collected so far, a batch at a time; returns how many jobs moved.
pub async fn promote_pending(state: &AppState) -> i32 {
    let instance_id = &state.instance_id;
    let mut total = 0;
    loop {
        let keys = state.take_promote_keys(BATCH);
        if keys.is_empty() {
            break;
        }
        let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        match db::jobqueue::promote_flows(&state.service_pool, &refs).await {
            Ok(moved) if moved > 0 => {
                total += moved;
                state.wake_workers();
                // the cap cut the batch short: its flows may have more places
                if moved >= db::jobqueue::PROMOTE_MAX {
                    state.promote_later(refs.iter().copied());
                }
            }
            Ok(_) => {}
            Err(err) => error!(
                { instance_id },
                "db::jobqueue::promote_flows error {:?}", err
            ),
        }
        if state.shutdown_token.is_cancelled() {
            break;
        }
    }
    total
}
