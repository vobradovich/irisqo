use crate::models::Error;
use sqlx::{Pool, Postgres};

/// The whole queue (all instances).
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct QueueStats {
    pub scheduled: i64,
    /// Jobs of a flow without a place yet: they wait for its limits (concurrency, rate, pause).
    pub waiting: i64,
    /// Jobs ready for a worker.
    pub enqueued: i64,
    pub processing: i64,
    /// Seconds the oldest job ready for a worker (`enqueued`, or due in `scheduled`) has waited
    /// (0 when none). `waiting` does not count: a flow holds it by design.
    pub lag: f64,
}

pub async fn queue_stats(pool: &Pool<Postgres>) -> Result<QueueStats, Error> {
    const SQL: &str = "
    SELECT
        (SELECT count(*) FROM scheduled) AS scheduled,
        (SELECT count(*) FROM waiting) AS waiting,
        e.enqueued,
        (SELECT count(*) FROM claimed) AS processing,
        greatest(0, coalesce(extract(epoch FROM now() - (
            SELECT min(d.at) FROM (
                SELECT e.due AS at
                UNION ALL
                SELECT min(at) FROM scheduled WHERE at <= now()
            ) AS d
        )), 0))::float8 AS lag
    FROM (SELECT count(*) AS enqueued, min(at) AS due FROM enqueued) AS e";
    let stats = sqlx::query_as::<_, QueueStats>(SQL).fetch_one(pool).await?;
    Ok(stats)
}
