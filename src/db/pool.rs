//! The calls of the background services to the database: each has a deadline and is timed.

use std::{borrow::Cow, time::Duration};

use opentelemetry::KeyValue;
use sqlx::{PgConnection, Pool, Postgres};
use tokio::time::{self, Instant};

use crate::{
    models::{DB_DEADLINE, Error},
    otel::metrics::metrics,
};

/// What a background service asks the database for: `operation.name` of `irisqo.db.operation.duration`.
#[derive(Debug, Clone, Copy)]
pub enum Operation {
    Claim,
    WriteResults,
    WriteScheduledResult,
    WriteRetries,
    Heartbeat,
    RenewLeases,
    EnqueueScheduled,
    Promote,
    PromoteSweep,
    FinishBatches,
    ExpireLocks,
    ExpireInstances,
    CountQueue,
    CloseStats,
    PurgeJobs,
    PurgeSchedules,
    PurgeInstances,
    PurgeBatches,
    Ready,
    Release,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::WriteResults => "write_results",
            Self::WriteScheduledResult => "write_scheduled_result",
            Self::WriteRetries => "write_retries",
            Self::Heartbeat => "heartbeat",
            Self::RenewLeases => "renew_leases",
            Self::EnqueueScheduled => "enqueue_scheduled",
            Self::Promote => "promote",
            Self::PromoteSweep => "promote_sweep",
            Self::FinishBatches => "finish_batches",
            Self::ExpireLocks => "expire_locks",
            Self::ExpireInstances => "expire_instances",
            Self::CountQueue => "count_queue",
            Self::CloseStats => "close_stats",
            Self::PurgeJobs => "purge_jobs",
            Self::PurgeSchedules => "purge_schedules",
            Self::PurgeInstances => "purge_instances",
            Self::PurgeBatches => "purge_batches",
            Self::Ready => "ready",
            Self::Release => "release",
        }
    }
}

/// `error.type` of a failed database call: the SQLSTATE when the server answered.
fn error_type(err: &Error) -> Cow<'static, str> {
    match err {
        Error::DbDeadline | Error::DbError(sqlx::Error::PoolTimedOut) => "timeout".into(),
        Error::DbError(sqlx::Error::Io(_) | sqlx::Error::Tls(_)) => "connection".into(),
        Error::DbError(sqlx::Error::Database(err)) => err
            .code()
            .map_or("_OTHER".into(), |code| code.into_owned().into()),
        _ => "_OTHER".into(),
    }
}

/// The pool of the background services, which reach it only through [`bounded`]: a call they
/// add cannot wait without a deadline, and is timed under the name of its [`Operation`].
#[derive(Debug, Clone)]
pub struct ServicePool(Pool<Postgres>);

impl ServicePool {
    #[must_use]
    pub(crate) fn new(pool: Pool<Postgres>) -> Self {
        Self(pool)
    }

    /// Runs `query` within [`DB_DEADLINE`].
    pub async fn run<T>(
        &self,
        operation: Operation,
        query: impl AsyncFnOnce(&mut PgConnection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.run_within(operation, DB_DEADLINE, query).await
    }

    /// Runs `query` within `limit`: the heartbeat, the probe and the shutdown have their own.
    pub async fn run_within<T>(
        &self,
        operation: Operation,
        limit: Duration,
        query: impl AsyncFnOnce(&mut PgConnection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let start = Instant::now();
        let res = bounded(&self.0, limit, query).await;
        let mut attrs = vec![KeyValue::new("operation.name", operation.name())];
        if let Err(err) = &res {
            attrs.push(KeyValue::new("error.type", error_type(err)));
        }
        metrics()
            .db_operation_duration
            .record(start.elapsed().as_secs_f64(), &attrs);
        res
    }

    /// The pool itself, without a deadline: for its metrics and for tests.
    #[must_use]
    pub fn pool(&self) -> &Pool<Postgres> {
        &self.0
    }
}

/// Runs `query` within `limit`, the wait for a connection included: a frozen server would hold it
/// for ever. A timed-out connection is closed: sqlx would ping it back into the pool and hang.
pub async fn bounded<T>(
    pool: &Pool<Postgres>,
    limit: Duration,
    query: impl AsyncFnOnce(&mut PgConnection) -> Result<T, Error>,
) -> Result<T, Error> {
    let deadline = Instant::now() + limit;
    let mut conn = time::timeout_at(deadline, pool.acquire())
        .await
        .map_err(|_| Error::DbDeadline)??;
    let res = time::timeout_at(deadline, query(&mut conn)).await;
    if res.is_err() {
        conn.close_on_drop();
    }
    res.map_err(|_| Error::DbDeadline)?
}
