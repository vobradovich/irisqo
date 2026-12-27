//! Read model of the jobs for the UI and the API: a job's state is the table it is in
//! (`scheduled`, `waiting`, `enqueued`, `claimed`, `processed`), refined by its retry.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgExecutor, Pool, Postgres};

use crate::models::{Error, JobKey, JobMeta};

/// The state of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Scheduled,
    Retrying,
    Waiting,
    Enqueued,
    Processing,
    Completed,
    Failed,
    Cancelled,
    /// In none of the tables.
    Unknown,
}

// `KNOWN` is `ALL` without its last, `Unknown`: a status added after it breaks the build
const _: () = assert!(matches!(JobStatus::ALL, [.., JobStatus::Unknown]));

impl JobStatus {
    /// Every state a job can be shown in.
    pub const ALL: [JobStatus; 9] = [
        JobStatus::Scheduled,
        JobStatus::Retrying,
        JobStatus::Waiting,
        JobStatus::Enqueued,
        JobStatus::Processing,
        JobStatus::Completed,
        JobStatus::Failed,
        JobStatus::Cancelled,
        JobStatus::Unknown,
    ];

    /// Every state a job can be shown in.
    pub const KNOWN: &[JobStatus] = Self::ALL.split_at(8).0;

    pub const fn as_str(self) -> &'static str {
        match self {
            JobStatus::Scheduled => "scheduled",
            JobStatus::Retrying => "retrying",
            JobStatus::Waiting => "waiting",
            JobStatus::Enqueued => "enqueued",
            JobStatus::Processing => "processing",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
            JobStatus::Unknown => "unknown",
        }
    }

    /// What the UI shows.
    pub const fn label(self) -> &'static str {
        match self {
            JobStatus::Scheduled => "Scheduled",
            JobStatus::Retrying => "Retrying",
            JobStatus::Waiting => "Waiting",
            JobStatus::Enqueued => "Enqueued",
            JobStatus::Processing => "Processing",
            JobStatus::Completed => "Completed",
            JobStatus::Failed => "Failed",
            JobStatus::Cancelled => "Cancelled",
            JobStatus::Unknown => "Unknown",
        }
    }

    /// Waiting for its turn: not started yet.
    pub const fn is_pending(self) -> bool {
        matches!(
            self,
            JobStatus::Scheduled | JobStatus::Retrying | JobStatus::Waiting | JobStatus::Enqueued
        )
    }

    /// Waiting for its time: it can run now.
    pub const fn is_scheduled(self) -> bool {
        matches!(self, JobStatus::Scheduled | JobStatus::Retrying)
    }

    pub const fn is_processed(self) -> bool {
        matches!(
            self,
            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
        )
    }
}

impl From<String> for JobStatus {
    fn from(value: String) -> Self {
        Self::ALL
            .into_iter()
            .find(|s| s.as_str() == value)
            .unwrap_or(JobStatus::Unknown)
    }
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which jobs a list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFilter {
    /// scheduled, retrying, waiting, enqueued or processing
    #[default]
    Active,
    Only(JobStatus),
    All,
}

impl StatusFilter {
    pub const ALL: [StatusFilter; 10] = [
        StatusFilter::Active,
        StatusFilter::Only(JobStatus::Scheduled),
        StatusFilter::Only(JobStatus::Retrying),
        StatusFilter::Only(JobStatus::Waiting),
        StatusFilter::Only(JobStatus::Enqueued),
        StatusFilter::Only(JobStatus::Processing),
        StatusFilter::Only(JobStatus::Completed),
        StatusFilter::Only(JobStatus::Failed),
        StatusFilter::Only(JobStatus::Cancelled),
        StatusFilter::All,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            StatusFilter::Active => "active",
            StatusFilter::Only(status) => status.as_str(),
            StatusFilter::All => "all",
        }
    }

    /// What the UI shows.
    pub const fn label(self) -> &'static str {
        match self {
            StatusFilter::Active => "Active",
            StatusFilter::Only(status) => status.label(),
            StatusFilter::All => "All",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == value)
    }
}

/// Where a job comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, utoipa::ToSchema)]
#[schema(rename_all = "snake_case")]
pub enum SourceFilter {
    #[default]
    Any,
    /// A run of a schedule.
    Schedule,
    /// The callback of another job or of a batch.
    Callbacks,
    /// Neither a run of a schedule nor a callback.
    Direct,
}

impl SourceFilter {
    pub const ALL: [SourceFilter; 4] = [
        SourceFilter::Any,
        SourceFilter::Schedule,
        SourceFilter::Callbacks,
        SourceFilter::Direct,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            SourceFilter::Any => "any",
            SourceFilter::Schedule => "schedule",
            SourceFilter::Callbacks => "callbacks",
            SourceFilter::Direct => "direct",
        }
    }

    /// What the UI shows.
    pub const fn label(self) -> &'static str {
        match self {
            SourceFilter::Any => "Any",
            SourceFilter::Schedule => "Schedule runs",
            SourceFilter::Callbacks => "Callbacks",
            SourceFilter::Direct => "Direct",
        }
    }

    /// In the text of the query, not a parameter: any plan of it reads the index of the callbacks.
    const fn condition(self) -> &'static str {
        match self {
            SourceFilter::Any => "",
            SourceFilter::Schedule => "AND j.schedule_id IS NOT NULL",
            SourceFilter::Callbacks => "AND j.meta ? 'callback_as'",
            SourceFilter::Direct => "AND j.schedule_id IS NULL AND NOT j.meta ? 'callback_as'",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == value)
    }
}

impl utoipa::PartialSchema for StatusFilter {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::Schema> {
        utoipa::openapi::ObjectBuilder::new()
            .schema_type(utoipa::openapi::Type::String)
            .enum_values(Some(Self::ALL.map(Self::as_str)))
            .into()
    }
}

impl utoipa::ToSchema for StatusFilter {}

/// A search by a part of the URL reads this many job ids back from where the page starts: a
/// match nowhere costs a window, not the whole of `jobs`. The next window is a page away.
pub const SEARCH_WINDOW: i64 = 200_000;
/// The deadline of a list that may read much to find little: a search, a source among finished jobs.
const LIST_DEADLINE: &str = "3s";

#[derive(Debug, Clone, Default)]
pub struct JobQuery {
    pub status: StatusFilter,
    pub source: SourceFilter,
    pub key: Option<JobKey>,
    /// A part of the URL.
    pub url: Option<String>,
    /// The one field of the UI: a job id, a key or, when no job has it, a part of the URL (a number:
    /// the id or the key only).
    pub search: Option<String>,
    /// The jobs made by this one: its callbacks.
    pub parent_id: Option<i64>,
    /// The runs of this schedule.
    pub schedule_id: Option<String>,
    /// Keyset paging: jobs with a smaller id.
    pub before: Option<i64>,
    pub limit: i32,
}

/// A job with its state; the values of the headers meant for the target are hidden.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, utoipa::ToSchema)]
#[schema(as = JobRow)]
pub struct JobView {
    pub id: i64,
    #[sqlx(try_from = "sqlx::types::Json<serde_json::Value>")]
    #[serde(serialize_with = "crate::models::job::serialize_meta_shown")]
    pub meta: JobMeta,
    #[sqlx(json(nullable))]
    #[serde(serialize_with = "crate::models::headers::serialize_shown")]
    pub headers: Option<HashMap<String, String>>,
    /// The body as it is stored: a list of bytes. Absent in the lists.
    // the lists do not read it: it may be megabytes
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Vec<u8>>,
    pub schedule_id: Option<String>,
    /// The job this one derives from; only callbacks have one today.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<i64>,
    /// The batch the job was created in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<i64>,
    pub key: Option<String>,
    #[serde(skip)]
    pub created_at: DateTime<Utc>,
    #[sqlx(try_from = "String")]
    pub status: JobStatus,
    /// The attempt of this state, from 0.
    pub attempt: i32,
    /// When a `scheduled` or `retrying` job is due; since when the job is in any other status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_at: Option<DateTime<Utc>>,
    /// When a scheduled job is due.
    #[serde(skip)]
    pub scheduled_at: Option<DateTime<Utc>>,
    /// Since when a waiting job waits for a place, an enqueued one for a worker.
    #[serde(skip)]
    pub enqueued_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub claimed_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub instance_id: Option<String>,
    #[serde(skip)]
    pub processed_at: Option<DateTime<Utc>>,
    /// The start of the attempt that finished: its duration is `processed_at - started_at`.
    #[serde(skip)]
    pub started_at: Option<DateTime<Utc>>,
    /// The time of a schedule run by its rule, sent as `Irisqo-Scheduled-At`; absent for a run now.
    #[serde(rename = "scheduled_at", skip_serializing_if = "Option::is_none")]
    pub rule_at: Option<DateTime<Utc>>,
}

impl crate::models::Cursor for JobView {
    type Cursor = i64;

    fn cursor(&self) -> i64 {
        self.id
    }
}

const VIEW: &str = "
    SELECT j.id, j.meta, j.headers, j.schedule_id, j.parent_id, j.batch_id, j.key, j.created_at,
        CASE
            WHEN s.id IS NOT NULL THEN CASE WHEN s.attempt > 0 THEN 'retrying' ELSE 'scheduled' END
            WHEN w.id IS NOT NULL THEN 'waiting'
            WHEN e.id IS NOT NULL THEN 'enqueued'
            WHEN c.id IS NOT NULL THEN 'processing'
            WHEN p.id IS NOT NULL THEN p.status
            ELSE 'unknown'
        END AS status,
        coalesce(s.attempt, e.attempt, w.attempt, c.attempt, p.attempt, 0) AS attempt,
        coalesce(s.at, e.at, w.at, c.at, p.at) AS status_at,
        s.at AS scheduled_at, coalesce(e.at, w.at) AS enqueued_at, c.at AS claimed_at,
        c.instance_id::text AS instance_id, p.at AS processed_at, p.started_at, j.scheduled_at AS rule_at
    FROM jobs AS j
    LEFT JOIN scheduled AS s ON s.id = j.id
    LEFT JOIN enqueued AS e ON e.id = j.id
    LEFT JOIN waiting AS w ON w.id = j.id
    LEFT JOIN claimed AS c ON c.id = j.id
    LEFT JOIN processed AS p ON p.id = j.id";

/// The jobs that wait for their turn.
const PENDING: &str = "SELECT id, attempt FROM scheduled UNION ALL SELECT id, attempt FROM enqueued UNION ALL SELECT id, attempt FROM waiting";

/// A search by a number is one by the id (or the key): never a part of a URL.
pub fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

impl StatusFilter {
    /// The list reads the finished jobs too, millions of rows: a search by URL reads a window of
    /// them. The other filters read a state table of the pending ones, searched whole.
    const fn reads_finished(self) -> bool {
        match self {
            StatusFilter::All | StatusFilter::Only(JobStatus::Unknown) => true,
            StatusFilter::Only(JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled) => {
                true
            }
            StatusFilter::Active
            | StatusFilter::Only(
                JobStatus::Scheduled
                | JobStatus::Retrying
                | JobStatus::Waiting
                | JobStatus::Enqueued
                | JobStatus::Processing,
            ) => false,
        }
    }

    /// The ids that can have this status with their attempts, read from the state table(s) of
    /// it: a filter must not scan `jobs` (millions of finished rows) to find a few waiting ones.
    /// `None`: every job.
    const fn candidates(self) -> Option<&'static str> {
        Some(match self {
            StatusFilter::All | StatusFilter::Only(JobStatus::Unknown) => return None,
            StatusFilter::Active => {
                "SELECT id, attempt FROM scheduled UNION ALL SELECT id, attempt FROM enqueued UNION ALL SELECT id, attempt FROM waiting UNION ALL SELECT id, attempt FROM claimed"
            }
            StatusFilter::Only(JobStatus::Scheduled) => {
                "SELECT id, attempt FROM scheduled WHERE attempt = 0"
            }
            StatusFilter::Only(JobStatus::Retrying) => {
                "SELECT id, attempt FROM scheduled WHERE attempt > 0"
            }
            StatusFilter::Only(JobStatus::Waiting) => "SELECT id, attempt FROM waiting",
            StatusFilter::Only(JobStatus::Enqueued) => "SELECT id, attempt FROM enqueued",
            StatusFilter::Only(JobStatus::Processing) => "SELECT id, attempt FROM claimed",
            StatusFilter::Only(JobStatus::Completed) => {
                "SELECT id, attempt FROM processed WHERE status = 'completed'"
            }
            StatusFilter::Only(JobStatus::Failed) => {
                "SELECT id, attempt FROM processed WHERE status = 'failed'"
            }
            StatusFilter::Only(JobStatus::Cancelled) => {
                "SELECT id, attempt FROM processed WHERE status = 'cancelled'"
            }
        })
    }
}

/// A page of the list.
#[derive(Debug)]
pub struct JobRows {
    pub jobs: Vec<JobView>,
    /// A search by URL read the ids from this one up: the older jobs are not searched yet.
    pub searched_from: Option<i64>,
}

/// What the list read: a page, or nothing by its deadline.
#[derive(Debug)]
#[must_use = "a list past its deadline shows no page: say so"]
pub enum JobList {
    Page(JobRows),
    PastDeadline,
}

/// Newest first, `query.limit` at most.
pub async fn list(pool: &Pool<Postgres>, query: &JobQuery) -> Result<JobList, Error> {
    let is_search = query.key.is_some() || query.url.is_some() || query.search.is_some();
    // a rare status of a schedule: through all its runs
    let reads_much = query.schedule_id.is_some()
        || query.source != SourceFilter::Any && query.status.reads_finished();
    if !is_search && !reads_much {
        // one statement, as the poll repeats it
        return Ok(JobList::Page(JobRows {
            jobs: page(pool, query, None, None, 0).await?,
            searched_from: None,
        }));
    }
    match list_by_deadline(pool, query).await {
        Ok(rows) => Ok(JobList::Page(rows)),
        Err(err) if super::is_past_deadline(&err) => Ok(JobList::PastDeadline),
        Err(err) => Err(err.into()),
    }
}

async fn by_key(tx: &mut PgConnection, key: &str) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM jobs WHERE key = $1")
        .bind(key)
        .fetch_optional(tx)
        .await
}

/// What the one search field means: job ids (by the id or the key) or, when no job has it, a
/// pattern of the URL.
async fn find(
    tx: &mut PgConnection,
    search: &str,
) -> Result<(Option<Vec<i64>>, Option<String>), sqlx::Error> {
    let by_key = by_key(tx, search).await?;
    // a number is a job id (or a key), not a part of every URL with a port
    if by_key.is_none() && !is_number(search) {
        return Ok((None, Some(super::like_pattern(search))));
    }
    let by_id = is_number(search).then(|| search.parse().ok()).flatten();
    Ok((Some(by_id.into_iter().chain(by_key).collect()), None))
}

async fn list_by_deadline(pool: &Pool<Postgres>, query: &JobQuery) -> Result<JobRows, sqlx::Error> {
    let mut tx = super::begin_read(pool, LIST_DEADLINE).await?;
    let (ids, url) = match (&query.key, &query.search) {
        (Some(key), _) => (
            Some(by_key(&mut tx, key).await?.into_iter().collect()),
            None,
        ),
        (None, Some(search)) => find(&mut tx, search).await?,
        (None, None) => (None, None),
    };
    let url = url.or_else(|| query.url.as_deref().map(super::like_pattern));
    // the runs of a schedule are read by its index: a window of the whole queue has few of them
    if url.is_none()
        || ids.is_some()
        || query.schedule_id.is_some()
        || !query.status.reads_finished()
    {
        return Ok(JobRows {
            jobs: page(&mut *tx, query, ids, url, 0).await?,
            searched_from: None,
        });
    }
    // two lookups of the primary key: where the window starts, and the oldest job retention left
    let (newest, oldest): (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT max(id) + 1, min(id) FROM jobs")
            .fetch_one(&mut *tx)
            .await?;
    let window_from = (query.before.or(newest).unwrap_or(1)).saturating_sub(SEARCH_WINDOW);
    Ok(JobRows {
        jobs: page(&mut *tx, query, None, url, window_from).await?,
        // a window reaching the oldest job searched them all
        searched_from: Some(window_from).filter(|&from| from > oldest.unwrap_or(1)),
    })
}

/// The most jobs of one action on all the jobs of a filter: the browser holds their ids.
pub const ALL_MAX: usize = 20_000;
/// Longer than of the list: a user asks for it once, and a search by URL reads the whole of `jobs`,
/// from the disk when it was not read lately.
const ALL_DEADLINE: &str = "15s";

/// Every job of a filter, or why not: never a part of them for all.
#[derive(Debug)]
#[must_use = "past a limit there are no jobs: say so"]
pub enum AllJobs {
    /// Newest first.
    Found(Vec<FoundJob>),
    /// More than [`ALL_MAX`].
    TooMany,
    PastDeadline,
    /// Another long search runs: one at a time, in all the instances.
    Busy,
}

#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct FoundJob {
    pub id: i64,
    pub attempt: i32,
    /// Of a schedule.
    pub is_run: bool,
}

/// All the jobs of a filter, searched as [`list`] does but without its window. `Active` has the
/// pending ones only: no action applies to a running job.
pub async fn all(
    pool: &Pool<Postgres>,
    status: StatusFilter,
    source: SourceFilter,
    search: Option<&str>,
) -> Result<AllJobs, Error> {
    match all_by_deadline(pool, status, source, search).await {
        Err(err) if super::is_past_deadline(&err) => Ok(AllJobs::PastDeadline),
        found => Ok(found?),
    }
}

async fn all_by_deadline(
    pool: &Pool<Postgres>,
    status: StatusFilter,
    source: SourceFilter,
    search: Option<&str>,
) -> Result<AllJobs, sqlx::Error> {
    let mut tx = super::begin_read(pool, ALL_DEADLINE).await?;
    let (ids, url) = match search {
        Some(search) => find(&mut tx, search).await?,
        None => (None, None),
    };
    let jobs = match status {
        StatusFilter::Active => Some(PENDING),
        StatusFilter::All | StatusFilter::Only(_) => status.candidates(),
    };
    // no action is for every status at once
    let Some(jobs) = jobs else {
        return Ok(AllJobs::Found(Vec::new()));
    };
    // these may read millions of jobs, and one that nobody waits for any more runs to its end with
    // a connection of the API
    if url.is_some() || source != SourceFilter::Any {
        let alone: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock(hashtextextended(current_schema() || '#all_jobs', 0))",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !alone {
            return Ok(AllJobs::Busy);
        }
    }
    // a pending job is looked up by its id, one by one: joined, a search with few matches walks the
    // whole of `jobs` for the next one. Of the finished ones there are too many for that
    let join = if status.reads_finished() {
        "INNER JOIN jobs AS j ON j.id = s.id"
    } else {
        "CROSS JOIN LATERAL (SELECT schedule_id, meta FROM jobs WHERE id = s.id OFFSET 0) AS j"
    };
    let source = source.condition();
    let by_id = ids.as_ref().map_or("", |_| "AND s.id = ANY($2)");
    let by_url = url.as_ref().map_or("", |_| "AND j.meta->>'url' ILIKE $3");
    let sql = format!(
        "SELECT s.id, s.attempt, j.schedule_id IS NOT NULL AS is_run
        FROM ({jobs}) AS s {join}
        WHERE true {source} {by_id} {by_url} ORDER BY s.id DESC LIMIT $1"
    );
    let found = sqlx::query_as::<_, FoundJob>(sqlx::AssertSqlSafe(sql))
        .bind(ALL_MAX as i64 + 1)
        .bind(ids)
        .bind(url)
        // planned for this search each time: a generic plan reads `jobs` in the order of its index
        .persistent(false)
        .fetch_all(&mut *tx)
        .await?;
    Ok(if found.len() > ALL_MAX {
        AllJobs::TooMany
    } else {
        AllJobs::Found(found)
    })
}

/// The jobs from the id `from` up: of these `ids`, with a URL like `url`.
async fn page(
    db: impl PgExecutor<'_>,
    query: &JobQuery,
    ids: Option<Vec<i64>>,
    url: Option<String>,
    from: i64,
) -> Result<Vec<JobView>, sqlx::Error> {
    // every filter: a new one must be applied here or ignored by name, or the list shows every job
    let JobQuery {
        status,
        source,
        // `ids` and `url` are made of them
        key: _,
        url: _,
        search: _,
        parent_id,
        schedule_id,
        before,
        limit,
    } = query;
    // start from the rows of the status asked for, then the same view as `get`
    let view = match status.candidates() {
        Some(ids) => VIEW.replacen(
            "FROM jobs AS j",
            &format!("FROM jobs AS j INNER JOIN ({ids}) AS cand ON cand.id = j.id"),
            1,
        ),
        None => VIEW.to_owned(),
    };
    // each filter is in the text only when given: one statement for all of them gets one generic
    // plan, which walks the whole of `jobs` for an id or a parent
    let source = source.condition();
    let by_parent = parent_id.map_or("", |_| "AND j.parent_id = $4");
    let by_id = ids.as_ref().map_or("", |_| "AND j.id = ANY($5)");
    let by_url = url.as_ref().map_or("", |_| "AND j.meta->>'url' ILIKE $6");
    // the runs of a schedule by the pair, which only `ix_jobs_schedule_runs` serves: by `j.id` and
    // an equal schedule a plan may walk every job of the queue
    let (range, order) = match schedule_id {
        Some(_) => (
            "j.schedule_id IS NOT NULL AND (j.schedule_id, j.id) < ($7, $1) AND (j.schedule_id, j.id) >= ($7, $2)",
            "j.schedule_id DESC, j.id DESC",
        ),
        None => ("j.id < $1 AND j.id >= $2", "j.id DESC"),
    };
    let sql = format!(
        "{view} WHERE {range} {source} {by_parent} {by_id} {by_url} ORDER BY {order} LIMIT $3"
    );
    sqlx::query_as::<_, JobView>(sqlx::AssertSqlSafe(sql))
        // a bound always, not `$1 IS NULL OR`: a generic plan would read the index to the page
        .bind(before.unwrap_or(i64::MAX))
        .bind(from)
        .bind(limit)
        .bind(parent_id)
        .bind(ids)
        .bind(url)
        .bind(schedule_id)
        .fetch_all(db)
        .await
}

/// The runs of a schedule (`j`, `$1`) whose time is from `$2` to `$3` (none: no end): the time of
/// the rule, or of the creation for a run now. The runs of the rule are created in the order of
/// their times, and a run now of the period after the last of them before `$2`: the index is read
/// back from the newest to that one, not through every run. A run now is not a bound: one made
/// while the next run waits for its time has the greater id. The bound is of the pair, which only
/// `ix_jobs_schedule_runs` serves: by `j.id >` a plan may read every job of the queue since then.
pub(crate) const RUNS_IN: &str = "
    j.schedule_id = $1
    AND (j.schedule_id, j.id) > ($1, coalesce((SELECT id FROM jobs WHERE schedule_id = $1 AND scheduled_at < $2
        ORDER BY schedule_id DESC, id DESC LIMIT 1), 0))
    AND coalesce(j.scheduled_at, j.created_at) >= $2
    AND ($3::timestamptz IS NULL OR coalesce(j.scheduled_at, j.created_at) < $3)";

/// The runs of a schedule shown: those of a period; the latest one has no end, so its pending
/// run is shown too.
#[derive(Debug, Clone, Copy)]
pub struct RunsIn {
    pub since: DateTime<Utc>,
    pub until: Option<DateTime<Utc>>,
}

/// The runs of a schedule older than the job `before`, newest first.
pub async fn schedule_runs(
    pool: &Pool<Postgres>,
    schedule_id: &str,
    before: Option<i64>,
    runs: RunsIn,
    limit: i32,
) -> Result<Vec<JobView>, Error> {
    let sql = format!("{VIEW} WHERE {RUNS_IN} AND j.id < $4 ORDER BY j.id DESC LIMIT $5");
    let RunsIn { since, until } = runs;
    let rows = sqlx::query_as::<_, JobView>(sqlx::AssertSqlSafe(sql))
        .bind(schedule_id)
        .bind(since)
        .bind(until)
        .bind(before.unwrap_or(i64::MAX))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// The callbacks of a job, oldest first.
pub async fn callbacks(pool: &Pool<Postgres>, parent_id: i64) -> Result<Vec<JobView>, Error> {
    let sql = format!("{VIEW} WHERE j.parent_id = $1 ORDER BY j.id LIMIT 100");
    let rows = sqlx::query_as::<_, JobView>(sqlx::AssertSqlSafe(sql))
        .bind(parent_id)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// The jobs of a batch, oldest first: up to `limit` after the job `after`, of one `status` or any.
pub async fn batch_jobs(
    pool: &Pool<Postgres>,
    batch_id: i64,
    status: Option<JobStatus>,
    after: Option<i64>,
    limit: i64,
) -> Result<Vec<JobView>, Error> {
    let sql = format!(
        "WITH v AS ({VIEW} WHERE j.batch_id = $1 AND j.id > coalesce($2::bigint, 0))
        SELECT * FROM v WHERE $3::text IS NULL OR status = $3 ORDER BY id LIMIT $4"
    );
    let rows = sqlx::query_as::<_, JobView>(sqlx::AssertSqlSafe(sql))
        .bind(batch_id)
        .bind(after)
        .bind(status.map(JobStatus::as_str))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// A job with its body.
pub async fn get(pool: &Pool<Postgres>, job_id: i64) -> Result<Option<JobView>, Error> {
    let view = VIEW.replacen("SELECT ", "SELECT j.body, ", 1);
    let sql = format!("{view} WHERE j.id = $1");
    let row = sqlx::query_as::<_, JobView>(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// The last 24 hours and the instances, next to the queue stats.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct RecentStats {
    pub failed_24h: i64,
    pub processed_24h: i64,
    pub instances: i64,
}

/// The 24 hours are the closed buckets of `stats`: a few minutes behind, and a refresh of the page
/// reads 1440 rows, not the jobs of a day.
pub async fn recent_stats(db: impl PgExecutor<'_>) -> Result<RecentStats, Error> {
    const SQL: &str = "
    SELECT
        coalesce(sum(failed), 0)::bigint AS failed_24h,
        coalesce(sum(completed + failed + cancelled), 0)::bigint AS processed_24h,
        (SELECT count(*) FROM instances WHERE stopped_at IS NULL) AS instances
    FROM stats
    WHERE bucket > now() - interval '24 hours'";
    let stats = sqlx::query_as::<_, RecentStats>(SQL).fetch_one(db).await?;
    Ok(stats)
}
