use crate::{
    db,
    models::{Delay, Error, JobCreateRow, JobKey, JobMeta, ScheduleCreate, Stored, new_ulid},
};

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgExecutor, Pool, Postgres, Transaction, types::Json};
use std::collections::HashMap;
use tracing::error;

use super::{JobSchedule, ScheduleRow};

/// A schedule with the state of its runs: every schedule has its `schedule_runs` row.
const FROM: &str = "schedules AS s INNER JOIN schedule_runs AS r ON r.schedule_id = s.schedule_id";
/// The columns of [`ScheduleRow`] from [`FROM`].
const ROW: &str = "s.schedule_id, s.rule, s.tz, s.until, r.next_id, r.next_at, r.last_id, r.paused";

pub async fn get_by_id(
    db: impl PgExecutor<'_>,
    schedule_id: &str,
) -> Result<Option<ScheduleRow>, Error> {
    let sql = format!("SELECT {ROW} FROM {FROM} WHERE s.schedule_id = $1");
    let row = sqlx::query_as::<_, ScheduleRow>(sqlx::AssertSqlSafe(sql))
        .bind(schedule_id)
        .fetch_optional(db)
        .await?;
    Ok(row)
}

/// By id, after the id `after`.
pub async fn get_all(
    pool: &Pool<Postgres>,
    after: Option<&str>,
    limit: i32,
) -> Result<Vec<ScheduleRow>, Error> {
    let sql = format!(
        "SELECT {ROW} FROM {FROM} WHERE s.schedule_id > coalesce($1, '') ORDER BY s.schedule_id LIMIT $2"
    );
    let res = sqlx::query_as::<_, ScheduleRow>(sqlx::AssertSqlSafe(sql))
        .bind(after)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(res)
}

/// The state of a schedule whose declaration `upsert` stored.
#[derive(sqlx::FromRow)]
struct Declared {
    next_id: Option<i64>,
    last_id: Option<i64>,
    paused: bool,
}

/// The version of a declaration (`s`): only a declaration writes `schedules`, its runs write
/// `schedule_runs`. Nothing of the declaration can be told from it.
const VERSION: &str = "s.xmin::text";

/// Declares a schedule (docs/sql.md): a new one gets its first run, an unchanged declaration
/// changes nothing, a changed one replaces the pending run or follows the running one.
pub async fn upsert(
    pool: &Pool<Postgres>,
    declaration: ScheduleCreate,
    instance_id: &str,
) -> Result<(JobCreateRow, Stored), Error> {
    // the conflicting row is locked even when unchanged, and compared at its latest version:
    // declarations and the completions of runs are serialized
    const SQL_UPSERT: &str = "
    INSERT INTO schedules AS s (schedule_id, rule, tz, until, start_at, delay, meta, headers, body)
    VALUES ($1, $2, $3, $4::timestamptz, $5::timestamptz, $6, $7, $8, $9)
    ON CONFLICT (schedule_id) DO UPDATE SET rule = EXCLUDED.rule, tz = EXCLUDED.tz,
        until = EXCLUDED.until, start_at = EXCLUDED.start_at, delay = EXCLUDED.delay,
        meta = EXCLUDED.meta, headers = EXCLUDED.headers, body = EXCLUDED.body
    WHERE (s.rule, s.tz, s.until, s.start_at, s.delay, s.meta - 'traceparent' - 'tracestate',
            s.headers, s.body)
        IS DISTINCT FROM (EXCLUDED.rule, EXCLUDED.tz, EXCLUDED.until, EXCLUDED.start_at,
            EXCLUDED.delay, EXCLUDED.meta - 'traceparent' - 'tracestate', EXCLUDED.headers,
            EXCLUDED.body)
    RETURNING true";
    // after the lock of the upsert, a new snapshot: the latest state of the runs
    const SQL_STATE: &str = "
    INSERT INTO schedule_runs AS r (schedule_id) VALUES ($1)
    ON CONFLICT (schedule_id) DO NOTHING";
    const SQL_DECLARED: &str = "SELECT next_id, last_id, paused FROM schedule_runs WHERE schedule_id = $1 FOR NO KEY UPDATE";
    const SQL_LAST: &str = "
    SELECT r.last_id AS id, r.schedule_id, j.key
    FROM schedule_runs AS r LEFT JOIN jobs AS j ON j.id = r.last_id
    WHERE r.schedule_id = $1";

    // every field is named here, next to the comparison of `SQL_UPSERT`
    let ScheduleCreate {
        key,
        schedule: JobSchedule { rule, tz, until },
        start_at,
        delay,
        meta,
        headers,
        body,
        expected_version,
    } = &declaration;
    let schedule_id = key.clone().map_or_else(new_ulid, String::from);
    let now = Utc::now();

    let mut tx = pool.begin().await?;
    if let Some(expected) = expected_version {
        // the lock the upsert takes, taken first: nothing changes the version checked until the
        // commit; NO KEY, so the runs inserted meanwhile (their foreign key) do not wait
        let sql = format!(
            "SELECT {VERSION} FROM schedules AS s WHERE s.schedule_id = $1 FOR NO KEY UPDATE"
        );
        let stored: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(&schedule_id)
            .fetch_optional(&mut *tx)
            .await?;
        match stored {
            None => Err(Error::invalid("version", "the schedule is gone."))?,
            Some(stored) if stored != *expected => Err(Error::invalid(
                "version",
                "the schedule changed since the form was opened: open it again.",
            ))?,
            Some(_) => {}
        }
    }
    let changed = sqlx::query_scalar::<_, bool>(SQL_UPSERT)
        .bind(&schedule_id)
        .bind(rule.to_string())
        .bind(JobSchedule::zone_name(tz))
        .bind(until)
        .bind(start_at)
        .bind(delay.map(Delay::secs))
        .bind(Json(meta))
        .bind(headers.as_ref().map(Json))
        .bind(body.as_deref())
        .fetch_optional(&mut *tx)
        .await?;
    let last_run = async |tx: &mut PgConnection| {
        sqlx::query_as::<_, JobCreateRow>(SQL_LAST)
            .bind(&schedule_id)
            .fetch_one(tx)
            .await
    };
    // a service declares its schedules at every start: a deploy changes nothing
    if changed.is_none() {
        let last = last_run(&mut tx).await?;
        tx.commit().await?;
        return Ok((last, Stored::EXISTING));
    }
    sqlx::query(SQL_STATE)
        .bind(&schedule_id)
        .execute(&mut *tx)
        .await?;
    let declared = sqlx::query_as::<_, Declared>(SQL_DECLARED)
        .bind(&schedule_id)
        .fetch_one(&mut *tx)
        .await?;
    // an error rolls the declaration back
    let at = declaration
        .schedule
        .first_run(declaration.start_from(now))
        .map_err(|parameter| Error::invalid(parameter, "the schedule has no run before it ends"))?;
    if let Some(next_id) = declared.next_id {
        let message = Some("replaced: the schedule was declared again");
        // no promoter here: a promoted run taken back frees its place at the scheduler's pass
        let db::jobqueue::Freed(cancelled) =
            db::jobqueue::cancel_unstarted(&mut tx, next_id, instance_id, message).await?;
        // running, or its retry waiting: it goes on, and its result makes the next run
        if cancelled.is_none() && queued(&mut tx, next_id).await? {
            // the time of the declaration; the run keeps its own in `jobs.scheduled_at`
            sqlx::query(
                "UPDATE schedule_runs SET next_at = $2::timestamptz WHERE schedule_id = $1",
            )
            .bind(&schedule_id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            let last = last_run(&mut tx).await?;
            tx.commit().await?;
            return Ok((last, Stored::EXISTING));
        }
    }
    let row = if declared.paused {
        // the old run has no right to advance the schedule
        set_next_at(&mut tx, &schedule_id, Some(at)).await?;
        last_run(&mut tx).await?
    } else {
        create_run(&mut tx, &schedule_id, at, instance_id).await?
    };
    tx.commit().await?;
    let stored = Stored {
        // every schedule has a run from the transaction that inserted it
        created: declared.last_id.is_none(),
        queued: !declared.paused,
    };
    Ok((row, stored))
}

/// The job is in a queue table: pending or running. A statement of its own: a new snapshot, after
/// a claim or a completion that the caller's lock or cancel waited for.
async fn queued(conn: &mut PgConnection, job_id: i64) -> Result<bool, Error> {
    const SQL: &str = "
    SELECT EXISTS (SELECT 1 FROM scheduled WHERE id = $1)
        OR EXISTS (SELECT 1 FROM enqueued WHERE id = $1)
        OR EXISTS (SELECT 1 FROM waiting WHERE id = $1)
        OR EXISTS (SELECT 1 FROM claimed WHERE id = $1)";
    let queued = sqlx::query_scalar::<_, bool>(SQL)
        .bind(job_id)
        .fetch_one(conn)
        .await?;
    Ok(queued)
}

/// Leaves a locked schedule with no current run and its next time `at`; `None` finishes it.
async fn set_next_at(
    conn: &mut PgConnection,
    schedule_id: &str,
    at: Option<DateTime<Utc>>,
) -> Result<(), Error> {
    const SQL: &str =
        "UPDATE schedule_runs SET next_id = NULL, next_at = $2::timestamptz WHERE schedule_id = $1";
    sqlx::query(SQL)
        .bind(schedule_id)
        .bind(at)
        .execute(conn)
        .await?;
    Ok(())
}

/// Creates the next run of a locked schedule from its declaration, at `at` (docs/sql.md).
async fn create_run(
    conn: &mut PgConnection,
    schedule_id: &str,
    at: DateTime<Utc>,
    instance_id: &str,
) -> Result<JobCreateRow, Error> {
    const SQL: &str = "
    WITH a AS (
        INSERT INTO jobs(meta, headers, body, schedule_id, key, scheduled_at)
        SELECT s.meta, s.headers, s.body, s.schedule_id, s.schedule_id || '-' || $4::text, $2::timestamptz
        FROM schedules AS s WHERE s.schedule_id = $1
        RETURNING id, key, meta->>'flow_key' AS flow_key,
            coalesce((meta->>'priority')::int, 0) AS priority
    ), b AS (
        UPDATE schedule_runs SET next_id = a.id, last_id = a.id, next_at = $2::timestamptz
        FROM a WHERE schedule_runs.schedule_id = $1
    ), hist AS (
        INSERT INTO history(id, attempt, kind, instance_id) SELECT id, 0, 'scheduled', $3 FROM a
    ), sc AS (
        INSERT INTO scheduled(id, at, flow_key, priority)
        SELECT id, $2::timestamptz, flow_key, priority FROM a
    )
    SELECT id, $1::text AS schedule_id, key FROM a";
    let run = sqlx::query_as::<_, JobCreateRow>(SQL)
        .bind(schedule_id)
        .bind(at)
        .bind(instance_id)
        .bind(new_ulid())
        .fetch_one(conn)
        .await?;
    Ok(run)
}

/// The job made by [`run_now`] and its flow.
#[derive(sqlx::FromRow)]
pub struct RunNow {
    #[sqlx(flatten)]
    pub run: JobCreateRow,
    pub flow_key: Option<String>,
}

/// Queues a job from the schedule's declaration now. The schedule is not changed: the job is not
/// its `next_id`. `None` when there is no such schedule.
pub async fn run_now(
    pool: &Pool<Postgres>,
    schedule_id: &str,
    instance_id: &str,
) -> Result<Option<RunNow>, Error> {
    // `scheduled_at` stays NULL: the run is not for a time of the rule
    const SQL: &str = "
    WITH a AS (
        INSERT INTO jobs(meta, headers, body, schedule_id, key)
        SELECT s.meta, s.headers, s.body, s.schedule_id, s.schedule_id || '-' || $3::text
        FROM schedules AS s WHERE s.schedule_id = $1
        RETURNING id, key, meta->>'flow_key' AS flow_key,
            coalesce((meta->>'priority')::int, 0) AS priority
    ), hist AS (
        INSERT INTO history(id, attempt, kind, instance_id)
        SELECT id, 0, CASE WHEN flow_key IS NULL THEN 'enqueued' ELSE 'waiting' END, $2 FROM a
    ), e AS (
        INSERT INTO enqueued(id, priority) SELECT id, priority FROM a WHERE flow_key IS NULL
    ), w AS (
        INSERT INTO waiting(id, flow_key, priority)
        SELECT id, flow_key, priority FROM a WHERE flow_key IS NOT NULL
    )
    SELECT id, $1::text AS schedule_id, key, flow_key FROM a";
    let run = sqlx::query_as::<_, RunNow>(SQL)
        .bind(schedule_id)
        .bind(instance_id)
        .bind(new_ulid())
        // the foreign key waits only for a delete of this schedule in progress: one short statement
        .fetch_optional(pool)
        .await;
    match run {
        Ok(run) => Ok(run),
        // the schedule was deleted meanwhile
        Err(sqlx::Error::Database(err)) if err.code().as_deref() == Some("23503") => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Advances the schedule after its current run `job_id`, due at `scheduled_at`, is processed, in
/// the transaction of the result (docs/sql.md). Returns the id of the next run, if one is created.
pub async fn advance(
    tx: &mut Transaction<'_, Postgres>,
    schedule_id: &str,
    job_id: i64,
    scheduled_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    instance_id: &str,
) -> Result<Option<i64>, Error> {
    // locked even when paused: a resume in flight is waited for, not missed. NO KEY: a run now
    // does not wait for this lock. Both rows, the schedule first: a lock waited for rechecks the
    // latest runs
    let sql = format!(
        "SELECT {ROW} FROM {FROM} WHERE s.schedule_id = $1 AND r.next_id = $2 FOR NO KEY UPDATE"
    );
    let Some(row) = sqlx::query_as::<_, ScheduleRow>(sqlx::AssertSqlSafe(sql))
        .bind(schedule_id)
        .bind(job_id)
        .fetch_optional(&mut **tx)
        .await?
    else {
        return Ok(None);
    };
    let schedule = match row.schedule() {
        Ok(schedule) => schedule,
        // an error would roll back the result of the run with it; `next_at` stays
        Err(err) => {
            error!({ instance_id, schedule_id, job_id }, "the rule of the schedule does not parse, it stops: {err:?}");
            set_next_at(tx, schedule_id, row.next_at).await?;
            return Ok(None);
        }
    };
    let next = match (row.next_at, scheduled_at) {
        // a declaration during the run gave the time of its first run
        (Some(at), Some(run_at)) if at > now && at != run_at => Some(at),
        // the slot of this run (one from before `scheduled_at` has none): an early run does not
        // schedule the next at its own time
        (Some(at), _) if at > now => schedule.next(at),
        _ => schedule.next(now),
    };
    match (next, row.paused) {
        (Some(next), false) => Ok(Some(
            create_run(tx, schedule_id, next, instance_id).await?.id,
        )),
        (next, _) => {
            set_next_at(tx, schedule_id, next).await?;
            Ok(None)
        }
    }
}

/// Pauses a schedule: no more runs, and its pending run (if it has not started) is
/// cancelled. Returns `false` when there is no such schedule.
pub async fn pause(
    pool: &Pool<Postgres>,
    schedule_id: &str,
    instance_id: &str,
) -> Result<bool, Error> {
    let sql = format!(
        "WITH l AS (SELECT s.schedule_id FROM {FROM} WHERE s.schedule_id = $1 FOR NO KEY UPDATE)
        UPDATE schedule_runs AS r SET paused = true FROM l WHERE r.schedule_id = l.schedule_id
        RETURNING r.next_id"
    );
    let mut tx = pool.begin().await?;
    let Some(next_id) = sqlx::query_scalar::<_, Option<i64>>(sqlx::AssertSqlSafe(sql))
        .bind(schedule_id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Ok(false);
    };
    if let Some(next_id) = next_id {
        let message = Some("the schedule was paused");
        // no promoter here: a promoted run taken back frees its place at the scheduler's pass
        let _ = db::jobqueue::cancel_unstarted(&mut tx, next_id, instance_id, message).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Resumes a paused or stopped schedule (docs/sql.md). Returns `false` when there is no such
/// schedule.
pub async fn resume(
    pool: &Pool<Postgres>,
    schedule_id: &str,
    now: DateTime<Utc>,
    instance_id: &str,
) -> Result<bool, Error> {
    // its lock serializes a resume with the declarations and the completions of its runs
    let sql_resume = format!(
        "WITH l AS (SELECT s.schedule_id FROM {FROM} WHERE s.schedule_id = $1 FOR NO KEY UPDATE)
        UPDATE schedule_runs AS r SET paused = false FROM l WHERE r.schedule_id = l.schedule_id
"
    );
    let mut tx = pool.begin().await?;
    sqlx::query(sqlx::AssertSqlSafe(sql_resume))
        .bind(schedule_id)
        .execute(&mut *tx)
        .await?;
    // after the lock, a new snapshot: the latest state
    let Some(row) = get_by_id(&mut *tx, schedule_id).await? else {
        return Ok(false);
    };
    // the rule is written after it parsed: one that does not now is the server's, not the request's
    let schedule = row.schedule().map_err(|err| {
        sqlx::Error::Decode(format!("the rule of the schedule {schedule_id}: {err:?}").into())
    })?;
    let pending = match row.next_id {
        Some(next_id) => queued(&mut tx, next_id).await?,
        None => false,
    };
    if !pending {
        let at = match row.next_at {
            None => None,
            Some(at) if at > now => Some(at),
            Some(_) => schedule.next(now),
        };
        match at {
            Some(at) => _ = create_run(&mut tx, schedule_id, at, instance_id).await?,
            None => set_next_at(&mut tx, schedule_id, None).await?,
        }
    }
    tx.commit().await?;
    Ok(true)
}

/// A schedule with its request and its last processed run.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScheduleView {
    pub schedule_id: String,
    pub rule: String,
    pub tz: String,
    pub until: Option<DateTime<Utc>>,
    pub next_id: Option<i64>,
    pub next_at: Option<DateTime<Utc>>,
    pub paused: bool,
    #[sqlx(json)]
    pub meta: JobMeta,
    /// Its next run is waiting or running.
    pub pending: bool,
    /// The newest processed run.
    pub run_id: Option<i64>,
    pub run_status: Option<String>,
    pub run_at: Option<DateTime<Utc>>,
}

/// The query of [`ScheduleView`], without `WHERE`.
const VIEW: &str = "
    SELECT s.schedule_id, s.rule, s.tz, s.until, r.next_id,
        r.next_at, r.paused, s.meta,
        (sc.id IS NOT NULL OR e.id IS NOT NULL OR wt.id IS NOT NULL OR c.id IS NOT NULL) AS pending,
        lp.id AS run_id, lp.status AS run_status, lp.at AS run_at
    FROM schedules AS s
    INNER JOIN schedule_runs AS r ON r.schedule_id = s.schedule_id
    LEFT JOIN scheduled AS sc ON sc.id = r.next_id
    LEFT JOIN enqueued AS e ON e.id = r.next_id
    LEFT JOIN waiting AS wt ON wt.id = r.next_id
    LEFT JOIN claimed AS c ON c.id = r.next_id
    LEFT JOIN LATERAL (
        SELECT p.id, p.status, p.at
        FROM jobs AS j2 INNER JOIN processed AS p ON p.id = j2.id
        WHERE j2.schedule_id = s.schedule_id
        ORDER BY j2.id DESC LIMIT 1
    ) AS lp ON true";

#[derive(Debug, Clone, Copy)]
pub struct ScheduleQuery<'a> {
    /// A part of the id or of the URL, in any case; empty: every schedule.
    pub search: &'a str,
    /// Keyset paging: the schedules after this id, in the order of the list.
    pub after: Option<&'a str>,
    pub limit: i32,
}

/// By id, as the API lists them.
pub async fn list_view(
    pool: &Pool<Postgres>,
    query: ScheduleQuery<'_>,
) -> Result<Vec<ScheduleView>, Error> {
    // the page is cut first: the runs are read for its schedules only, not for every match
    let sql = format!(
        "{VIEW} WHERE s.schedule_id IN (
            SELECT schedule_id FROM schedules
            WHERE ($1::text IS NULL OR schedule_id > $1)
              AND (schedule_id ILIKE $2 OR meta->>'url' ILIKE $2)
            ORDER BY schedule_id LIMIT $3)
        ORDER BY s.schedule_id"
    );
    let rows = sqlx::query_as::<_, ScheduleView>(sqlx::AssertSqlSafe(sql))
        .bind(query.after)
        .bind(db::like_pattern(query.search))
        .bind(query.limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// A schedule with the headers and the start of the body of its declaration.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScheduleDetail {
    #[sqlx(flatten)]
    pub view: ScheduleView,
    pub headers: Option<Json<HashMap<String, String>>>,
    /// The start of the body; the whole has `body_size` bytes.
    pub body: Vec<u8>,
    #[sqlx(try_from = "i32")]
    pub body_size: usize,
}

/// The page polls it: only the start of the body, `body_len` bytes, is read.
pub async fn get_detail(
    pool: &Pool<Postgres>,
    schedule_id: &str,
    body_len: i32,
) -> Result<Option<ScheduleDetail>, Error> {
    let sql = format!(
        "SELECT v.*, d.headers, coalesce(substring(d.body FROM 1 FOR $2), '') AS body,
            coalesce(octet_length(d.body), 0) AS body_size
        FROM ({VIEW} WHERE s.schedule_id = $1) AS v
        INNER JOIN schedules AS d ON d.schedule_id = v.schedule_id"
    );
    let row = sqlx::query_as::<_, ScheduleDetail>(sqlx::AssertSqlSafe(sql))
        .bind(schedule_id)
        .bind(body_len)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Deletes the schedule with its pending (not yet enqueued) next run.
/// Already processed runs stay, with `schedule_id` set to NULL.
pub async fn delete(pool: &Pool<Postgres>, schedule_id: &str) -> Result<u64, Error> {
    // the job goes only by the run removed here: one promoted meanwhile stays (docs/sql.md)
    const SQL_NEXT: &str = "
    WITH n AS (
        DELETE FROM scheduled AS sc USING schedule_runs AS r
        WHERE r.schedule_id = $1 AND sc.id = r.next_id
        RETURNING sc.id
    )
    DELETE FROM jobs WHERE id IN (SELECT id FROM n)";
    // the next statements see the run of a declaration or a clone that held the lock
    const SQL_LOCK: &str = "SELECT 1 FROM schedules WHERE schedule_id = $1 FOR UPDATE";
    const SQL: &str = "DELETE FROM schedules WHERE schedule_id = $1";
    let mut tx = pool.begin().await?;
    // not locked, not deleted: a first declaration in flight would keep its run
    if sqlx::query(SQL_LOCK)
        .bind(schedule_id)
        .fetch_optional(&mut *tx)
        .await?
        .is_none()
    {
        return Ok(0);
    }
    sqlx::query(SQL_NEXT)
        .bind(schedule_id)
        .execute(&mut *tx)
        .await?;
    let res = sqlx::query(SQL).bind(schedule_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(res.rows_affected())
}

/// A stored declaration with its version.
#[derive(sqlx::FromRow)]
struct DeclarationRow {
    rule: String,
    tz: String,
    until: Option<DateTime<Utc>>,
    start_at: Option<DateTime<Utc>>,
    delay: Option<i32>,
    #[sqlx(json)]
    meta: JobMeta,
    #[sqlx(json(nullable))]
    headers: Option<HashMap<String, String>>,
    body: Option<Vec<u8>>,
    version: String,
}

/// The declaration of a schedule as stored, at its version ([`VERSION`]): what declares it again
/// unchanged.
pub async fn get_declaration(
    pool: &Pool<Postgres>,
    schedule_id: &str,
) -> Result<Option<ScheduleCreate>, Error> {
    let sql = format!(
        "SELECT s.rule, s.tz, s.until, s.start_at, s.delay, s.meta, s.headers, s.body,
            {VERSION} AS version
        FROM schedules AS s WHERE s.schedule_id = $1"
    );
    let row = sqlx::query_as::<_, DeclarationRow>(sqlx::AssertSqlSafe(sql))
        .bind(schedule_id)
        .fetch_optional(pool)
        .await?;
    let Some(DeclarationRow {
        rule,
        tz,
        until,
        start_at,
        delay,
        meta,
        headers,
        body,
        version,
    }) = row
    else {
        return Ok(None);
    };
    let schedule = JobSchedule::from_row(&rule, &tz, until)
        .map_err(|e| Error::invalid(e.parameter, e.detail))?;
    let key =
        JobKey::try_from(schedule_id.to_owned()).map_err(|rule| Error::invalid("id", rule))?;
    let delay = delay
        .map(|secs| Delay::try_from(i64::from(secs)))
        .transpose()
        .map_err(|rule| Error::invalid("delay", rule))?;
    let declaration = ScheduleCreate {
        key: Some(key),
        schedule,
        start_at,
        delay,
        meta,
        headers,
        body: body.map(Into::into),
        expected_version: Some(version),
    };
    Ok(Some(declaration))
}
