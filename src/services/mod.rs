pub mod heartbeat;
pub mod jobrunner;
pub mod promoter;
pub mod queuestats;
pub mod retentionservice;
pub mod schedulerservice;
pub mod workerservice;

use crate::models::{AppState, Error, Role};
use std::{sync::Arc, time::Instant};
use tracing::error;

/// Repeats a batch statement while it fills whole batches of `limit` rows, until `deadline` if any
/// (the first batch always runs); stops on shutdown or on the first error (logged as `what`).
/// Returns the total of affected rows.
async fn drain_batches<F, Fut>(
    app_state: &AppState,
    what: &str,
    limit: i32,
    deadline: Option<Instant>,
    mut batch: F,
) -> u64
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<u64, Error>>,
{
    let instance_id = &app_state.instance_id;
    let mut total = 0;
    loop {
        if app_state.shutdown_token.is_cancelled() {
            break;
        }
        let Ok(affected) = batch()
            .await
            .inspect_err(|err| error!({ instance_id }, "{what} error {:?}", err))
        else {
            break;
        };
        total += affected;
        if affected < u64::from(limit.unsigned_abs())
            || deadline.is_some_and(|deadline| Instant::now() >= deadline)
        {
            break;
        }
    }
    total
}

/// Runs the background roles of this instance (`Worker`, `Scheduler`, `Retention`) until shutdown;
/// what is not among its roles does not start. The queue metrics go with the scheduler: they
/// count the whole cluster, one instance is enough.
pub async fn run(state: &Arc<AppState>) {
    let roles = state.options.effective_roles();
    // every role is spelled out: a new one cannot be forgotten here
    let services = roles.iter().map(|role| async move {
        match role {
            Role::Worker => start_worker_service(state).await,
            Role::Scheduler => {
                tokio::join!(start_scheduler_service(state), queuestats::run(state));
            }
            Role::Retention => start_retention_service(state).await,
            // served by the listener of the binary, not a service
            Role::Api | Role::Ui => {}
        }
    });
    // the keys come from the worker's completer and the API
    let promoter = async {
        if roles.contains(Role::Worker) || roles.serves_clients() {
            promoter::run(state).await;
        }
    };
    tokio::join!(futures::future::join_all(services), promoter);
}

pub async fn start_scheduler_service(state: &Arc<AppState>) {
    schedulerservice::SchedulerService::new(Arc::clone(state))
        .run()
        .await;
}

pub async fn start_retention_service(state: &Arc<AppState>) {
    retentionservice::RetentionService::new(Arc::clone(state))
        .run()
        .await;
}

pub async fn start_worker_service(state: &Arc<AppState>) {
    workerservice::WorkerService::new(Arc::clone(state))
        .run()
        .await;
}
