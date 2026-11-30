use sqlx::{PgConnection, Pool, Postgres};
use tokio::{select, time};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::{
    db, features,
    models::{AppState, Error, HEARTBEAT_INTERVAL},
};

/// Keeps the instance alive and renews the leases of the jobs it holds until `stop` is cancelled.
///
/// It has its own token (not `shutdown_token`): the heartbeat must go on while the
/// workers finish their jobs after a shutdown signal, otherwise another instance
/// would declare this one dead and run the same jobs again.
pub async fn run(app_state: &AppState, stop: CancellationToken) {
    let instance_id = &app_state.instance_id;
    info!({ instance_id }, "start");
    let mut interval = time::interval(HEARTBEAT_INTERVAL);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let pool = &app_state.service_pool;
    let roles = app_state.options.effective_roles().names();
    loop {
        select!(
            biased;
            () = stop.cancelled() => break,
            _ = interval.tick() => {},
        );
        _ = bounded(pool, async |conn| {
            features::instances::live(conn, instance_id, &roles).await
        })
        .await
        .inspect_err(|err| error!({ instance_id }, "instances::live error {:?}", err));
        let (ids, attempts) = app_state.held.columns();
        if !ids.is_empty() {
            _ = bounded(pool, async |conn| {
                db::jobqueue::renew_leases(conn, instance_id, &ids, &attempts).await
            })
            .await
            .inspect_err(|err| error!({ instance_id }, "renew_leases error {:?}", err));
        }
    }
    info!({ instance_id }, "stop");
}

/// Runs `query` for at most one interval: a frozen server would hold it, the next beats and the
/// shutdown for ever. A timed-out connection is closed: sqlx would ping it back into the pool and hang.
async fn bounded<T>(
    pool: &Pool<Postgres>,
    query: impl AsyncFnOnce(&mut PgConnection) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut conn = pool.acquire().await?;
    let res = time::timeout(HEARTBEAT_INTERVAL, query(&mut conn)).await;
    if res.is_err() {
        conn.close_on_drop();
    }
    res?
}
