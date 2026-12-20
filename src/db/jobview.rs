//! Read model of the jobs for the UI: a job's state is the table it is in
//! (`scheduled`, `waiting`, `enqueued`, `claimed`, `processed`), refined by its retry.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Pool, Postgres};

use crate::models::{Error, JobMeta};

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

impl JobStatus {
    /// Every state a job can be shown in.
    pub const KNOWN: [JobStatus; 8] = [
        JobStatus::Scheduled,
        JobStatus::Retrying,
        JobStatus::Waiting,
        JobStatus::Enqueued,
        JobStatus::Processing,
        JobStatus::Completed,
        JobStatus::Failed,
        JobStatus::Cancelled,
    ];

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

    pub const fn is_processed(self) -> bool {
        matches!(
            self,
            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
        )
    }
}

impl From<String> for JobStatus {
    fn from(value: String) -> Self {
        Self::KNOWN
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

    pub fn parse(value: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|f| f.as_str() == value)
            .unwrap_or_default()
    }
}

/// Where a job comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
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

    /// In the text of the query, not a parameter: any plan of it reads the index of the callbacks.
    const fn condition(self) -> &'static str {
        match self {
            SourceFilter::Any => "",
            SourceFilter::Schedule => "AND j.schedule_id IS NOT NULL",
            SourceFilter::Callbacks => "AND j.meta ? 'callback_as'",
            SourceFilter::Direct => "AND j.schedule_id IS NULL AND NOT j.meta ? 'callback_as'",
        }
    }

    pub fn parse(value: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|f| f.as_str() == value)
            .unwrap_or_default()
    }
}

/// A search by a part of the URL reads this many job ids back from where the page starts: a
/// match nowhere costs a window, not the whole of `jobs`. The next window is a page away.
pub const SEARCH_WINDOW: i64 = 200_000;
/// The deadline of a search by a part of the URL: a scan of its window, never cut short.
const SEARCH_DEADLINE: &str = "3s";

#[derive(Debug, Clone, Default)]
pub struct JobQuery {
    pub status: StatusFilter,
    pub source: SourceFilter,
    /// A job id, a key or a part of the URL (a number: the id or the key only).
    pub search: Option<String>,
    /// Keyset paging: jobs with a smaller id.
    pub before: Option<i64>,
    pub limit: i32,
}

/// A job with its state.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct JobView {
    pub id: i64,
    #[sqlx(try_from = "sqlx::types::Json<serde_json::Value>")]
    pub meta: JobMeta,
    pub schedule_id: Option<String>,
    /// The job this one derives from; only callbacks have one today.
    pub parent_id: Option<i64>,
    /// The batch the job was created in.
    pub batch_id: Option<i64>,
    pub key: Option<String>,
    pub created_at: DateTime<Utc>,
    #[sqlx(try_from = "String")]
    pub status: JobStatus,
    pub attempt: i32,
    /// When a scheduled job is due.
    pub scheduled_at: Option<DateTime<Utc>>,
    /// Since when a waiting job waits for a place, an enqueued one for a worker.
    pub enqueued_at: Option<DateTime<Utc>>,
    pub claimed_at: Option<DateTime<Utc>>,
    pub instance_id: Option<String>,
    pub processed_at: Option<DateTime<Utc>>,
    /// The start of the attempt that finished: its duration is `processed_at - started_at`.
    pub started_at: Option<DateTime<Utc>>,
    /// The time of the rule this schedule run is for; `None` for a run now.
    pub rule_at: Option<DateTime<Utc>>,
}

const VIEW: &str = "
    SELECT j.id, j.meta, j.schedule_id, j.parent_id, j.batch_id, j.key, j.created_at,
        CASE
            WHEN s.id IS NOT NULL THEN CASE WHEN s.attempt > 0 THEN 'retrying' ELSE 'scheduled' END
            WHEN w.id IS NOT NULL THEN 'waiting'
            WHEN e.id IS NOT NULL THEN 'enqueued'
            WHEN c.id IS NOT NULL THEN 'processing'
            WHEN p.id IS NOT NULL THEN p.status
            ELSE 'unknown'
        END AS status,
        coalesce(s.attempt, e.attempt, w.attempt, c.attempt, p.attempt, 0) AS attempt,
        s.at AS scheduled_at, coalesce(e.at, w.at) AS enqueued_at, c.at AS claimed_at,
        c.instance_id::text AS instance_id, p.at AS processed_at, p.started_at, j.scheduled_at AS rule_at
    FROM jobs AS j
    LEFT JOIN scheduled AS s ON s.id = j.id
    LEFT JOIN enqueued AS e ON e.id = j.id
    LEFT JOIN waiting AS w ON w.id = j.id
    LEFT JOIN claimed AS c ON c.id = j.id
    LEFT JOIN processed AS p ON p.id = j.id";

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

    /// The ids that can have this status, read from the state table(s) of it: a filter must not
    /// scan `jobs` (millions of finished rows) to find a few waiting ones. `None`: every job.
    const fn candidates(self) -> Option<&'static str> {
        Some(match self {
            StatusFilter::All | StatusFilter::Only(JobStatus::Unknown) => return None,
            StatusFilter::Active => {
                "SELECT id FROM scheduled UNION ALL SELECT id FROM enqueued UNION ALL SELECT id FROM waiting UNION ALL SELECT id FROM claimed"
            }
            StatusFilter::Only(JobStatus::Scheduled) => {
                "SELECT id FROM scheduled WHERE attempt = 0"
            }
            StatusFilter::Only(JobStatus::Retrying) => "SELECT id FROM scheduled WHERE attempt > 0",
            StatusFilter::Only(JobStatus::Waiting) => "SELECT id FROM waiting",
            StatusFilter::Only(JobStatus::Enqueued) => "SELECT id FROM enqueued",
            StatusFilter::Only(JobStatus::Processing) => "SELECT id FROM claimed",
            StatusFilter::Only(JobStatus::Completed) => {
                "SELECT id FROM processed WHERE status = 'completed'"
            }
            StatusFilter::Only(JobStatus::Failed) => {
                "SELECT id FROM processed WHERE status = 'failed'"
            }
            StatusFilter::Only(JobStatus::Cancelled) => {
                "SELECT id FROM processed WHERE status = 'cancelled'"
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

/// What the list read: a page, or nothing by its deadline (a search by URL took too long).
#[derive(Debug)]
#[must_use = "a search past its deadline shows no page: say so"]
pub enum JobList {
    Page(JobRows),
    PastDeadline,
}

/// Newest first, `query.limit` at most.
pub async fn list(pool: &Pool<Postgres>, query: &JobQuery) -> Result<JobList, Error> {
    // start from the rows of the status asked for, then the same view as `get`
    let view = match query.status.candidates() {
        Some(ids) => VIEW.replacen(
            "FROM jobs AS j",
            &format!("FROM jobs AS j INNER JOIN ({ids}) AS cand ON cand.id = j.id"),
            1,
        ),
        None => VIEW.to_owned(),
    };
    let source = query.source.condition();
    let sql = format!(
        "WITH v AS ({view}
            WHERE j.id < $1
              AND ($2::text IS NULL OR j.id::text = $2 OR j.key = $2 OR ($3::text IS NOT NULL AND j.meta->>'url' ILIKE $3))
              AND j.id >= $6
              {source}
        )
        SELECT * FROM v
        WHERE $4 = 'all'
           OR ($4 = 'active' AND status IN ('scheduled', 'retrying', 'waiting', 'enqueued', 'processing'))
           OR status = $4
        ORDER BY id DESC
        LIMIT $5"
    );
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // a number is a job id (or a key), not a part of every URL with a port
    let pattern = search.filter(|s| !is_number(s)).map(super::like_pattern);
    let page = |window_from: Option<i64>| {
        sqlx::query_as::<_, JobView>(sqlx::AssertSqlSafe(sql.clone()))
            // a bound always, not `$1 IS NULL OR`: a generic plan would read the index to the page
            .bind(query.before.unwrap_or(i64::MAX))
            .bind(search)
            .bind(pattern.clone())
            .bind(query.status.as_str())
            .bind(query.limit)
            .bind(window_from.unwrap_or(0))
    };
    // a page without a search by URL, or of the pending jobs only, reads what it shows: one
    // statement, as the poll repeats it
    if pattern.is_none() || !query.status.reads_finished() {
        return Ok(JobList::Page(JobRows {
            jobs: page(None).fetch_all(pool).await?,
            searched_from: None,
        }));
    }
    let mut tx = super::begin_read(pool, SEARCH_DEADLINE).await?;
    // two lookups of the primary key: where the window starts, and the oldest job retention left
    let (newest, oldest): (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT max(id) + 1, min(id) FROM jobs")
            .fetch_one(&mut *tx)
            .await?;
    let window_from = query.before.or(newest).unwrap_or(1) - SEARCH_WINDOW;
    match page(Some(window_from)).fetch_all(&mut *tx).await {
        Ok(jobs) => Ok(JobList::Page(JobRows {
            jobs,
            // a window reaching the oldest job searched them all
            searched_from: Some(window_from).filter(|&from| from > oldest.unwrap_or(1)),
        })),
        Err(err) if super::is_past_deadline(&err) => Ok(JobList::PastDeadline),
        Err(err) => Err(err.into()),
    }
}

/// The runs of a schedule (`j`, `$1`) whose time is from `$2` to `$3` (none: no end): the time of
/// the rule, or of the creation for a run now. The runs of the rule are created in the order of
/// their times, and a run now of the period after the last of them before `$2`: the index is read
/// back from the newest to that one, not through every run. A run now is not a bound: one made
/// while the next run waits for its time has the greater id.
pub(crate) const RUNS_IN: &str = "
    j.schedule_id = $1
    AND j.id > coalesce((SELECT id FROM jobs WHERE schedule_id = $1 AND scheduled_at < $2
        ORDER BY schedule_id DESC, id DESC LIMIT 1), 0)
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

pub async fn get(pool: &Pool<Postgres>, job_id: i64) -> Result<Option<JobView>, Error> {
    let sql = format!("{VIEW} WHERE j.id = $1");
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
pub async fn recent_stats(pool: &Pool<Postgres>) -> Result<RecentStats, Error> {
    const SQL: &str = "
    SELECT
        coalesce(sum(failed), 0)::bigint AS failed_24h,
        coalesce(sum(completed + failed + cancelled), 0)::bigint AS processed_24h,
        (SELECT count(*) FROM instances WHERE stopped_at IS NULL) AS instances
    FROM stats
    WHERE bucket > now() - interval '24 hours'";
    let stats = sqlx::query_as::<_, RecentStats>(SQL)
        .fetch_one(pool)
        .await?;
    Ok(stats)
}
