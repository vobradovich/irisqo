//! Deletes old data in batches. Partitions of `processed`/`history` by time could replace it
//! with dropping partitions: the schema is ready for them (`docs/sql.md`, "Ready for partitions").

use std::time::Duration;

use crate::models::{CallbackType, Error};
use chrono::{DateTime, Utc};
use sqlx::{Connection, PgConnection, PgExecutor};

/// Where a purge stopped: the time and the id of the last row it looked at.
pub type Cursor = (DateTime<Utc>, i64);

/// What one statement of a purge did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct Purged {
    /// The rows looked at, deleted or not: fewer than the limit is the end.
    #[sqlx(try_from = "i64")]
    pub seen: u64,
    #[sqlx(try_from = "i64")]
    pub deleted: u64,
    pub last_at: Option<DateTime<Utc>>,
    pub last_id: Option<i64>,
}

impl Purged {
    /// The next statement starts after this row.
    pub fn cursor(&self) -> Option<Cursor> {
        self.last_at.zip(self.last_id)
    }
}

/// Looks at `limit` jobs that ended as `end` more than `older_than` ago, from `after` on, and deletes
/// them; their `processed` and `history` rows go with them (ON DELETE CASCADE).
/// A job of a batch is as old as the end of the batch: it stays while the batch is open. A locked one
/// (retried or deleted by a user) is skipped, never waited for.
pub async fn purge_processed(
    db: impl PgExecutor<'_>,
    end: CallbackType,
    older_than: Duration,
    after: Option<Cursor>,
    limit: i32,
) -> Result<Purged, Error> {
    // `= ANY(ARRAY(...))`, not `IN (...)`: a generic plan of `IN` reads all of `jobs` per batch
    const SQL: &str = "
    WITH seen AS MATERIALIZED (
        SELECT p.id, p.at FROM processed AS p
        WHERE p.status = $1 AND p.at < now() - $2
            AND (p.at, p.id) > (coalesce($3::timestamptz, '-infinity'), coalesce($4::bigint, 0))
        ORDER BY p.at, p.id LIMIT $5
    ), d AS (
        DELETE FROM jobs WHERE id = ANY(ARRAY(
            SELECT j.id FROM processed AS p INNER JOIN jobs AS j ON j.id = p.id
            WHERE p.id = ANY(ARRAY(SELECT id FROM seen)) AND p.status = $1
                AND NOT EXISTS (SELECT 1 FROM batches AS b WHERE b.id = j.batch_id
                    AND (b.finished_at IS NULL OR b.finished_at > now() - $2))
            FOR UPDATE OF j, p SKIP LOCKED
        )) RETURNING id
    ), l AS (SELECT at, id FROM seen ORDER BY at DESC, id DESC LIMIT 1)
    SELECT (SELECT count(*) FROM seen) AS seen, (SELECT count(*) FROM d) AS deleted,
        (SELECT at FROM l) AS last_at, (SELECT id FROM l) AS last_id";
    let (at, id) = after.unzip();
    let purged = sqlx::query_as::<_, Purged>(SQL)
        .bind(end.status())
        .bind(older_than)
        .bind(at)
        .bind(id)
        .bind(limit)
        .fetch_one(db)
        .await?;
    Ok(purged)
}

/// Looks at `limit` batches finished more than `older_than` ago, from `after` on, and deletes the
/// ones with no jobs left. One locked by another instance is skipped, not waited for.
pub async fn purge_batches(
    db: impl PgExecutor<'_>,
    older_than: Duration,
    after: Option<Cursor>,
    limit: i32,
) -> Result<Purged, Error> {
    const SQL: &str = "
    WITH seen AS MATERIALIZED (
        SELECT id, finished_at AS at FROM batches
        WHERE finished_at < now() - $1
            AND (finished_at, id) > (coalesce($2::timestamptz, '-infinity'), coalesce($3::bigint, 0))
        ORDER BY finished_at, id LIMIT $4
    ), d AS (
        DELETE FROM batches WHERE id = ANY(ARRAY(
            SELECT b.id FROM batches AS b
            WHERE b.id = ANY(ARRAY(SELECT id FROM seen))
                AND NOT EXISTS (SELECT 1 FROM jobs AS j WHERE j.batch_id = b.id)
            FOR UPDATE SKIP LOCKED
        )) RETURNING id
    ), l AS (SELECT at, id FROM seen ORDER BY at DESC, id DESC LIMIT 1)
    SELECT (SELECT count(*) FROM seen) AS seen, (SELECT count(*) FROM d) AS deleted,
        (SELECT at FROM l) AS last_at, (SELECT id FROM l) AS last_id";
    let (at, id) = after.unzip();
    let purged = sqlx::query_as::<_, Purged>(SQL)
        .bind(older_than)
        .bind(at)
        .bind(id)
        .bind(limit)
        .fetch_one(db)
        .await?;
    Ok(purged)
}

/// Deletes the schedules that have ended, are not paused and have no jobs left (docs/sql.md).
/// A schedule locked by another writer is skipped, not waited for.
pub async fn purge_schedules(conn: &mut PgConnection) -> Result<u64, Error> {
    // a run now does not change the row, so one DELETE would miss its job (docs/sql.md)
    const SQL_LOCK: &str = "
    SELECT s.schedule_id
    FROM schedules AS s INNER JOIN schedule_runs AS r ON r.schedule_id = s.schedule_id
    WHERE NOT r.paused AND r.next_at IS NULL
        AND NOT EXISTS (SELECT 1 FROM jobs AS j WHERE j.schedule_id = s.schedule_id)
    FOR UPDATE SKIP LOCKED";
    const SQL: &str = "
    DELETE FROM schedules AS s
    WHERE s.schedule_id = ANY($1)
        AND NOT EXISTS (SELECT 1 FROM jobs AS j WHERE j.schedule_id = s.schedule_id)";
    let mut tx = conn.begin().await?;
    let ids = sqlx::query_scalar::<_, String>(SQL_LOCK)
        .fetch_all(&mut *tx)
        .await?;
    if ids.is_empty() {
        return Ok(0);
    }
    let res = sqlx::query(SQL).bind(&ids).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(res.rows_affected())
}

/// Deletes instances dead for more than `older_than`.
pub async fn purge_instances(db: impl PgExecutor<'_>, older_than: Duration) -> Result<u64, Error> {
    const SQL: &str = "DELETE FROM instances WHERE stopped_at < now() - $1";
    let res = sqlx::query(SQL).bind(older_than).execute(db).await?;
    Ok(res.rows_affected())
}
