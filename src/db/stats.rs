use std::{collections::HashMap, sync::LazyLock, time::Duration};

use chrono::{DateTime, Utc};
use sqlx::{Acquire, PgConnection, PgExecutor, types::Json};

use super::jobview::JobStatus;
use crate::models::{Error, JobMeta};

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

pub async fn queue_stats(db: impl PgExecutor<'_>) -> Result<QueueStats, Error> {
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
    let stats = sqlx::query_as::<_, QueueStats>(SQL).fetch_one(db).await?;
    Ok(stats)
}

/// Seconds the oldest job of `waiting` has waited for a place in its flow (0 when none).
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct QueueWaits {
    /// Of the flows not paused.
    pub active: f64,
    pub paused: f64,
}

/// Apart from [`queue_stats`], which a live page of the UI repeats: this joins every row of
/// `waiting` to the paused flows.
pub async fn queue_waits(db: impl PgExecutor<'_>) -> Result<QueueWaits, Error> {
    const SQL: &str = "
    SELECT
        greatest(0, coalesce(extract(epoch FROM now() - min(w.at) FILTER (WHERE f.flow_id IS NULL)), 0))::float8 AS active,
        greatest(0, coalesce(extract(epoch FROM now() - min(w.at) FILTER (WHERE f.flow_id IS NOT NULL)), 0))::float8 AS paused
    FROM waiting AS w LEFT JOIN flows AS f ON f.flow_id = w.flow_key AND f.paused";
    let waits = sqlx::query_as::<_, QueueWaits>(SQL).fetch_one(db).await?;
    Ok(waits)
}

/// The width of a bucket of `stats` and `stats_top` closed now; a row of `stats` keeps its own.
pub const BUCKET: Duration = Duration::from_secs(60);
/// A bucket is closed this long after its end: a result commits after `processed.at`, the start
/// of its transaction; a later one is not counted.
pub const MARGIN: Duration = Duration::from_secs(30);
/// How long `stats` keeps a bucket.
pub const STATS_KEPT: chrono::Duration = chrono::Duration::days(30);
/// How long `stats_top` keeps a bucket: the tops are of 24 hours at most.
pub const TOP_KEPT: chrono::Duration = chrono::Duration::days(1);
/// Jobs of a bucket kept in `stats_top`, by duration and by attempts each.
const TOP: i32 = 20;

/// The columns of `stats` from the finished jobs: the close and the live tail count the same.
macro_rules! finished {
    () => {
        "count(*) FILTER (WHERE status = 'completed') AS completed,
        count(*) FILTER (WHERE status = 'failed') AS failed,
        count(*) FILTER (WHERE status = 'cancelled') AS cancelled,
        coalesce(sum(extract(epoch FROM at - started_at)), 0)::float8 AS dur_sum,
        count(started_at) AS dur_count,
        coalesce(max(extract(epoch FROM at - started_at)), 0)::float8 AS dur_max"
    };
}

/// The columns of `stats` from `history`.
macro_rules! moved {
    () => {
        "count(*) FILTER (WHERE kind = 'retried') AS retried,
        count(*) FILTER (WHERE kind = 'released') AS released"
    };
}

/// The end of the last closed bucket, null when none is.
macro_rules! last_closed {
    () => {
        "(SELECT bucket + span FROM stats ORDER BY bucket DESC LIMIT 1)"
    };
}

/// Where the next bucket to close starts: none closed yet, the last one due, the past before is
/// not counted.
macro_rules! next_open {
    () => {
        concat!(
            "coalesce(",
            last_closed!(),
            ", date_bin($1, now() - $2 - $1, TIMESTAMPTZ '2000-01-01'))"
        )
    };
}

const CLOSE_SQL: &str = concat!(
    "
    WITH r AS MATERIALIZED (
        SELECT id, attempt, status, at, started_at, extract(epoch FROM at - started_at)::float8 AS duration
        FROM processed
        WHERE status IN ('completed', 'failed', 'cancelled') AND at >= $1 AND at < $1 + $2
    ), f AS (
        SELECT ",
    finished!(),
    " FROM r
    ), h AS (
        SELECT ",
    moved!(),
    " FROM history WHERE kind IN ('retried', 'released') AND at >= $1 AND at < $1 + $2
    ), q AS (
        INSERT INTO stats (bucket, span, completed, failed, cancelled, retried, released, dur_sum, dur_count, dur_max)
        SELECT $1, $2, f.completed, f.failed, f.cancelled, h.retried, h.released, f.dur_sum, f.dur_count, f.dur_max
        FROM f, h
        ON CONFLICT DO NOTHING
    )
    -- two top-N sorts (a heap of $3 rows each), not two sorts of the whole bucket
    INSERT INTO stats_top (bucket, id, duration, attempt, status)
    SELECT $1, id, duration, attempt, status FROM (
        (SELECT id, duration, attempt, status FROM r WHERE duration IS NOT NULL ORDER BY duration DESC, id LIMIT $3)
        UNION
        (SELECT id, duration, attempt, status FROM r WHERE duration IS NOT NULL ORDER BY attempt DESC, id LIMIT $3)
    ) AS top
    ON CONFLICT DO NOTHING"
);

/// Closes the next bucket of `stats` and `stats_top` if it ended more than [`MARGIN`] ago: one a
/// call, so a catch-up after a pause is many short transactions. One instance at a time, the
/// others skip. Returns whether it closed one.
pub async fn close_bucket(conn: &mut PgConnection) -> Result<bool, Error> {
    const SQL_NEXT: &str = concat!(
        "SELECT f FROM (SELECT ",
        next_open!(),
        " AS f) AS n WHERE f + $1 <= now() - $2"
    );
    const SQL_PURGE: &str = "
    WITH s AS (DELETE FROM stats WHERE bucket < now() - $1)
    DELETE FROM stats_top WHERE bucket < now() - $2";
    let mut tx = conn.begin().await?;
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended(current_schema() || '#stats', 0))",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !locked {
        return Ok(false);
    }
    let bucket: Option<DateTime<Utc>> = sqlx::query_scalar(SQL_NEXT)
        .bind(BUCKET)
        .bind(MARGIN)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(bucket) = bucket else {
        return Ok(false);
    };
    sqlx::query(CLOSE_SQL)
        .bind(bucket)
        .bind(BUCKET)
        .bind(TOP)
        .execute(&mut *tx)
        .await?;
    sqlx::query(SQL_PURGE)
        .bind(STATS_KEPT)
        .bind(TOP_KEPT)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// The closed buckets of the whole queue summed by a slot of a chart.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SlotRow {
    pub slot: DateTime<Utc>,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub retried: i64,
    pub released: i64,
    pub dur_sum: f64,
    pub dur_count: i64,
    pub dur_max: f64,
}

const SLOTS_SQL: &str = "
    SELECT date_bin($2, bucket, $1) AS slot, sum(completed)::bigint AS completed,
        sum(failed)::bigint AS failed, sum(cancelled)::bigint AS cancelled,
        sum(retried)::bigint AS retried, sum(released)::bigint AS released,
        sum(dur_sum)::float8 AS dur_sum, sum(dur_count)::bigint AS dur_count,
        max(dur_max)::float8 AS dur_max
    FROM stats
    WHERE bucket >= $1 AND bucket < $3
    GROUP BY 1 ORDER BY 1";

/// The slots of `step` from `since` to `until`, summed in the database: a month is 30 rows, not
/// the 43 200 buckets of its minutes. A slot without a closed bucket is not returned.
pub async fn slots(
    db: impl PgExecutor<'_>,
    since: DateTime<Utc>,
    step: chrono::Duration,
    until: DateTime<Utc>,
) -> Result<Vec<SlotRow>, Error> {
    let step = step
        .to_std()
        .map_err(|_| Error::invalid("step", "is negative"))?;
    Ok(sqlx::query_as(SLOTS_SQL)
        .bind(since)
        .bind(step)
        .bind(until)
        .fetch_all(db)
        .await?)
}

/// The minutes not closed yet, counted on request: from the end of the last closed bucket.
#[derive(Debug)]
pub struct Tail {
    /// Where the closed buckets end: before `since` when the scheduler stood still, and the
    /// minutes between are counted by neither. None: no bucket is closed yet.
    pub closed_until: Option<DateTime<Utc>>,
    /// The start of `rows`.
    pub since: DateTime<Utc>,
    /// By minute.
    pub rows: Vec<SlotRow>,
}

/// The tail reads at most this far back: a scheduler stopped for a day leaves a gap, not a day to
/// count on every refresh.
const TAIL_MAX: Duration = Duration::from_secs(5 * 60);

// where the closed buckets end, and the same at most `TAIL_MAX` back
const TAIL_SINCE_SQL: &str = concat!(
    "SELECT f, greatest(f, date_bin($1, now() - $2, TIMESTAMPTZ '2000-01-01')) FROM (SELECT ",
    last_closed!(),
    " AS f) AS n"
);

const TAIL_SQL: &str = concat!(
    "
    WITH p AS (
        SELECT date_bin($1, at, TIMESTAMPTZ '2000-01-01') AS slot, ",
    finished!(),
    "
        FROM processed
        WHERE status IN ('completed', 'failed', 'cancelled') AND at >= $2
        GROUP BY 1
    ), h AS (
        SELECT date_bin($1, at, TIMESTAMPTZ '2000-01-01') AS slot, ",
    moved!(),
    "
        FROM history
        WHERE kind IN ('retried', 'released') AND at >= $2
        GROUP BY 1
    )
    SELECT slot, coalesce(p.completed, 0) AS completed, coalesce(p.failed, 0) AS failed,
        coalesce(p.cancelled, 0) AS cancelled, coalesce(h.retried, 0) AS retried,
        coalesce(h.released, 0) AS released, coalesce(p.dur_sum, 0) AS dur_sum,
        coalesce(p.dur_count, 0) AS dur_count, coalesce(p.dur_max, 0) AS dur_max
    FROM p FULL JOIN h USING (slot)
    ORDER BY slot"
);

/// Its two statements in one transaction of [`super::begin_read`]: no JIT, 70 ms against 25 at 1000
/// jobs a second.
pub async fn tail(conn: &mut PgConnection) -> Result<Tail, Error> {
    let (closed_until, since): (Option<DateTime<Utc>>, DateTime<Utc>) =
        sqlx::query_as(TAIL_SINCE_SQL)
            .bind(BUCKET)
            .bind(TAIL_MAX)
            .fetch_one(&mut *conn)
            .await?;
    let rows = sqlx::query_as(TAIL_SQL)
        .bind(BUCKET)
        .bind(since)
        .fetch_all(conn)
        .await?;
    Ok(Tail {
        closed_until,
        since,
        rows,
    })
}

/// A job run again is in the buckets of each run: its best run only, then the first 20; only
/// those 20 are joined with their job.
fn top_sql(by: TopBy) -> String {
    let column = by.as_str();
    format!(
        "
    SELECT t.id, t.duration, t.attempt, t.status, j.meta
    FROM (
        SELECT id, duration, attempt, status FROM (
            SELECT DISTINCT ON (id) id, duration, attempt, status FROM stats_top
            WHERE bucket >= $1 AND bucket < $2 ORDER BY id, {column} DESC
        ) AS best
        ORDER BY {column} DESC, id LIMIT 20
    ) AS t
    LEFT JOIN jobs AS j ON j.id = t.id
    ORDER BY t.{column} DESC, t.id"
    )
}

static TOP_BY_DURATION: LazyLock<String> = LazyLock::new(|| top_sql(TopBy::Duration));
static TOP_BY_ATTEMPT: LazyLock<String> = LazyLock::new(|| top_sql(TopBy::Attempt));

/// What a top of jobs is ranked by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TopBy {
    #[default]
    Duration,
    Attempt,
}

impl TopBy {
    pub const ALL: [TopBy; 2] = [TopBy::Duration, TopBy::Attempt];

    /// Its name in the API and its column of `stats_top`: a fixed name, never a value from a
    /// request, in the SQL text.
    pub const fn as_str(self) -> &'static str {
        match self {
            TopBy::Duration => "duration",
            TopBy::Attempt => "attempt",
        }
    }
}

/// A finished run of a job.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct TopJob {
    pub id: i64,
    /// Of this run: the job may have run again since.
    pub status: JobStatus,
    /// The attempt that finished it, from 0.
    pub attempt: i32,
    /// Of that attempt.
    #[serde(rename = "duration_seconds")]
    pub duration: f64,
    /// Absent once the job is deleted.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_shown"
    )]
    pub meta: Option<JobMeta>,
}

fn serialize_shown<S: serde::Serializer>(
    meta: &Option<JobMeta>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match meta {
        Some(meta) => crate::models::job::serialize_meta_shown(meta, serializer),
        None => serializer.serialize_none(),
    }
}

/// The 20 jobs of the closed buckets in `[since, until)` that ran longest or most often, each
/// once: exact, the first 20 of a period are among the first 20 of their buckets.
pub async fn top_jobs(
    db: impl PgExecutor<'_>,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    by: TopBy,
) -> Result<Vec<TopJob>, Error> {
    let sql = match by {
        TopBy::Duration => TOP_BY_DURATION.as_str(),
        TopBy::Attempt => TOP_BY_ATTEMPT.as_str(),
    };
    type Row = (i64, f64, i32, String, Option<Json<serde_json::Value>>);
    let rows: Vec<Row> = sqlx::query_as(sql)
        .bind(since)
        .bind(until)
        .fetch_all(db)
        .await?;
    let job = |(id, duration, attempt, status, meta): Row| TopJob {
        id,
        status: JobStatus::from(status),
        attempt,
        duration,
        meta: meta.map(JobMeta::from),
    };
    Ok(rows.into_iter().map(job).collect())
}

/// A schedule whose last run failed.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FailedSchedule {
    pub schedule_id: String,
    pub id: i64,
    pub at: DateTime<Utc>,
}

/// The active schedules whose last finished run failed, the latest first: a paused one may keep an
/// old failure longer than its later success. Each reads its last 10 runs by `ix_jobs_schedule_runs`.
pub async fn failed_schedules(db: impl PgExecutor<'_>) -> Result<Vec<FailedSchedule>, Error> {
    const SQL: &str = "
    SELECT s.schedule_id, l.id, l.at
    FROM schedule_runs AS s
    CROSS JOIN LATERAL (
        SELECT p.id, p.at, p.status
        FROM (
            SELECT j.id FROM jobs AS j WHERE j.schedule_id = s.schedule_id ORDER BY j.id DESC LIMIT 10
        ) AS r
        INNER JOIN processed AS p ON p.id = r.id
        WHERE p.status <> 'cancelled'
        ORDER BY r.id DESC LIMIT 1
    ) AS l
    WHERE l.status = 'failed' AND NOT s.paused AND s.next_at IS NOT NULL
    ORDER BY l.at DESC, s.schedule_id LIMIT 50";
    Ok(sqlx::query_as(SQL).fetch_all(db).await?)
}

/// The results of an instance in the last 24 hours.
#[derive(Debug, Clone, Copy, Default)]
pub struct InstanceResults {
    pub completed: i64,
    pub failed: i64,
}

/// By the id of the instance, none without a result. It reads every job finished in 24 hours: read
/// it through the cache.
pub async fn instance_results(
    db: impl PgExecutor<'_>,
) -> Result<HashMap<String, InstanceResults>, Error> {
    const SQL: &str = "
    SELECT instance_id,
        count(*) FILTER (WHERE status = 'completed') AS completed,
        count(*) FILTER (WHERE status = 'failed') AS failed
    FROM processed
    WHERE status IN ('completed', 'failed') AND at > now() - interval '24 hours'
    GROUP BY instance_id";
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(SQL).fetch_all(db).await?;
    Ok(rows
        .into_iter()
        .map(|(id, completed, failed)| (id, InstanceResults { completed, failed }))
        .collect())
}

/// The finished runs of a schedule summed by a slot of a chart: a run now apart.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RunSlotRow {
    #[sqlx(flatten)]
    pub counts: SlotRow,
    pub manual: i64,
}

// the runs of a period by the time of their run (`RUNS_IN`), each looked up in `processed` by its
// key: a join would read every job of the queue finished then; `OFFSET 0` keeps it a subquery.
// `retried` counts the runs that needed a retry, not the retries; `released` is of the queue
static RUN_SLOTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "
    SELECT date_bin($4, coalesce(j.scheduled_at, j.created_at), $2) AS slot,
        count(*) FILTER (WHERE p.status = 'completed' AND j.scheduled_at IS NOT NULL) AS completed,
        count(*) FILTER (WHERE p.status = 'failed' AND j.scheduled_at IS NOT NULL) AS failed,
        count(*) FILTER (WHERE p.status = 'cancelled' AND j.scheduled_at IS NOT NULL) AS cancelled,
        count(p.id) FILTER (WHERE j.scheduled_at IS NULL) AS manual,
        count(*) FILTER (WHERE p.attempt > 0) AS retried,
        0::bigint AS released,
        coalesce(sum(extract(epoch FROM p.at - p.started_at)), 0)::float8 AS dur_sum,
        count(p.started_at) AS dur_count,
        coalesce(max(extract(epoch FROM p.at - p.started_at)), 0)::float8 AS dur_max
    FROM jobs AS j
    LEFT JOIN LATERAL (SELECT * FROM processed WHERE id = j.id OFFSET 0) AS p ON true
    WHERE {}
    GROUP BY 1 ORDER BY 1",
        crate::db::jobview::RUNS_IN
    )
});

/// The finished runs of a schedule from `since` to `until` by slots of `step` of the time of
/// their run, counted on request: retention keeps them 7 days (30 failed).
pub async fn run_slots(
    db: impl PgExecutor<'_>,
    schedule_id: &str,
    since: DateTime<Utc>,
    step: chrono::Duration,
    until: DateTime<Utc>,
) -> Result<Vec<RunSlotRow>, Error> {
    let step = step
        .to_std()
        .map_err(|_| Error::invalid("step", "is negative"))?;
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(RUN_SLOTS_SQL.as_str()))
        .bind(schedule_id)
        .bind(since)
        .bind(Some(until))
        .bind(step)
        .fetch_all(db)
        .await?)
}
