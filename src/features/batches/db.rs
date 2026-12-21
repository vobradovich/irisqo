use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection, PgExecutor, Pool, Postgres, QueryBuilder, types::Json};

use super::webhook::BatchOutcome;
use crate::{
    db::jobview::JobStatus,
    models::{Error, JobCallback, JobCreate, JobKey, ParamError, Stored},
};

/// `batches.meta`: the callback and the trace of the request that made the batch.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchMeta {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub callback: Option<JobCallback>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub traceparent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tracestate: Option<String>,
}

/// To show: one that cannot be read is empty, as [`JobMeta`](crate::models::JobMeta); the finish logs why.
impl From<Json<serde_json::Value>> for BatchMeta {
    fn from(stored: Json<serde_json::Value>) -> Self {
        serde_json::from_value(stored.0).unwrap_or_default()
    }
}

/// A batch to create: its jobs are valid.
#[derive(Debug, Clone)]
pub struct BatchCreate {
    pub key: Option<JobKey>,
    pub meta: BatchMeta,
    pub jobs: Vec<JobCreate>,
}

/// The answer to a new batch.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BatchCreateRow {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The jobs in the order of the request; of an existing batch, the ones still kept.
    pub job_ids: Vec<i64>,
}

/// Creates the batch with its jobs in one transaction, or returns the existing one with its key.
/// A key of a job that another job has refuses all of it.
pub async fn create(
    conn: &mut PgConnection,
    batch: &BatchCreate,
    instance_id: &str,
) -> Result<(BatchCreateRow, Stored), Error> {
    match try_create(conn, batch, instance_id).await {
        // a transaction of SQL (the outbox) took the same job keys in another order: it has them now
        Err(Error::DbError(sqlx::Error::Database(err)))
            if err.code().as_deref() == Some("40P01") =>
        {
            try_create(conn, batch, instance_id).await
        }
        res => res,
    }
}

async fn try_create(
    conn: &mut PgConnection,
    batch: &BatchCreate,
    instance_id: &str,
) -> Result<(BatchCreateRow, Stored), Error> {
    // a key held by an open transaction must not keep the connection for long; `SET LOCAL`: PgBouncer
    // refuses options of the connection. The lock: over `deadlock_timeout` (1 s), to tell a deadlock
    // from a wait; the statement: it waits for many keys
    const BEGIN: &str = "BEGIN; SET LOCAL lock_timeout = '2s'; SET LOCAL statement_timeout = '5s'";
    const SQL_BATCH: &str = "
    INSERT INTO batches(key, meta, total) VALUES ($1, $2, $3)
    ON CONFLICT (key) WHERE key IS NOT NULL DO NOTHING RETURNING id";
    const SQL_EXISTING: &str = "SELECT id FROM batches WHERE key = $1";
    // the ids go in the order of the request, the inserts in the order of the keys: two batches with
    // the same keys wait for each other one way only, never in a deadlock
    const SQL_JOBS: &str = "
    WITH input AS MATERIALIZED (
        SELECT nextval('jobs_id_seq') AS id, t.* FROM (
            SELECT * FROM UNNEST($2::jsonb[], $3::jsonb[], $4::bytea[], $5::text[], $6::timestamptz[], $7::text[], $8::int[])
                WITH ORDINALITY AS t(meta, headers, body, key, at, flow_key, priority, ord)
            ORDER BY ord
        ) AS t
    ), a AS (
        INSERT INTO jobs(id, meta, headers, body, key, batch_id)
        SELECT i.id, i.meta, i.headers, i.body, i.key, $1 FROM input AS i ORDER BY i.key, i.id
        ON CONFLICT (key) WHERE key IS NOT NULL DO NOTHING
        RETURNING id
    ), b AS (
        SELECT i.id, i.at, i.flow_key, i.priority FROM a INNER JOIN input AS i USING (id)
    ), s AS (
        INSERT INTO scheduled(id, at, flow_key, priority)
        SELECT id, at, flow_key, priority FROM b WHERE at IS NOT NULL
    ), e AS (
        INSERT INTO enqueued(id, priority)
        SELECT id, priority FROM b WHERE at IS NULL AND flow_key IS NULL
    ), w AS (
        INSERT INTO waiting(id, flow_key, priority)
        SELECT id, flow_key, priority FROM b WHERE at IS NULL AND flow_key IS NOT NULL
    ), h AS (
        INSERT INTO history(id, attempt, kind, instance_id)
        SELECT id, 0, CASE WHEN at IS NOT NULL THEN 'scheduled' WHEN flow_key IS NULL THEN 'enqueued' ELSE 'waiting' END, $9
        FROM b
    )
    SELECT id FROM a ORDER BY id";
    let jobs = &batch.jobs;
    let total = i32::try_from(jobs.len()).map_err(|_| Error::TooManyJobs(jobs.len()))?;
    // a key taken when the insert looks and gone when the select does (deleted): once more
    loop {
        let mut tx = conn.begin_with(BEGIN).await?;
        let id = sqlx::query_scalar::<_, i64>(SQL_BATCH)
            .bind(batch.key.as_deref())
            .bind(Json(&batch.meta))
            .bind(total)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(id) = id else {
            let existing = sqlx::query_scalar::<_, i64>(SQL_EXISTING)
                .bind(batch.key.as_deref())
                .fetch_optional(&mut *tx)
                .await?;
            let Some(id) = existing else { continue };
            let row = BatchCreateRow {
                id,
                key: batch.key.clone().map(String::from),
                job_ids: job_ids(&mut *tx, id).await?,
            };
            return Ok((row, Stored::EXISTING));
        };
        let job_ids = sqlx::query_scalar::<_, i64>(SQL_JOBS)
            .bind(id)
            .bind(jobs.iter().map(|j| Json(&j.meta)).collect::<Vec<_>>())
            .bind(jobs.iter().map(|j| Json(&j.headers)).collect::<Vec<_>>())
            .bind(jobs.iter().map(JobCreate::body_bytes).collect::<Vec<_>>())
            .bind(jobs.iter().map(|j| j.key.as_deref()).collect::<Vec<_>>())
            .bind(jobs.iter().map(|j| j.at).collect::<Vec<_>>())
            .bind(
                jobs.iter()
                    .map(|j| j.meta.flow_key.as_ref().map(|key| key.as_str()))
                    .collect::<Vec<_>>(),
            )
            .bind(
                jobs.iter()
                    .map(|j| j.meta.priority.unwrap_or(0))
                    .collect::<Vec<_>>(),
            )
            .bind(instance_id)
            .fetch_all(&mut *tx)
            .await?;
        if job_ids.len() == jobs.len() {
            tx.commit().await?;
            let key = batch.key.clone().map(String::from);
            return Ok((BatchCreateRow { id, key, job_ids }, Stored::NEW));
        }
        tx.rollback().await?;
        let taken = taken_keys(&mut *conn, jobs).await?;
        if !taken.is_empty() {
            return Err(Error::KeysTaken(taken));
        }
    }
}

/// The jobs of a batch, in the order they were given.
async fn job_ids(db: impl PgExecutor<'_>, batch_id: i64) -> Result<Vec<i64>, Error> {
    const SQL: &str = "SELECT id FROM jobs WHERE batch_id = $1 ORDER BY id";
    Ok(sqlx::query_scalar(SQL).bind(batch_id).fetch_all(db).await?)
}

/// An error for every job whose key another job has.
async fn taken_keys(db: impl PgExecutor<'_>, jobs: &[JobCreate]) -> Result<Vec<ParamError>, Error> {
    const SQL: &str = "
    SELECT t.ord - 1, j.id FROM UNNEST($1::text[]) WITH ORDINALITY AS t(key, ord)
    INNER JOIN jobs AS j ON j.key = t.key ORDER BY t.ord";
    let taken = sqlx::query_as::<_, (i64, i64)>(SQL)
        .bind(jobs.iter().map(|j| j.key.as_deref()).collect::<Vec<_>>())
        .fetch_all(db)
        .await?;
    Ok(taken
        .into_iter()
        .map(|(index, id)| {
            ParamError::new(
                format!("jobs[{index}].key"),
                format!("is the key of job {id}"),
            )
        })
        .collect())
}

/// How the jobs of a batch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct Counts {
    pub completed: i32,
    pub failed: i32,
    pub cancelled: i32,
}

impl Counts {
    pub const fn ended(self) -> i32 {
        self.completed + self.failed + self.cancelled
    }
}

/// A batch with its counters: of the moment it finished, or of now while it is open.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct Batch {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Absent while the batch is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    /// The jobs it was created with.
    pub total: i32,
    pub completed: i32,
    pub failed: i32,
    pub cancelled: i32,
    /// Deleted by hand before the batch finished.
    pub deleted: i32,
    /// Not ended yet, the running ones too.
    pub remaining: i32,
    /// Every job completed; absent while the batch is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub succeeded: Option<bool>,
    /// The request made when the batch finishes; the values of its headers are hidden.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback: Option<JobCallback>,
    /// The job that delivers the callback, kept after that job is deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_job_id: Option<i64>,
}

impl crate::models::Cursor for Batch {
    type Cursor = i64;

    fn cursor(&self) -> i64 {
        self.id
    }
}

/// A row of `batches`, with its jobs counted while it is open.
#[derive(sqlx::FromRow)]
struct BatchRow {
    id: i64,
    key: Option<String>,
    created_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
    #[sqlx(try_from = "Json<serde_json::Value>")]
    meta: BatchMeta,
    total: i32,
    callback_job_id: Option<i64>,
    #[sqlx(flatten)]
    counts: Counts,
    /// The jobs still there, of an open batch.
    jobs: i32,
}

impl From<BatchRow> for Batch {
    fn from(row: BatchRow) -> Self {
        let ended = row.counts.ended();
        let finished = row.finished_at.is_some();
        let deleted = row.total - if finished { ended } else { row.jobs };
        Batch {
            id: row.id,
            key: row.key,
            created_at: row.created_at,
            finished_at: row.finished_at,
            total: row.total,
            completed: row.counts.completed,
            failed: row.counts.failed,
            cancelled: row.counts.cancelled,
            deleted,
            remaining: row.total - ended - deleted,
            succeeded: finished.then_some(row.counts.completed == row.total),
            callback: row.meta.callback.map(JobCallback::shown),
            callback_job_id: row.callback_job_id,
        }
    }
}

/// Which batches a list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, utoipa::ToSchema)]
#[schema(rename_all = "snake_case")]
pub enum BatchState {
    /// Some of the jobs have not ended.
    Open,
    Finished,
}

impl BatchState {
    pub const ALL: [BatchState; 2] = [BatchState::Open, BatchState::Finished];

    pub const fn as_str(self) -> &'static str {
        match self {
            BatchState::Open => "open",
            BatchState::Finished => "finished",
        }
    }
}

/// One batch, by what names it.
#[derive(Debug, Clone, Copy)]
pub enum Find<'a> {
    Id(i64),
    Key(&'a str),
    /// A number typed in a search: it may be either.
    KeyOrId(&'a str, i64),
}

#[derive(Debug, Clone)]
pub struct BatchQuery<'a> {
    pub state: Option<BatchState>,
    pub find: Option<Find<'a>>,
    /// Keyset paging: the batches with a smaller id.
    pub before: Option<i64>,
    pub limit: i32,
}

/// Newest first; only the open ones of the page are counted.
pub async fn list(pool: &Pool<Postgres>, query: &BatchQuery<'_>) -> Result<Vec<Batch>, Error> {
    // each filter is in the text of its own query: the plan of one reads its index
    let mut sql = QueryBuilder::<Postgres>::new(
        "SELECT b.id, b.key, b.created_at, b.finished_at, b.meta, b.total, b.callback_job_id,
            coalesce(b.completed, n.completed) AS completed, coalesce(b.failed, n.failed) AS failed,
            coalesce(b.cancelled, n.cancelled) AS cancelled, n.jobs
        FROM (SELECT * FROM batches WHERE true",
    );
    sql.push(match query.state {
        None => "",
        Some(BatchState::Open) => " AND finished_at IS NULL",
        Some(BatchState::Finished) => " AND finished_at IS NOT NULL",
    });
    match query.find {
        None => {}
        Some(Find::Id(id)) => {
            sql.push(" AND id = ").push_bind(id);
        }
        Some(Find::Key(key)) => {
            sql.push(" AND key = ").push_bind(key);
        }
        Some(Find::KeyOrId(key, id)) => {
            sql.push(" AND (key = ").push_bind(key);
            sql.push(" OR id = ").push_bind(id).push(")");
        }
    }
    if let Some(before) = query.before {
        sql.push(" AND id < ").push_bind(before);
    }
    sql.push(" ORDER BY id DESC LIMIT ").push_bind(query.limit);
    sql.push(
        ") AS b CROSS JOIN LATERAL (
            SELECT count(*)::int AS jobs,
                (count(*) FILTER (WHERE p.status = 'completed'))::int AS completed,
                (count(*) FILTER (WHERE p.status = 'failed'))::int AS failed,
                (count(*) FILTER (WHERE p.status = 'cancelled'))::int AS cancelled
            FROM jobs AS j LEFT JOIN processed AS p ON p.id = j.id
            WHERE b.finished_at IS NULL AND j.batch_id = b.id
        ) AS n ORDER BY b.id DESC",
    );
    let rows = sql.build_query_as::<BatchRow>().fetch_all(pool).await?;
    Ok(rows.into_iter().map(Batch::from).collect())
}

pub async fn get(pool: &Pool<Postgres>, id: i64) -> Result<Option<Batch>, Error> {
    let query = BatchQuery {
        state: None,
        find: Some(Find::Id(id)),
        before: None,
        limit: 1,
    };
    Ok(list(pool, &query).await?.pop())
}

/// The oldest open batch after `after` whose jobs have all ended.
pub async fn next_ended(db: impl PgExecutor<'_>, after: i64) -> Result<Option<i64>, Error> {
    // the newest job usually ends last: most open batches are told by one probe.
    // `OFFSET 0` keeps that order, and probes `processed` per job, never a hash of the whole table
    const SQL: &str = "
    SELECT b.id FROM batches AS b
    WHERE b.finished_at IS NULL AND b.id > $1
        AND NOT EXISTS (
            SELECT 1 FROM jobs AS j
            WHERE j.batch_id = b.id AND NOT EXISTS (SELECT 1 FROM processed AS p WHERE p.id = j.id OFFSET 0)
            ORDER BY j.id DESC OFFSET 0)
    ORDER BY b.id LIMIT 1";
    Ok(sqlx::query_scalar(SQL)
        .bind(after)
        .fetch_optional(db)
        .await?)
}

/// A job of a batch that did not complete.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UnsuccessfulJob {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub key: Option<String>,
    /// `failed` or `cancelled`.
    #[schema(value_type = String, example = "failed")]
    pub status: JobStatus,
}

/// The callback job that finishing a batch queued.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "wake what takes the callback"]
pub enum QueuedCallback {
    /// The batch has none, or it did not finish.
    None,
    Enqueued,
    /// It waits for a place in this flow.
    Waiting(String),
}

/// Finishes the batch when all its jobs have ended, and queues its callback, in one transaction.
/// It does nothing when the batch is open still, finished already, or another instance is at it.
pub async fn finish(
    conn: &mut PgConnection,
    id: i64,
    public_url: Option<&url::Url>,
) -> Result<QueuedCallback, Error> {
    const SQL_TAKE: &str = "
    SELECT key, created_at, meta, total, now() AS now FROM batches
    WHERE id = $1 AND finished_at IS NULL
    FOR UPDATE SKIP LOCKED";
    // a statement of its own: its snapshot is taken after the lock, and it is the end of the batch
    const SQL_COUNT: &str = "
    SELECT count(*)::int AS jobs,
        (count(*) FILTER (WHERE p.status = 'completed'))::int AS completed,
        (count(*) FILTER (WHERE p.status = 'failed'))::int AS failed,
        (count(*) FILTER (WHERE p.status = 'cancelled'))::int AS cancelled,
        coalesce(jsonb_agg(jsonb_strip_nulls(jsonb_build_object('id', j.id, 'key', j.key, 'status', p.status))
                           ORDER BY j.id)
                     FILTER (WHERE p.status <> 'completed'), '[]') AS unsuccessful
    FROM jobs AS j LEFT JOIN processed AS p ON p.id = j.id
    WHERE j.batch_id = $1";
    const SQL_FINISH: &str = "
    WITH cb AS (
        INSERT INTO jobs(meta, headers, body, key)
        SELECT $5::jsonb, $6::jsonb, $7::bytea, $8::text WHERE $5::jsonb IS NOT NULL
        RETURNING id
    ), cbe AS (
        INSERT INTO enqueued(id, priority) SELECT id, $10 FROM cb WHERE $9::text IS NULL
    ), cbw AS (
        INSERT INTO waiting(id, flow_key, priority) SELECT id, $9, $10 FROM cb WHERE $9::text IS NOT NULL
    ), cbh AS (
        INSERT INTO history(id, attempt, kind, message)
        SELECT id, 0, CASE WHEN $9::text IS NULL THEN 'enqueued' ELSE 'waiting' END, 'callback of batch ' || $1 FROM cb
    )
    UPDATE batches SET finished_at = now(), completed = $2, failed = $3, cancelled = $4,
        callback_job_id = (SELECT id FROM cb)
    WHERE id = $1";
    #[derive(sqlx::FromRow)]
    struct Taken {
        key: Option<String>,
        created_at: DateTime<Utc>,
        meta: Json<serde_json::Value>,
        total: i32,
        now: DateTime<Utc>,
    }
    #[derive(sqlx::FromRow)]
    struct Counted {
        jobs: i32,
        #[sqlx(flatten)]
        counts: Counts,
        unsuccessful: Json<Vec<UnsuccessfulJob>>,
    }
    let mut tx = conn.begin().await?;
    let Some(batch) = sqlx::query_as::<_, Taken>(SQL_TAKE)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Ok(QueuedCallback::None);
    };
    let counted = sqlx::query_as::<_, Counted>(SQL_COUNT)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let counts = counted.counts;
    if counts.ended() < counted.jobs {
        return Ok(QueuedCallback::None);
    }
    // an unreadable meta (by hand, another version): no callback, the batch still finishes
    let meta = serde_json::from_value::<BatchMeta>(batch.meta.0)
        .inspect_err(|err| tracing::warn!(batch_id = id, "no callback, the meta: {err}"))
        .unwrap_or_default();
    let outcome = BatchOutcome {
        id,
        key: batch.key.as_deref(),
        created_at: batch.created_at,
        finished_at: batch.now,
        total: batch.total,
        counts,
        unsuccessful: &counted.unsuccessful.0,
    };
    let callback = outcome.callback(&meta, public_url);
    let callback = callback.as_ref();
    let flow_key = callback.and_then(|c| c.meta.flow_key.as_ref());
    sqlx::query(SQL_FINISH)
        .bind(id)
        .bind(counts.completed)
        .bind(counts.failed)
        .bind(counts.cancelled)
        .bind(callback.map(|c| Json(&c.meta)))
        .bind(callback.map(|c| Json(&c.headers)))
        .bind(callback.and_then(JobCreate::body_bytes))
        .bind(callback.and_then(|c| c.key.as_deref()))
        .bind(flow_key.map(|key| key.as_str()))
        .bind(callback.and_then(|c| c.meta.priority).unwrap_or(0))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::debug!(batch_id = id, "finished batch");
    Ok(match (callback, flow_key) {
        (None, _) => QueuedCallback::None,
        (Some(_), None) => QueuedCallback::Enqueued,
        (Some(_), Some(key)) => QueuedCallback::Waiting(key.as_str().to_owned()),
    })
}
