use async_channel::Receiver;
use futures::StreamExt;
use tokio::{
    select,
    sync::{Semaphore, mpsc},
    task::JoinSet,
    time,
};
use tracing::{error, info, warn};

use crate::{
    db::{self, pool::Operation},
    models::{AppState, JobEntry, JobWithAttempt, LARGE_RESPONSE},
    services::jobrunner::{self, Outcome},
};
use std::{sync::Arc, time::Duration};

/// Max results written by one statement.
const COMPLETE_BATCH: usize = 64;
/// Time for the last results after the workers stopped (`--shutdown-timeout` excluded).
const COMPLETER_GRACE: Duration = Duration::from_secs(5);

/// Loader -> workers -> completer.
///
/// - The loader assigns jobs to this instance in batches (one db round trip per batch).
/// - `--workers` long-lived worker tasks drive up to `--prefetch` jobs each concurrently
///   (`for_each_concurrent`); they all pull from the same channel, so a slow job never
///   blocks the others.
/// - The completer writes the outcomes, final results and retries. Whatever has piled up while
///   the previous write was running goes into the next statements (up to 16 MiB of bodies each),
///   so under load results are written in batches, and a lone result is written right away.
/// - A result whose body is above [`LARGE_RESPONSE`] is written by its worker, one such result
///   at a time: a batch would hold all their bodies at once in one statement, and the worker
///   takes no new job until its body is written and freed. With `--max-response-size` of 1 MiB
///   or less no body is that large.
/// - A written result that enqueues a callback wakes the loader from its pause, and so does the
///   promoter after it promotes a job: the job is taken at once, not at the next poll.
///   So do the other parts of this process that queue a job ([`AppState::wake_workers`]):
///   the API, the UI and the scheduler, unless `--no-wake`.
#[derive(Debug)]
pub struct WorkerService {
    app_state: Arc<AppState>,
}

impl WorkerService {
    pub fn new(app_state: Arc<AppState>) -> Self {
        Self { app_state }
    }

    pub async fn run(&self) {
        let instance_id = &self.app_state.instance_id;
        let app_state: &Arc<AppState> = &self.app_state;
        let options = &app_state.options.worker;
        let workers_count = options.workers;
        let per_worker = usize::from(options.prefetch).max(1);
        let concurrency = workers_count * per_worker;
        // one fetch fills every worker
        let batch = concurrency;
        info!({ instance_id, workers_count, per_worker, batch }, "start");

        // an empty queue backs off 2x per empty poll up to `--max-interval`; jobs reset it
        let interval = options.poll_interval;
        let max_interval = options.max_poll_interval.max(interval);
        let mut pause = interval;

        let (tx, rx) = async_channel::bounded::<JobWithAttempt>(batch);
        let (done_tx, done_rx) = mpsc::channel::<Outcome>(concurrency);
        let single_writer = Arc::new(Semaphore::new(1));
        // a permit stored before this loop (a job created at the start) only costs one fetch
        let wake = &app_state.wake;

        let completer = tokio::spawn({
            let state = Arc::clone(app_state);
            async move { run_completer(&state, done_rx).await }
        });
        let mut running_workers = JoinSet::new();
        for idx in 0..workers_count {
            let state = Arc::clone(app_state);
            let rx_worker = rx.clone();
            let done_tx = done_tx.clone();
            let single_writer = Arc::clone(&single_writer);
            running_workers.spawn(async move {
                run_worker(&state, idx, per_worker, rx_worker, done_tx, &single_writer).await
            });
        }
        drop(done_tx);

        while !app_state.shutdown_token.is_cancelled() {
            // a claim that timed out after its commit is not held: the reaper releases it
            let jobs = app_state
                .service_pool
                .run(Operation::Claim, async |conn| {
                    let prefetch = i32::try_from(batch).unwrap_or(i32::MAX);
                    db::jobqueue::fetch_job_with_attempt(conn, instance_id, prefetch).await
                })
                .await
                .inspect_err(|err| {
                    error!(
                        { instance_id },
                        "db::jobqueue::fetch_job_with_attempt {:?}", err
                    );
                })
                .unwrap_or_default();
            // held from the claim on: the heartbeat renews their leases until the completer is done
            app_state.held.add(jobs.iter().map(|j| JobEntry {
                id: j.job.id,
                attempt: j.attempt,
            }));
            let empty = jobs.is_empty();
            let wait = pause;
            pause = if empty {
                (pause * 2).min(max_interval)
            } else {
                interval
            };
            for job in jobs {
                // on shutdown the jobs not handed over stay assigned; `kill` releases them on exit
                select!(
                    biased;
                    () = app_state.shutdown_token.cancelled() => break,
                    // the channel is closed only below, after this loop
                    _ = tx.send(job) => {},
                );
            }
            if empty {
                select!(
                    biased;
                    () = app_state.shutdown_token.cancelled() => {},
                    () = wake.notified() => pause = interval,
                    () = time::sleep(wait) => {},
                );
            }
        }
        // drain: workers finish what they run, then the completer; past `shutdown_timeout` `kill` frees the rest
        tx.close();
        let deadline = time::Instant::now() + options.shutdown_timeout;
        let drained = time::timeout_at(deadline, async {
            while running_workers.join_next().await.is_some() {}
        });
        if drained.await.is_err() {
            warn!({ instance_id }, "shutdown timeout, running jobs abandoned");
            running_workers.abort_all();
        }
        // The aborted workers drop their senders: the completer writes what it got and ends.
        match time::timeout(COMPLETER_GRACE, completer).await {
            Ok(res) => {
                _ = res.inspect_err(|err| error!({ instance_id }, "completer error {:?}", err));
            }
            Err(_) => warn!({ instance_id }, "completer timeout, results not written"),
        }
        info!({ instance_id }, "stop");
    }
}

async fn run_worker(
    app_state: &Arc<AppState>,
    idx: usize,
    per_worker: usize,
    rx: Receiver<JobWithAttempt>,
    done_tx: mpsc::Sender<Outcome>,
    single_writer: &Semaphore,
) {
    let instance_id = &app_state.instance_id;
    info!({ instance_id, idx, per_worker }, "run_worker");
    let state: &AppState = app_state;
    let done_tx = &done_tx;
    // each job sends its own result: one waiting for the completer's channel must not stall the others
    rx.for_each_concurrent(per_worker, |entry| async move {
        // one started now may be cut by the timeout and run twice: `kill` releases it unstarted
        if state.shutdown_token.is_cancelled() {
            return;
        }
        let outcome = jobrunner::job_execute(state, entry).await;
        if outcome.body_len() > LARGE_RESPONSE {
            // the semaphore is never closed
            let _permit = single_writer.acquire().await;
            jobrunner::complete(state, vec![outcome]).await;
        } else {
            // the completer outlives the workers: send fails only if it panicked
            _ = done_tx.send(outcome).await;
        }
    })
    .await;
    info!({ instance_id, idx }, "stop_worker");
}

/// Ends when every worker is gone and all results are written.
async fn run_completer(app_state: &AppState, mut rx: mpsc::Receiver<Outcome>) {
    let mut buf = Vec::with_capacity(COMPLETE_BATCH);
    while rx.recv_many(&mut buf, COMPLETE_BATCH).await > 0 {
        jobrunner::complete(app_state, std::mem::take(&mut buf)).await;
    }
}
