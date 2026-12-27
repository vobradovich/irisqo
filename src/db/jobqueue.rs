use crate::db::jobview::JobStatus;
use crate::features::callbacks::JobOutcome;
use crate::features::results::{self, JobResult};
use crate::models::{CLAIM_LEASE, Error, JobCreateRow, JobEntry, JobMeta, JobWithAttempt};
use crate::models::{JobCreate, JobRow, Stored};
use crate::otel::metrics::metrics;
use chrono::{DateTime, Utc};
use opentelemetry::KeyValue;
use sqlx::{FromRow, PgConnection, PgExecutor, Pool, Postgres, Row, types::Json};

/// Creates a job, or returns the existing one with the same key.
pub async fn create(
    pool: &Pool<Postgres>,
    job: JobCreate,
    instance_id: &str,
) -> Result<(JobCreateRow, Stored), Error> {
    loop {
        let res = if let Some(at) = job.at {
            create_at(pool, &job, at, instance_id).await
        } else {
            create_enqueue(pool, &job, instance_id).await
        };
        let Some(key) = &job.key else {
            return res.map(|job| (job, Stored::NEW));
        };
        match res {
            // the key is taken; the job of it may be deleted before it is found: once more
            Err(Error::DbError(sqlx::Error::Database(err)))
                if err.constraint() == Some("ux_jobs_key") =>
            {
                if let Some(job) = get_id_by_key(pool, key).await? {
                    return Ok((job, Stored::EXISTING));
                }
            }
            res => return res.map(|job| (job, Stored::NEW)),
        }
    }
}

/// The insert of a job. It waits for an open transaction that holds its key, for 2 s: longer, and the
/// repeats of one request would take every connection of the API.
// set inside of the statement: a transaction with `SET LOCAL` costs a third of the inserts a second
macro_rules! insert_job {
    () => {
        "INSERT INTO jobs(meta, headers, body, key)
        SELECT $1::jsonb, $2::jsonb, $3::bytea, $4::text WHERE set_config('lock_timeout', '2s', true) IS NOT NULL
        RETURNING id"
    };
}

async fn create_enqueue(
    pool: &Pool<Postgres>,
    job: &JobCreate,
    instance_id: &str,
) -> Result<JobCreateRow, Error> {
    const SQL: &str = concat!(
        "WITH a AS (",
        insert_job!(),
        "
    ), hist AS (
        INSERT INTO history(id, attempt, kind, instance_id) SELECT id, 0, CASE WHEN $6::text IS NULL THEN 'enqueued' ELSE 'waiting' END, $5 FROM a
    ), e AS (
        INSERT INTO enqueued(id, priority) SELECT id, $7 FROM a WHERE $6::text IS NULL
    ), w AS (
        INSERT INTO waiting(id, flow_key, priority) SELECT id, $6, $7 FROM a WHERE $6::text IS NOT NULL
    )
    SELECT id FROM a"
    );

    let body = job.body_bytes();
    let (flow_key, priority) = (
        job.meta
            .flow_key
            .as_ref()
            .map(crate::models::FlowKey::as_str),
        job.meta.priority.unwrap_or(0),
    );
    let job_id = sqlx::query_scalar::<_, i64>(SQL)
        .bind(Json(&job.meta))
        .bind(Json(&job.headers))
        .bind(body)
        .bind(job.key.as_deref())
        .bind(instance_id)
        .bind(flow_key)
        .bind(priority)
        .fetch_one(pool)
        .await?;
    Ok(JobCreateRow {
        id: job_id,
        schedule_id: None,
        key: job.key.clone().map(String::from),
    })
}

async fn create_at(
    pool: &Pool<Postgres>,
    job: &JobCreate,
    at: DateTime<Utc>,
    instance_id: &str,
) -> Result<JobCreateRow, Error> {
    const SQL: &str = concat!(
        "WITH a AS (",
        insert_job!(),
        "
    ), hist AS (
        INSERT INTO history(id, attempt, kind, instance_id) SELECT id, 0, 'scheduled', $6 FROM a
    )
    INSERT INTO scheduled(id, at, flow_key, priority) SELECT id, $5::timestamptz, $7, $8 FROM a RETURNING id
    "
    );

    let body = job.body_bytes();
    let (flow_key, priority) = (
        job.meta
            .flow_key
            .as_ref()
            .map(crate::models::FlowKey::as_str),
        job.meta.priority.unwrap_or(0),
    );

    let job_id = sqlx::query_scalar::<_, i64>(SQL)
        .bind(Json(&job.meta))
        .bind(Json(&job.headers))
        .bind(body)
        .bind(job.key.as_deref())
        .bind(at)
        .bind(instance_id)
        .bind(flow_key)
        .bind(priority)
        .fetch_one(pool)
        .await?;
    Ok(JobCreateRow {
        id: job_id,
        schedule_id: None,
        key: job.key.clone().map(String::from),
    })
}

pub async fn get_by_id(pool: &Pool<Postgres>, job_id: i64) -> Result<Option<JobRow>, Error> {
    const SQL: &str = "SELECT * FROM jobs WHERE id = $1";
    let job = sqlx::query_as::<_, JobRow>(SQL)
        .bind(job_id)
        .fetch_optional(pool)
        .await?;
    Ok(job)
}

pub async fn get_id_by_key(
    pool: &Pool<Postgres>,
    key: &str,
) -> Result<Option<JobCreateRow>, Error> {
    const SQL: &str = "SELECT id, schedule_id, key FROM jobs WHERE key = $1";
    let job = sqlx::query_as::<_, JobCreateRow>(SQL)
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(job)
}

pub async fn delete(pool: &Pool<Postgres>, job_id: i64) -> Result<u64, Error> {
    const SQL: &str = "DELETE FROM jobs WHERE id = $1";
    let res = sqlx::query(SQL).bind(job_id).execute(pool).await?;
    Ok(res.rows_affected())
}

/// Moves up to `limit` due jobs from `scheduled` to `enqueued`, the jobs of a flow to `waiting`.
pub async fn enqueue_scheduled(
    db: impl PgExecutor<'_>,
    instance_id: &str,
    limit: i32,
) -> Result<u64, Error> {
    const SQL: &str = "
    WITH a AS (
        DELETE FROM scheduled
        WHERE id = ANY(ARRAY(SELECT id FROM scheduled WHERE at <= now() ORDER BY at, id LIMIT $1 FOR UPDATE SKIP LOCKED))
        RETURNING id, attempt, at, flow_key, priority
    ), e AS (
        INSERT INTO enqueued(id, attempt, at, priority) SELECT id, attempt, at, priority FROM a WHERE flow_key IS NULL
    ), w AS (
        INSERT INTO waiting(id, attempt, at, flow_key, priority) SELECT id, attempt, at, flow_key, priority FROM a WHERE flow_key IS NOT NULL
    )
    INSERT INTO history(id, attempt, kind, instance_id)
    SELECT id, attempt, CASE WHEN flow_key IS NULL THEN 'enqueued' ELSE 'waiting' END, $2 FROM a";
    let res = sqlx::query(SQL)
        .bind(limit)
        .bind(instance_id)
        .execute(db)
        .await?;
    Ok(res.rows_affected())
}

/// The retries of [`retry_many`] as columns, one entry per job.
#[derive(Debug, Default)]
pub struct Retries {
    ids: Vec<i64>,
    attempts: Vec<i32>,
    /// `None`: at once, to `enqueued`.
    ats: Vec<Option<DateTime<Utc>>>,
    messages: Vec<String>,
}

impl Retries {
    pub fn push(&mut self, entry: JobEntry, at: Option<DateTime<Utc>>, message: String) {
        self.ids.push(entry.id);
        self.attempts.push(entry.attempt);
        self.ats.push(at);
        self.messages.push(message);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = JobEntry> + '_ {
        let zipped = self.ids.iter().zip(&self.attempts);
        zipped.map(|(&id, &attempt)| JobEntry { id, attempt })
    }
}

/// Puts jobs back for another attempt (`attempt + 1`) in one statement: to `enqueued` at once
/// (`at` is `None`) or to `scheduled` at `at`. Only the current attempt (`instance_id` +
/// `attempt`) may do it: returns the number of jobs put back.
pub async fn retry_many(
    db: impl PgExecutor<'_>,
    instance_id: &str,
    retries: &Retries,
) -> Result<u64, Error> {
    // `a` matches (id, attempt) as `results::processed_many` does
    const SQL: &str = "
    WITH input AS (
        SELECT * FROM unnest($2::bigint[], $3::int[], $4::timestamptz[], $5::text[]) AS t(id, attempt, at, message)
    ), a AS (
        DELETE FROM claimed AS c
        WHERE c.id = ANY($2::bigint[]) AND c.instance_id = $1
          AND c.attempt = ANY(ARRAY(SELECT ($3::int[])[p] FROM unnest(array_positions($2::bigint[], c.id)) AS p))
        RETURNING c.id, c.attempt, c.flow_key, c.priority
    ), e AS (
        INSERT INTO enqueued(id, attempt, priority)
        SELECT a.id, a.attempt + 1, a.priority FROM a INNER JOIN input AS i USING (id, attempt)
        WHERE i.at IS NULL AND a.flow_key IS NULL
    ), w AS (
        INSERT INTO waiting(id, attempt, flow_key, priority)
        SELECT a.id, a.attempt + 1, a.flow_key, a.priority FROM a INNER JOIN input AS i USING (id, attempt)
        WHERE i.at IS NULL AND a.flow_key IS NOT NULL
    ), s AS (
        INSERT INTO scheduled(id, at, attempt, flow_key, priority)
        SELECT a.id, i.at, a.attempt + 1, a.flow_key, a.priority FROM a INNER JOIN input AS i USING (id, attempt)
        WHERE i.at IS NOT NULL
    )
    INSERT INTO history(id, attempt, kind, instance_id, message)
    SELECT a.id, a.attempt + 1, 'retried', $1, i.message FROM a INNER JOIN input AS i USING (id, attempt)";
    let res = sqlx::query(SQL)
        .bind(instance_id)
        .bind(&retries.ids)
        .bind(&retries.attempts)
        .bind(&retries.ats)
        .bind(&retries.messages)
        .execute(db)
        .await?;
    Ok(res.rows_affected())
}

/// Renews by [`CLAIM_LEASE`] the leases of the jobs this instance still holds: `ids` and
/// `attempts` are the columns of [`crate::models::Held`].
/// A locked row is skipped: a later beat renews it.
pub async fn renew_leases(
    db: impl sqlx::PgExecutor<'_>,
    instance_id: &str,
    ids: &[i64],
    attempts: &[i32],
) -> Result<u64, Error> {
    const SQL: &str = "
    UPDATE claimed AS c SET until = clock_timestamp() + $4
    WHERE c.id = ANY(ARRAY(
        SELECT h.id FROM claimed AS h
        INNER JOIN unnest($2::bigint[], $3::int[]) AS u(id, attempt) ON h.id = u.id AND h.attempt = u.attempt
        WHERE h.instance_id = $1
        FOR UPDATE OF h SKIP LOCKED))";
    let res = sqlx::query(SQL)
        .bind(instance_id)
        .bind(ids)
        .bind(attempts)
        .bind(CLAIM_LEASE)
        .execute(db)
        .await?;
    Ok(res.rows_affected())
}

/// Releases up to `limit` jobs whose lease has ended (`attempt + 1`, so a late result of the
/// stuck attempt is rejected), whatever instance holds them.
pub async fn reap_expired_locks(
    db: impl PgExecutor<'_>,
    instance_id: &str,
    limit: i32,
) -> Result<u64, Error> {
    const SQL: &str = "
    WITH a AS (
        DELETE FROM claimed
        WHERE id = ANY(ARRAY(SELECT id FROM claimed WHERE until < now() ORDER BY until LIMIT $2 FOR UPDATE SKIP LOCKED))
        RETURNING id, attempt, flow_key, priority, instance_id
    ), b AS (
        INSERT INTO enqueued(id, attempt, priority) SELECT id, attempt + 1, priority FROM a WHERE flow_key IS NULL
    ), w AS (
        INSERT INTO waiting(id, attempt, flow_key, priority) SELECT id, attempt + 1, flow_key, priority FROM a WHERE flow_key IS NOT NULL
    )
    INSERT INTO history(id, attempt, kind, instance_id, message)
    SELECT id, attempt + 1, 'retried', $1, 'lock expired: ' || instance_id FROM a";
    let res = sqlx::query(SQL)
        .bind(instance_id)
        .bind(limit)
        .execute(db)
        .await?;
    Ok(res.rows_affected())
}

/// Promotes the waiting jobs of `flow_keys` into their free places (`promote_flows_v1`). Returns
/// the number of jobs moved and the flows skipped as locked by another transaction.
pub async fn promote_flows(
    db: impl PgExecutor<'_>,
    flow_keys: &[String],
) -> Result<(i32, Vec<String>), Error> {
    Ok(
        sqlx::query_as("SELECT o_moved, o_skipped FROM promote_flows_v1($1, $2)")
            .bind(flow_keys)
            .bind(PROMOTE_MAX)
            .fetch_one(db)
            .await?,
    )
}

/// Jobs per promotion transaction, whatever the concurrency of the flows: each is a delete, an
/// insert and a history row under the locks of its flows. The next batch takes the rest.
pub const PROMOTE_MAX: i32 = 1000;

/// Flows per promotion call, of the promoter and of the scheduler's pass: each holds an advisory
/// lock until the commit (`max_locks_per_transaction`).
pub const PROMOTE_FLOWS: i32 = 100;

/// The scheduler's pass over flows with waiting jobs (`promote_sweep_v1`): `enqueue_v1`, a run a
/// schedule takes back, raised limits, a refilled rate, keys a process lost. Returns the jobs moved.
pub async fn promote_sweep(db: impl PgExecutor<'_>, instance_id: &str) -> Result<i32, Error> {
    let moved = sqlx::query_scalar::<_, i32>("SELECT promote_sweep_v1($1, $2, $3)")
        .bind(instance_id)
        .bind(PROMOTE_FLOWS)
        .bind(PROMOTE_MAX)
        .fetch_one(db)
        .await?;
    Ok(moved)
}

/// Moves up to `$1` jobs of `enqueued` to `claimed` for `$2` with lease `$3`, in one statement. The jobs
/// without a flow go first when `$4`, those with one otherwise; the other class fills the rest.
/// Each class is a literal predicate of a partial index: `(flow_key IS NULL) = $4` folds to
/// `flow_key IS NOT NULL` in a custom plan, which the index of the expression does not match.
pub const CLAIM_SQL: &str = "
    WITH plain_first AS MATERIALIZED (
        SELECT e.id FROM enqueued AS e
        WHERE e.flow_key IS NULL
        ORDER BY e.priority DESC, e.attempt, e.id
        LIMIT CASE WHEN $4 THEN $1 ELSE 0 END
        FOR UPDATE SKIP LOCKED
    ), promoted AS MATERIALIZED (
        SELECT e.id FROM enqueued AS e
        WHERE e.flow_key IS NOT NULL
        ORDER BY e.priority DESC, e.attempt, e.id
        LIMIT $1 - (SELECT count(*) FROM plain_first)
        FOR UPDATE SKIP LOCKED
    ), plain_rest AS MATERIALIZED (
        SELECT e.id FROM enqueued AS e
        WHERE e.flow_key IS NULL
        ORDER BY e.priority DESC, e.attempt, e.id
        LIMIT CASE WHEN $4 THEN 0 ELSE $1 - (SELECT count(*) FROM promoted) END
        FOR UPDATE SKIP LOCKED
    ), b AS (
        DELETE FROM enqueued
        WHERE id = ANY(ARRAY(SELECT id FROM plain_first UNION ALL SELECT id FROM promoted
                             UNION ALL SELECT id FROM plain_rest))
        RETURNING id, attempt, flow_key, priority, at
    ), hist AS (
        INSERT INTO history(id, attempt, kind, instance_id)
        SELECT id, attempt, 'claimed', $2 FROM b
    ), c AS (
        INSERT INTO claimed(id, attempt, flow_key, priority, instance_id, until)
        SELECT id, attempt, flow_key, priority, $2, clock_timestamp() + $3 FROM b
    )
    SELECT j.id, j.meta, j.headers, j.body, j.schedule_id, j.key, j.scheduled_at, b.attempt,
           extract(epoch FROM now() - b.at)::float8 AS waited,
           CASE WHEN b.attempt = 0 AND j.scheduled_at <= now()
                THEN extract(epoch FROM now() - j.scheduled_at)::float8 END AS late,
           CASE WHEN b.flow_key IS NULL THEN NULL
                ELSE EXISTS (SELECT 1 FROM flows AS f WHERE f.flow_id = b.flow_key) END AS flow_declared
    FROM b
    INNER JOIN jobs AS j ON j.id = b.id
    ORDER BY b.priority DESC, b.attempt, b.id";

/// Claims up to `prefetch` enqueued jobs for `instance_id` ([`CLAIM_SQL`], lease [`CLAIM_LEASE`]).
/// Checks no flow: a job of a flow is in `enqueued` only once promoted.
pub async fn fetch_job_with_attempt(
    conn: &mut PgConnection,
    instance_id: &str,
    prefetch: i32,
) -> Result<Vec<JobWithAttempt>, Error> {
    let rows = sqlx::query(CLAIM_SQL)
        .bind(prefetch)
        .bind(instance_id)
        .bind(CLAIM_LEASE)
        // a coin, so that a backlog of one class does not starve the other
        .bind(fastrand::bool())
        .fetch_all(&mut *conn)
        .await?;
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        if let (Ok(waited), Ok(declared)) = (
            row.try_get("waited"),
            row.try_get::<Option<bool>, _>("flow_declared"),
        ) {
            let class = match declared {
                None => "none",
                Some(true) => "declared",
                Some(false) => "undeclared",
            };
            metrics()
                .job_queue_duration
                .record(waited, &[KeyValue::new("job.flow", class)]);
        }
        // a schedule run, its first attempt: a run now, one before its time and a retry are not late
        if let Ok(Some(late)) = row.try_get::<Option<f64>, _>("late") {
            metrics().schedule_lateness.record(late, &[]);
        }
        match JobWithAttempt::from_row(&row) {
            Ok(job) => jobs.push(job),
            // an unreadable job (a bad URL, say) fails alone, it must not hold the batch
            Err(err) => {
                let (Ok(id), Ok(attempt)) = (row.try_get("id"), row.try_get("attempt")) else {
                    tracing::error!("unreadable job without an id: {err:?}");
                    continue;
                };
                tracing::error!(job_id = id, "unreadable job: {err:?}");
                let result = JobResult::failed(attempt, Error::from(err));
                // if this fails too, the job stays claimed (the reaper frees it); the batch goes on
                _ = results::processed(&mut *conn, id, instance_id, &result, None)
                    .await
                    .inspect_err(|err| {
                        tracing::error!(job_id = id, "result of an unreadable job: {err:?}");
                    });
            }
        }
    }
    Ok(jobs)
}

/// What a user action did to a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionOutcome {
    Done,
    /// The job is not in a state the action applies to (running, already processed...).
    Conflict,
    NotFound,
}

async fn outcome(pool: &Pool<Postgres>, done: bool, job_id: i64) -> Result<ActionOutcome, Error> {
    if done {
        return Ok(ActionOutcome::Done);
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1)")
        .bind(job_id)
        .fetch_one(pool)
        .await?;
    Ok(if exists {
        ActionOutcome::Conflict
    } else {
        ActionOutcome::NotFound
    })
}

/// Cancels a pending job (scheduled, or enqueued and not running): it ends as `cancelled`.
/// A running or processed job is a conflict.
///
/// The callback uses the attempt actually removed from the queue and commits with the cancellation.
/// Only a user's cancel makes one: a run that its schedule takes back is not an outcome of the
/// job that anybody waits for. `taken_back` is `None` for a user's cancel, and for a schedule the
/// message of the history: the cancel makes no callback.
///
/// It waits for a locked job, unlike the other transitions: skipped while the scheduler or the
/// promoter moves it on, the run of a schedule just paused would still start. For 2 s, then an error.
///
/// `Freed(None)` when nothing was cancelled, otherwise the flows to promote: the job's when it
/// leaves `enqueued` (a freed place) and its callback's.
pub async fn cancel(
    conn: &mut sqlx::PgConnection,
    job_id: i64,
    instance_id: &str,
    taken_back: Option<&str>,
) -> Result<Freed, Error> {
    cancel_attempts_to(conn, job_id, instance_id, taken_back, i32::MAX).await
}

/// [`cancel`] of a job that has never started (attempt 0): its retry, like a running job, stays.
pub async fn cancel_unstarted(
    conn: &mut sqlx::PgConnection,
    job_id: i64,
    instance_id: &str,
    taken_back: Option<&str>,
) -> Result<Freed, Error> {
    cancel_attempts_to(conn, job_id, instance_id, taken_back, 0).await
}

/// [`cancel`] of the attempts up to `max_attempt`.
async fn cancel_attempts_to(
    conn: &mut sqlx::PgConnection,
    job_id: i64,
    instance_id: &str,
    taken_back: Option<&str>,
    max_attempt: i32,
) -> Result<Freed, Error> {
    const SQL_SOURCE: &str = "
    SELECT meta, key, schedule_id FROM jobs WHERE id = $1 AND meta ? 'callback'";
    // the timeout is set before the first row is locked: each delete reads it
    const SQL_CANCEL: &str = "
    WITH t AS MATERIALIZED (
        SELECT set_config('lock_timeout', '2s', true) AS set
    ), s AS (
        DELETE FROM scheduled WHERE id = $1 AND attempt <= $8 AND (SELECT set FROM t) IS NOT NULL RETURNING id, attempt
    ), e AS (
        DELETE FROM enqueued WHERE id = $1 AND attempt <= $8 AND (SELECT set FROM t) IS NOT NULL RETURNING id, attempt, flow_key
    ), w AS (
        DELETE FROM waiting WHERE id = $1 AND attempt <= $8 AND (SELECT set FROM t) IS NOT NULL RETURNING id, attempt
    ), c AS (
        SELECT id, attempt FROM s UNION ALL SELECT id, attempt FROM e UNION ALL SELECT id, attempt FROM w
    ), hist AS (
        INSERT INTO history(id, attempt, kind, instance_id, message)
        SELECT id, attempt, 'cancelled', $2, $7 FROM c
    ), p AS (
        INSERT INTO processed(id, attempt, instance_id, status)
        SELECT id, attempt, $2, 'cancelled' FROM c
        RETURNING id, attempt
    ), cb AS (
        INSERT INTO jobs(meta, headers, body, key, parent_id)
        SELECT $3::jsonb, $4::jsonb,
            CASE WHEN $3::jsonb->>'callback_as' = 'webhook' THEN
                convert_to(jsonb_set(convert_from($5::bytea, 'UTF8')::jsonb,
                    '{data,job,attempt}', to_jsonb(p.attempt))::text, 'UTF8')
            ELSE $5::bytea END,
            $6::text, p.id
        FROM p WHERE $3::jsonb IS NOT NULL
        RETURNING id, parent_id
    ), cbe AS (
        INSERT INTO enqueued(id, priority)
        SELECT cb.id, coalesce(($3::jsonb->>'priority')::int, 0) FROM cb WHERE $3::jsonb->>'flow_key' IS NULL
    ), cbw AS (
        INSERT INTO waiting(id, flow_key, priority)
        SELECT cb.id, $3::jsonb->>'flow_key', coalesce(($3::jsonb->>'priority')::int, 0) FROM cb WHERE $3::jsonb->>'flow_key' IS NOT NULL
    ), cbh AS (
        INSERT INTO history(id, attempt, kind, message)
        SELECT cb.id, 0, CASE WHEN $3::jsonb->>'flow_key' IS NULL THEN 'enqueued' ELSE 'waiting' END,
               'callback of #' || cb.parent_id FROM cb
    )
    SELECT e.flow_key FROM p LEFT JOIN e USING (id)";
    #[derive(sqlx::FromRow)]
    struct Source {
        meta: Json<serde_json::Value>,
        key: Option<String>,
        schedule_id: Option<String>,
    }
    let source = match taken_back {
        None => {
            sqlx::query_as::<_, Source>(SQL_SOURCE)
                .bind(job_id)
                .fetch_optional(&mut *conn)
                .await?
        }
        Some(_) => None,
    };
    let spawned = source.and_then(|source| {
        // an unreadable meta (by hand, another version): no callback, the job is still cancelled
        let meta: JobMeta = serde_json::from_value(source.meta.0)
            .inspect_err(|err| tracing::warn!(job_id, "cancel: no callback, the meta: {err}"))
            .ok()?;
        // SQL puts the removed attempt into the webhook; a cancel has no trace of an attempt
        JobOutcome {
            id: job_id,
            key: source.key.as_deref(),
            schedule_id: source.schedule_id.as_deref(),
            meta: &meta,
            result: &JobResult::cancelled(0),
            trace: None,
        }
        // no response, no link
        .callback(None)
    });
    // a promotion in flight moved the job on: again with a new snapshot
    for _ in 0..3 {
        let cancelled = sqlx::query_scalar::<_, Option<String>>(SQL_CANCEL)
            .bind(job_id)
            .bind(instance_id)
            .bind(spawned.as_ref().map(|job| Json(&job.meta)))
            .bind(spawned.as_ref().map(|job| Json(&job.headers)))
            .bind(spawned.as_ref().and_then(JobCreate::body_bytes))
            .bind(spawned.as_ref().and_then(|job| job.key.as_deref()))
            .bind(taken_back.unwrap_or("cancelled by a user"))
            .bind(max_attempt)
            .fetch_optional(&mut *conn)
            .await?;
        if let Some(flow) = cancelled {
            let callback = spawned.as_ref().and_then(|job| job.meta.flow_key.as_ref());
            return Ok(Freed(Some(
                flow.into_iter()
                    .chain(callback.map(|key| key.as_str().to_owned()))
                    .collect(),
            )));
        }
    }
    Ok(Freed(None))
}

/// Flows a write gave a job or a place to: the caller hands them to the promoter
/// (`AppState::wake_promoter`) or says why the scheduler's pass takes them. Not an `Option` of
/// it: `#[must_use]` does not reach through one.
#[derive(Debug)]
#[must_use = "hand the flows to the promoter, or say why the scheduler's pass takes them"]
pub struct Freed(pub Option<Vec<String>>);

/// A job that a user acts on, as they saw it.
#[derive(Debug, Clone, Copy)]
pub struct Seen {
    pub id: i64,
    /// The attempt they saw: the action skips the job once it went on to another. `None`: any.
    pub attempt: Option<i32>,
}

impl Seen {
    pub const fn any_attempt(id: i64) -> Self {
        Seen { id, attempt: None }
    }

    /// The two arrays of `unnest`.
    fn columns(jobs: &[Seen]) -> (Vec<i64>, Vec<Option<i32>>) {
        jobs.iter().map(|job| (job.id, job.attempt)).unzip()
    }
}

/// What a user action on several jobs did.
#[derive(Debug, Default)]
#[must_use = "hand it to AppState::wake_moved: the moved jobs wait for a worker or for a place"]
pub struct Moved {
    pub count: u64,
    /// The flows to promote.
    pub flows: Vec<String>,
}

impl Moved {
    /// A row per job, with its flow.
    fn of(rows: Vec<Option<String>>) -> Self {
        Moved {
            count: rows.len() as u64,
            flows: rows.into_iter().flatten().collect(),
        }
    }
}

/// [`cancel`] by a user; with the flows to promote.
pub async fn cancel_job(
    pool: &Pool<Postgres>,
    job_id: i64,
    instance_id: &str,
) -> Result<(ActionOutcome, Vec<String>), Error> {
    let Freed(flows) = {
        let mut conn = pool.acquire().await?;
        cancel(&mut conn, job_id, instance_id, None).await?
    };
    let outcome = outcome(pool, flows.is_some(), job_id).await?;
    Ok((outcome, flows.unwrap_or_default()))
}

/// [`cancel`] of each of the jobs by a user.
/// Each is a statement of its own (its callback is made of its own request): an error stops at
/// its job, and comes with what was cancelled before it.
pub async fn cancel_jobs(
    pool: &Pool<Postgres>,
    jobs: &[Seen],
    instance_id: &str,
) -> (Moved, Result<(), Error>) {
    let mut moved = Moved::default();
    let ended = async {
        let mut conn = pool.acquire().await?;
        for job in jobs {
            // the attempts only grow: up to the one seen is that one
            let max_attempt = job.attempt.unwrap_or(i32::MAX);
            // none: it started or ended meanwhile
            let Freed(flows) =
                cancel_attempts_to(&mut conn, job.id, instance_id, None, max_attempt).await?;
            if let Some(flows) = flows {
                moved.count += 1;
                moved.flows.extend(flows);
            }
        }
        Ok(())
    }
    .await;
    (moved, ended)
}

/// Runs a `scheduled` job (a delay, a retry, a run of a schedule) now, with the same attempt.
/// With the flow to promote, the job's: it still waits for a place.
pub async fn run_job_now(
    pool: &Pool<Postgres>,
    job_id: i64,
    instance_id: &str,
) -> Result<(ActionOutcome, Vec<String>), Error> {
    let Moved { count, flows } =
        run_jobs_now(pool, &[Seen::any_attempt(job_id)], instance_id).await?;
    let outcome = outcome(pool, count > 0, job_id).await?;
    Ok((outcome, flows))
}

/// [`run_job_now`] of those of the jobs that are `scheduled`.
pub async fn run_jobs_now(
    pool: &Pool<Postgres>,
    jobs: &[Seen],
    instance_id: &str,
) -> Result<Moved, Error> {
    // a locked row is being promoted or cancelled: skipped, not waited for
    const SQL: &str = "
    WITH s AS (
        DELETE FROM scheduled
        WHERE id = ANY(ARRAY(
            SELECT s.id FROM scheduled AS s INNER JOIN unnest($1::bigint[], $3::int[]) AS seen(id, attempt) ON seen.id = s.id
            WHERE s.attempt = coalesce(seen.attempt, s.attempt) FOR UPDATE OF s SKIP LOCKED
        ))
        RETURNING id, attempt, least(at, now()) AS at, flow_key, priority
    ), e AS (
        INSERT INTO enqueued(id, attempt, at, priority) SELECT id, attempt, at, priority FROM s WHERE flow_key IS NULL
    ), w AS (
        INSERT INTO waiting(id, attempt, at, flow_key, priority) SELECT id, attempt, at, flow_key, priority FROM s WHERE flow_key IS NOT NULL
    ), h AS (
        INSERT INTO history(id, attempt, kind, instance_id, message)
        SELECT id, attempt, CASE WHEN flow_key IS NULL THEN 'enqueued' ELSE 'waiting' END, $2, 'run now by a user' FROM s
    )
    SELECT flow_key FROM s";
    let (ids, attempts) = Seen::columns(jobs);
    let moved = sqlx::query_scalar::<_, Option<String>>(SQL)
        .bind(ids)
        .bind(instance_id)
        .bind(attempts)
        .fetch_all(pool)
        .await?;
    Ok(Moved::of(moved))
}

/// Runs a processed job (completed, failed or cancelled) once more, now.
/// The attempt number goes on (it fences the attempts), so the retry policy is not restarted.
/// With the flow to promote, the job's.
pub async fn requeue_job(
    pool: &Pool<Postgres>,
    job_id: i64,
    instance_id: &str,
) -> Result<(ActionOutcome, Vec<String>), Error> {
    let any = [
        JobStatus::Completed,
        JobStatus::Failed,
        JobStatus::Cancelled,
    ];
    let Moved { count, flows } =
        requeue_jobs(pool, &[Seen::any_attempt(job_id)], &any, instance_id).await?;
    let outcome = outcome(pool, count > 0, job_id).await?;
    Ok((outcome, flows))
}

/// [`requeue_job`] of those of the jobs that ended in one of `statuses`.
pub async fn requeue_jobs(
    pool: &Pool<Postgres>,
    jobs: &[Seen],
    statuses: &[JobStatus],
    instance_id: &str,
) -> Result<Moved, Error> {
    // a locked row is being retried or deleted: skipped, not waited for
    const SQL: &str = "
    WITH p AS (
        DELETE FROM processed WHERE id = ANY(ARRAY(
            SELECT p.id FROM processed AS p INNER JOIN unnest($1::bigint[], $4::int[]) AS seen(id, attempt) ON seen.id = p.id
            WHERE p.attempt = coalesce(seen.attempt, p.attempt) AND p.status = ANY($3) FOR UPDATE OF p SKIP LOCKED
        )) RETURNING id, attempt
    ), j AS (
        SELECT p.id, p.attempt + 1 AS attempt, j.meta->>'flow_key' AS flow_key,
               coalesce((j.meta->>'priority')::int, 0) AS priority
        FROM p INNER JOIN jobs AS j ON j.id = p.id
    ), e AS (
        INSERT INTO enqueued(id, attempt, priority) SELECT id, attempt, priority FROM j WHERE flow_key IS NULL
    ), w AS (
        INSERT INTO waiting(id, attempt, flow_key, priority) SELECT id, attempt, flow_key, priority FROM j WHERE flow_key IS NOT NULL
    ), h AS (
        INSERT INTO history(id, attempt, kind, instance_id, message)
        SELECT id, attempt, CASE WHEN flow_key IS NULL THEN 'enqueued' ELSE 'waiting' END, $2, 'retried by a user' FROM j
    )
    SELECT flow_key FROM j";
    let (ids, attempts) = Seen::columns(jobs);
    let requeued = sqlx::query_scalar::<_, Option<String>>(SQL)
        .bind(ids)
        .bind(instance_id)
        .bind(statuses.iter().map(|s| s.as_str()).collect::<Vec<_>>())
        .bind(attempts)
        .fetch_all(pool)
        .await?;
    Ok(Moved::of(requeued))
}

/// Those of the jobs that are not of a schedule: neither a run of its rule nor a run now.
pub async fn without_runs(pool: &Pool<Postgres>, mut jobs: Vec<Seen>) -> Result<Vec<Seen>, Error> {
    let (ids, _) = Seen::columns(&jobs);
    let left: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM jobs WHERE id = ANY($1) AND schedule_id IS NULL")
            .bind(ids)
            .fetch_all(pool)
            .await?;
    jobs.retain(|job| left.contains(&job.id));
    Ok(jobs)
}
