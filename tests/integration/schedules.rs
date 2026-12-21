//! Schedule declarations, runs, pause and resume, retention and the migration `0003`.

use std::{net::SocketAddr, sync::Arc};

use chrono::{DateTime, Duration, Utc};
use hyper::{Method, StatusCode};
use irisqo::{
    db,
    models::JobWithAttempt,
    services::{jobrunner, retentionservice::RetentionService},
};
use sqlx::{PgPool, Row as _};

use crate::common;

/// The state of a schedule that is not its declaration.
#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Row {
    next_id: Option<i64>,
    next_at: Option<DateTime<Utc>>,
    last_id: Option<i64>,
    paused: bool,
}

#[derive(Debug)]
struct Declared {
    status: StatusCode,
    id: i64,
    key: Option<String>,
}

struct Api {
    state: Arc<irisqo::AppState>,
    addr: SocketAddr,
    pool: PgPool,
}

impl Api {
    async fn new(pool: PgPool) -> Self {
        let state = common::state(pool.clone());
        let addr = common::spawn_app(&state).await;
        Self { state, addr, pool }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        json: &str,
    ) -> hyper::Response<hyper::body::Incoming> {
        let uri = format!("http://{}/api/v1/{path}", self.addr);
        let headers = [("content-type", "application/json")];
        common::send(&self.state, method, &uri, &headers, json).await
    }

    async fn post(&self, path: &str) -> StatusCode {
        self.call(Method::POST, path, "").await.status()
    }

    async fn declare(&self, schedule_id: &str, json: &str) -> Declared {
        let response = self
            .call(Method::PUT, &format!("schedules/{schedule_id}"), json)
            .await;
        Declared {
            status: response.status(),
            id: common::header(&response, "irisqo-job-id")
                .and_then(|id| id.parse().ok())
                .unwrap_or_default(),
            key: common::header(&response, "irisqo-job-key"),
        }
    }

    /// Runs the schedule now (`schedule_id` as in a path): the id of the new job.
    async fn run_now(&self, schedule_id: &str) -> i64 {
        let response = self
            .call(Method::POST, &format!("schedules/{schedule_id}/run"), "")
            .await;
        assert_eq!(response.status(), StatusCode::CREATED, "{schedule_id}");
        common::header(&response, "irisqo-job-id")
            .and_then(|id| id.parse().ok())
            .expect("the id of the run")
    }

    async fn row(&self, schedule_id: &str) -> Row {
        sqlx::query_as(
            "SELECT next_id, next_at, last_id, paused FROM schedule_runs WHERE schedule_id = $1",
        )
        .bind(schedule_id)
        .fetch_one(&self.pool)
        .await
        .expect("the schedule")
    }

    async fn runs(&self, schedule_id: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE schedule_id = $1")
            .bind(schedule_id)
            .fetch_one(&self.pool)
            .await
            .expect("count")
    }

    /// The attempt of a run waiting in `scheduled`: above 0, a retry.
    async fn attempt(&self, job_id: i64) -> i32 {
        sqlx::query_scalar("SELECT attempt FROM scheduled WHERE id = $1")
            .bind(job_id)
            .fetch_one(&self.pool)
            .await
            .expect("a scheduled run")
    }

    async fn timeout(&self, job_id: i64) -> i64 {
        sqlx::query_scalar("SELECT (meta->>'timeout')::bigint FROM jobs WHERE id = $1")
            .bind(job_id)
            .fetch_one(&self.pool)
            .await
            .expect("the timeout")
    }

    /// Takes the run `next_id` of the schedule to the workers, as the scheduler does when its time
    /// comes, and claims it: it is running.
    async fn start(&self, schedule_id: &str) -> Vec<JobWithAttempt> {
        sqlx::query(
            "UPDATE scheduled SET at = to_timestamp(1)
            WHERE id = (SELECT next_id FROM schedule_runs WHERE schedule_id = $1)",
        )
        .bind(schedule_id)
        .execute(&self.pool)
        .await
        .expect("make the run due");
        db::jobqueue::enqueue_scheduled(&self.pool, &self.state.instance_id, 10_000)
            .await
            .expect("enqueue_scheduled");
        common::fetch(&self.state, 1000).await
    }

    async fn finish(&self, jobs: Vec<JobWithAttempt>) {
        for job in jobs {
            jobrunner::job_run(&self.state, job).await;
        }
    }

    /// The run `next_id` of the schedule runs and completes.
    async fn complete(&self, schedule_id: &str) {
        let jobs = self.start(schedule_id).await;
        assert_eq!(jobs.len(), 1);
        self.finish(jobs).await;
    }

    /// Declares the schedule again as it is: `200` with its last run, and nothing changed.
    async fn assert_same(&self, schedule_id: &str, json: &str) -> Declared {
        let before = (self.row(schedule_id).await, self.runs(schedule_id).await);
        let declared = self.declare(schedule_id, json).await;
        assert_eq!(declared.status, StatusCode::OK, "{schedule_id}");
        assert_eq!(Some(declared.id), before.0.last_id, "{schedule_id}");
        let after = (self.row(schedule_id).await, self.runs(schedule_id).await);
        assert_eq!(before, after, "{schedule_id}");
        declared
    }
}

fn interval(extra: &str) -> String {
    format!(r#"{{"url":"noop://x","interval":3600{extra}}}"#)
}

/// An [`interval`] whose run fails and is retried once, an hour later.
fn retried(addr: SocketAddr, extra: &str) -> String {
    format!(
        r#"{{"url":"http://{addr}/echo?status=503","interval":3600{extra},
        "retry":{{"policy":"fixed","count":1,"delay":3600}}}}"#
    )
}

/// The next full hour: the time of the first run of an interval of an hour.
fn next_hour() -> i64 {
    (Utc::now().timestamp() / 3600 + 1) * 3600
}

fn time(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).expect("a time")
}

/// One pass of retention over the schedules.
async fn purge(pool: &PgPool) -> anyhow::Result<u64> {
    Ok(db::retention::purge_schedules(&mut *pool.acquire().await?).await?)
}

const YEAR_2100: i64 = 4_102_444_800;

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_same_declaration_changes_nothing_whatever_the_schedule_is_doing(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    // two runs at most: the first is within the hour, the second an hour after it
    let json = interval(&format!(r#","until":{}"#, Utc::now().timestamp() + 7200));

    assert_eq!(
        api.declare("waiting", &json).await.status,
        StatusCode::CREATED
    );
    api.assert_same("waiting", &json).await;

    api.declare("running", &json).await;
    let jobs = api.start("running").await;
    api.assert_same("running", &json).await;
    api.finish(jobs).await;
    // the run that went on is the last one now
    api.assert_same("running", &json).await;

    api.declare("paused", &json).await;
    assert_eq!(
        api.post("schedules/paused/pause").await,
        StatusCode::NO_CONTENT
    );
    api.assert_same("paused", &json).await;
    assert!(api.row("paused").await.paused);

    // both of its runs are done, and the second left no time before `until`
    api.declare("ended", &json).await;
    api.complete("ended").await;
    api.complete("ended").await;
    assert_eq!(api.row("ended").await.next_at, None);
    api.assert_same("ended", &json).await;

    let cancelled = api.declare("cancelled", &json).await;
    assert_eq!(
        api.post(&format!("jobs/{}/cancel", cancelled.id)).await,
        StatusCode::NO_CONTENT
    );
    api.assert_same("cancelled", &json).await;

    let deleted = api.declare("deleted", &json).await;
    let response = api
        .call(Method::DELETE, &format!("jobs/{}", deleted.id), "")
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let again = api.assert_same("deleted", &json).await;
    assert_eq!(again.key, None, "the job is gone, so is its key");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn each_field_of_the_declaration_alone_changes_the_schedule(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let base = r#"{"url":"noop://x","cron":"0 9 * * *"}"#;
    let variants = [
        ("rule", r#"{"url":"noop://x","cron":"0 10 * * *"}"#),
        (
            "tz",
            r#"{"url":"noop://x","cron":"0 9 * * *","tz":"Europe/Berlin"}"#,
        ),
        (
            "until",
            r#"{"url":"noop://x","cron":"0 9 * * *","until":4102444800}"#,
        ),
        (
            "start_at",
            r#"{"url":"noop://x","cron":"0 9 * * *","at":4102444800}"#,
        ),
        (
            "delay",
            r#"{"url":"noop://x","cron":"0 9 * * *","delay":600}"#,
        ),
        (
            "url",
            r#"{"url":"http://localhost:1/x","cron":"0 9 * * *"}"#,
        ),
        (
            "meta",
            r#"{"url":"noop://x","cron":"0 9 * * *","timeout":1234}"#,
        ),
        (
            "headers",
            r#"{"url":"noop://x","cron":"0 9 * * *","headers":{"x-a":"1"}}"#,
        ),
        (
            "body",
            r#"{"url":"noop://x","cron":"0 9 * * *","body":"payload"}"#,
        ),
    ];
    for (field, json) in variants {
        let id = format!("changed-{field}");
        let first = api.declare(&id, base).await;
        assert_eq!(first.status, StatusCode::CREATED, "{field}");
        let changed = api.declare(&id, json).await;
        assert_eq!(changed.status, StatusCode::OK, "{field}");
        assert_ne!(changed.id, first.id, "{field}: a new run");
        assert_eq!(
            common::processed_status(&pool, first.id).await.as_deref(),
            Some("cancelled"),
            "{field}: the old run is taken back"
        );
        assert_eq!(api.row(&id).await.next_id, Some(changed.id), "{field}");
        api.assert_same(&id, json).await;
    }

    // the trace context of the declaration is not part of it
    let traced = "{\"traceparent\": \"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01\", \"tracestate\": \"a=b\"}";
    sqlx::query("UPDATE schedules SET meta = meta || $1::jsonb WHERE schedule_id = 'changed-rule'")
        .bind(traced)
        .execute(&pool)
        .await?;
    api.assert_same("changed-rule", variants[0].1).await;
    let stored: serde_json::Value =
        sqlx::query_scalar("SELECT meta FROM schedules WHERE schedule_id = 'changed-rule'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored["tracestate"], "a=b",
        "the declaration is not rewritten"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_start_in_the_past_declared_twice_is_the_same_and_without_it_a_change(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let past = interval(r#","at":1000000000"#);
    assert_eq!(api.declare("s", &past).await.status, StatusCode::CREATED);
    api.assert_same("s", &past).await;
    let without = api.declare("s", &interval("")).await;
    assert_eq!(without.status, StatusCode::OK);
    assert_eq!(api.row("s").await.last_id, Some(without.id), "a new run");
    assert_eq!(api.runs("s").await, 2);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_delay_declared_again_later_is_the_same(pool: PgPool) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let json = r#"{"url":"noop://x","interval":1,"delay":3}"#;
    assert_eq!(api.declare("s", json).await.status, StatusCode::CREATED);
    // the first run is at least 3 s from the first declaration, and `until` is just after it
    let until = Utc::now().timestamp() + 5;
    let ending = format!(r#"{{"url":"noop://x","interval":1,"delay":3,"until":{until}}}"#);
    assert_eq!(api.declare("t", &ending).await.status, StatusCode::CREATED);
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    api.assert_same("s", json).await;
    api.assert_same("t", &ending).await;
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_delay_over_the_limit_is_refused(pool: PgPool) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let response = api
        .call(
            Method::PUT,
            "schedules/s",
            r#"{"url":"noop://x","interval":60,"delay":1000000000}"#,
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_declaration_with_no_run_before_until_is_refused_and_changes_nothing(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let json = interval("");
    api.declare("s", &json).await;
    let before = (api.row("s").await, api.runs("s").await);
    let none = interval(r#","until":1"#);
    assert_eq!(
        api.declare("s", &none).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api.declare("new", &none).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(before, (api.row("s").await, api.runs("s").await));
    // the declaration written before the refusal is rolled back
    api.assert_same("s", &json).await;
    let created = common::count(
        &api.pool,
        "SELECT count(*) FROM schedules WHERE schedule_id = 'new'",
    )
    .await;
    assert_eq!(created, 0, "the schedule that was refused is not there");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_changed_declaration_during_a_run_or_its_retry_applies_from_the_next_run(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let declaration = |timeout: i64| retried(api.addr, &format!(r#","timeout":{timeout}"#));
    let old = api.declare("s", &declaration(1000)).await;

    // running: the run goes on and stays the current one, no second run
    let running = api.start("s").await;
    let before = api.row("s").await;
    let declared = api.declare("s", &declaration(2000)).await;
    assert_eq!((declared.status, declared.id), (StatusCode::OK, old.id));
    assert_eq!(
        api.row("s").await,
        Row {
            next_id: Some(old.id),
            last_id: Some(old.id),
            ..before
        }
    );
    assert_eq!(api.runs("s").await, 1);

    // its retry is waiting: the same
    api.finish(running).await;
    assert_eq!(api.attempt(old.id).await, 1);
    let declared = api.declare("s", &declaration(3000)).await;
    assert_eq!((declared.status, declared.id), (StatusCode::OK, old.id));
    assert_eq!(api.runs("s").await, 1);

    // its result makes the next run from the last declaration
    api.complete("s").await;
    let row = api.row("s").await;
    assert_ne!(row.next_id, Some(old.id));
    assert_eq!(api.runs("s").await, 2);
    assert_eq!(api.timeout(row.next_id.expect("the next run")).await, 3000);
    assert_eq!(
        common::count(
            &pool,
            "SELECT count(*) FROM history WHERE kind = 'cancelled'"
        )
        .await,
        0
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_changed_declaration_after_the_current_run_was_cancelled_makes_a_new_run(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let old = api.declare("s", &interval("")).await;
    assert_eq!(
        api.post(&format!("jobs/{}/cancel", old.id)).await,
        StatusCode::NO_CONTENT
    );

    // the run is processed, not in a queue: nothing goes on, the declaration makes a run
    let declared = api.declare("s", &interval(r#","timeout":4321"#)).await;
    assert_eq!(declared.status, StatusCode::OK);
    assert_ne!(declared.id, old.id);
    assert_eq!(api.row("s").await.next_id, Some(declared.id));
    assert_eq!(api.timeout(declared.id).await, 4321);
    assert_eq!(api.runs("s").await, 2);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_changed_declaration_during_a_claim_in_flight_leaves_the_claimed_run_alone(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let old = api.declare("s", &interval("")).await;
    common::enqueue_all_scheduled(&api.state).await;

    // a worker claims the run and has not committed: the cancel waits for it
    let mut claim = pool.begin().await?;
    sqlx::query(
        "WITH e AS (DELETE FROM enqueued WHERE id = $1 RETURNING id, attempt)
        INSERT INTO claimed(id, attempt, instance_id, until)
        SELECT id, attempt, 'worker', now() + interval '1 hour' FROM e",
    )
    .bind(old.id)
    .execute(&mut *claim)
    .await?;
    let changed = interval(r#","timeout":4321"#);
    let (declared, committed) = tokio::join!(api.declare("s", &changed), async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        claim.commit().await
    });
    committed?;

    assert_eq!((declared.status, declared.id), (StatusCode::OK, old.id));
    assert_eq!(api.row("s").await.next_id, Some(old.id));
    assert_eq!(api.runs("s").await, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_pause_keeps_the_retry_of_a_run_that_has_started(pool: PgPool) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let run = api.declare("s", &retried(api.addr, "")).await;
    let running = api.start("s").await;
    api.finish(running).await;

    assert_eq!(api.post("schedules/s/pause").await, StatusCode::NO_CONTENT);
    assert_eq!(api.attempt(run.id).await, 1);
    assert_eq!(api.row("s").await.next_id, Some(run.id));

    // its last attempt fails: paused, the schedule keeps only its next time
    api.complete("s").await;
    let row = api.row("s").await;
    assert_eq!((row.next_id, row.paused), (None, true));
    assert_eq!(api.runs("s").await, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_changed_declaration_during_a_run_gives_the_next_run_its_first_time(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    const YEAR_2099: i64 = YEAR_2100 - 365 * 86_400;
    let at = |secs: i64| format!(r#","at":{secs}"#);

    api.declare("at", &interval("")).await;
    let running = api.start("at").await;
    api.declare("at", &interval(&at(YEAR_2100))).await;
    assert_eq!(api.row("at").await.next_at, Some(time(YEAR_2100 + 3600)));
    api.finish(running).await;
    assert_eq!(api.row("at").await.next_at, Some(time(YEAR_2100 + 3600)));

    // the last declaration wins: an earlier `at`, or none
    // `Some`: the time of the next run, `None`: one before 2099
    for (id, last, next) in [
        ("earlier", at(YEAR_2099), Some(YEAR_2099 + 3600)),
        ("none", String::new(), None),
    ] {
        api.declare(id, &interval("")).await;
        let running = api.start(id).await;
        api.declare(id, &interval(&at(YEAR_2100))).await;
        api.declare(id, &interval(&format!(r#"{last},"timeout":4321"#)))
            .await;
        api.finish(running).await;
        let next_at = api.row(id).await.next_at.expect("a next run");
        match next {
            Some(next) => assert_eq!(next_at, time(next), "{id}"),
            None => assert!(next_at < time(YEAR_2099), "{id}: {next_at}"),
        }
    }

    api.declare("delay", &interval("")).await;
    let running = api.start("delay").await;
    let start = Utc::now() + Duration::seconds(86_400);
    api.declare("delay", &interval(r#","delay":86400"#)).await;
    api.finish(running).await;
    let next_at = api.row("delay").await.next_at.expect("a next run");
    assert!(
        next_at > start && next_at <= start + Duration::seconds(3601),
        "{next_at}"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_resume_after_a_changed_declaration_runs_on_the_grid_of_its_rule(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    // the retry of the run waits; a start off the grid, then the retry cancelled by hand
    let run = api.declare("grid", &retried(api.addr, "")).await;
    let running = api.start("grid").await;
    api.finish(running).await;
    assert_eq!(api.attempt(run.id).await, 1);
    let off_grid = format!(r#","at":{}"#, YEAR_2100 + 137);
    api.declare("grid", &retried(api.addr, &off_grid)).await;
    assert_eq!(
        api.post(&format!("jobs/{}/cancel", run.id)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        api.post("schedules/grid/resume").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(api.row("grid").await.next_at, Some(time(YEAR_2100 + 3600)));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_resume_after_a_changed_declaration_runs_within_its_until(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    // a run of 2100 retried by hand on a pause, then an `until` before it
    let run = api
        .declare("until", &interval(&format!(r#","at":{YEAR_2100}"#)))
        .await;
    api.post("schedules/until/pause").await;
    assert_eq!(
        api.post(&format!("jobs/{}/retry", run.id)).await,
        StatusCode::NO_CONTENT
    );
    let until = Utc::now() + Duration::days(2);
    api.declare(
        "until",
        &interval(&format!(r#","until":{}"#, until.timestamp())),
    )
    .await;
    assert_eq!(
        api.post(&format!("jobs/{}/cancel", run.id)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        api.post("schedules/until/resume").await,
        StatusCode::NO_CONTENT
    );
    let next_at = api.row("until").await.next_at.expect("a next run");
    assert!(next_at <= until, "{next_at}");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_changed_declaration_of_a_paused_schedule_during_its_run_leaves_the_run_current(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let old = api.declare("s", &interval("")).await;
    let running = api.start("s").await;
    api.post("schedules/s/pause").await;

    let declared = api.declare("s", &interval(r#","timeout":4321"#)).await;
    assert_eq!((declared.status, declared.id), (StatusCode::OK, old.id));
    assert_eq!(api.row("s").await.next_id, Some(old.id));

    // a resume while it runs makes no second run
    assert_eq!(api.post("schedules/s/resume").await, StatusCode::NO_CONTENT);
    assert_eq!(api.runs("s").await, 1);
    api.finish(running).await;
    let row = api.row("s").await;
    assert_ne!(row.next_id, Some(old.id));
    assert_eq!(api.runs("s").await, 2);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_changed_declaration_of_a_paused_schedule_leaves_it_paused_with_no_run(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let old = api.declare("s", &interval("")).await;
    api.post("schedules/s/pause").await;

    let changed = interval(&format!(r#","at":{YEAR_2100},"timeout":4321"#));
    let declared = api.declare("s", &changed).await;
    assert_eq!(declared.status, StatusCode::OK);
    assert_eq!(declared.id, old.id, "the last run, no new one");
    assert_eq!(
        api.row("s").await,
        Row {
            next_id: None,
            next_at: Some(time(YEAR_2100 + 3600)),
            last_id: Some(old.id),
            paused: true,
        }
    );
    assert_eq!(api.runs("s").await, 1);
    api.assert_same("s", &changed).await;

    // the old run, retried by hand, is not a slot of the new declaration
    let before = api.row("s").await;
    assert_eq!(
        api.post(&format!("jobs/{}/retry", old.id)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(common::run_enqueued(&api.state).await, 1);
    assert_eq!(api.row("s").await, before);
    assert_eq!(api.runs("s").await, 1);

    // resumed, it runs at the time of the new declaration with its request
    assert_eq!(api.post("schedules/s/resume").await, StatusCode::NO_CONTENT);
    let row = api.row("s").await;
    assert!(!row.paused);
    assert_eq!(row.next_at, Some(time(YEAR_2100 + 3600)));
    let (at, timeout): (DateTime<Utc>, i64) = sqlx::query_as(
        "SELECT sc.at, (j.meta->>'timeout')::bigint FROM scheduled AS sc
        JOIN jobs AS j ON j.id = sc.id WHERE sc.id = $1",
    )
    .bind(row.next_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!((at, timeout), (time(YEAR_2100 + 3600), 4321));
    Ok(())
}

/// One declaration of the schedule `id`, its run retried by hand on a pause and completed, then
/// the schedule resumed and declared as it was: a time runs once.
async fn pause_retry_resume_declare(api: &Api, id: &str, json: &str) -> (Declared, Row) {
    let run = api.declare(id, json).await;
    assert_eq!(run.status, StatusCode::CREATED);
    assert_eq!(
        api.post(&format!("schedules/{id}/pause")).await,
        StatusCode::NO_CONTENT
    );
    let retry = format!("jobs/{}/retry", run.id);
    assert_eq!(api.post(&retry).await, StatusCode::NO_CONTENT);
    assert_eq!(common::run_enqueued(&api.state).await, 1);
    assert_eq!(
        common::processed_status(&api.pool, run.id).await.as_deref(),
        Some("completed")
    );
    let after = api.row(id).await;
    assert_eq!(after.next_id, None, "a slot is counted once");
    // a second retry of the same run does not move the time on
    assert_eq!(api.post(&retry).await, StatusCode::NO_CONTENT);
    assert_eq!(common::run_enqueued(&api.state).await, 1);
    assert_eq!(api.row(id).await, after);

    assert_eq!(
        api.post(&format!("schedules/{id}/resume")).await,
        StatusCode::NO_CONTENT
    );
    let resumed = api.row(id).await;
    api.assert_same(id, json).await;
    assert_eq!(api.row(id).await, resumed);
    (run, resumed)
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_slot_retried_on_a_pause_is_delivered_once_of_a_regular_interval(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let slot = next_hour();
    let (run, row) = pause_retry_resume_declare(&api, "s", &interval("")).await;
    assert_eq!(row.next_at, Some(time(slot + 3600)));
    assert_ne!(row.next_id, Some(run.id));
    let at: Vec<DateTime<Utc>> =
        sqlx::query_scalar("SELECT scheduled_at FROM jobs WHERE schedule_id = 's' ORDER BY id")
            .fetch_all(&pool)
            .await?;
    assert_eq!(at, [time(slot), time(slot + 3600)], "one run for each slot");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_slot_retried_on_a_pause_is_delivered_once_of_a_future_start(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let json = interval(&format!(r#","at":{YEAR_2100}"#));
    let (_, row) = pause_retry_resume_declare(&api, "s", &json).await;
    assert_eq!(row.next_at, Some(time(YEAR_2100 + 7200)));
    let at: Vec<DateTime<Utc>> =
        sqlx::query_scalar("SELECT scheduled_at FROM jobs WHERE schedule_id = 's' ORDER BY id")
            .fetch_all(&pool)
            .await?;
    assert_eq!(at, [time(YEAR_2100 + 3600), time(YEAR_2100 + 7200)]);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_last_slot_run_early_on_a_pause_leaves_nothing_to_resume(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    // the first run is the last one: its time is `until`
    let json = interval(&format!(r#","until":{}"#, next_hour()));
    let (run, row) = pause_retry_resume_declare(&api, "s", &json).await;
    assert_eq!(
        row,
        Row {
            next_id: None,
            next_at: None,
            last_id: Some(run.id),
            paused: false,
        }
    );
    assert_eq!(api.runs("s").await, 1);
    assert_eq!(api.post("schedules/s/resume").await, StatusCode::NO_CONTENT);
    assert_eq!(api.row("s").await, row);
    assert_eq!(api.runs("s").await, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn cancelling_or_deleting_the_current_run_stops_the_schedule_until_a_resume(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let json = interval("");
    for (id, delete) in [("cancelled", false), ("deleted", true)] {
        let run = api.declare(id, &json).await;
        let before = api.row(id).await;
        let status = if delete {
            api.call(Method::DELETE, &format!("jobs/{}", run.id), "")
                .await
                .status()
        } else {
            api.post(&format!("jobs/{}/cancel", run.id)).await
        };
        assert_eq!(status, StatusCode::NO_CONTENT, "{id}");
        assert_eq!(api.row(id).await, before, "{id}: the schedule is as it was");

        api.assert_same(id, &json).await;
        assert_eq!(
            common::count(&api.pool, "SELECT count(*) FROM scheduled").await,
            0
        );

        // resumed, with no pause: the run is made at its time
        assert_eq!(
            api.post(&format!("schedules/{id}/resume")).await,
            StatusCode::NO_CONTENT
        );
        let after = api.row(id).await;
        assert_ne!(after.next_id, before.next_id, "{id}");
        assert_eq!(after.next_id, after.last_id, "{id}");
        assert_eq!(
            after.next_at, before.next_at,
            "{id}: its time is still ahead"
        );
        assert_eq!(
            common::count(&api.pool, "SELECT count(*) FROM scheduled").await,
            1,
            "{id}"
        );
        assert_eq!(
            api.post(&format!("schedules/{id}/resume")).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(api.row(id).await, after, "{id}");
        sqlx::query("DELETE FROM scheduled")
            .execute(&api.pool)
            .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_pause_longer_than_the_retention_keeps_the_schedule_and_resume_makes_a_run(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let json = interval("");
    let old = api.declare("s", &json).await;
    api.post("schedules/s/pause").await;
    sqlx::query("UPDATE processed SET at = now() - interval '400 days'")
        .execute(&pool)
        .await?;
    RetentionService::new(Arc::clone(&api.state)).purge().await;
    assert_eq!(api.runs("s").await, 0, "the job is gone");
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules").await,
        1
    );

    let same = api.assert_same("s", &json).await;
    assert_eq!((same.id, same.key), (old.id, None));
    assert_eq!(api.post("schedules/s/resume").await, StatusCode::NO_CONTENT);
    let row = api.row("s").await;
    assert_ne!(row.next_id, Some(old.id));
    assert_eq!(row.next_id, row.last_id);
    assert_eq!(api.runs("s").await, 1, "a run from the declaration");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn retention_deletes_only_a_schedule_that_has_ended_unpaused_without_jobs(
    pool: PgPool,
) -> anyhow::Result<()> {
    let insert = "WITH s AS (INSERT INTO schedules(schedule_id, rule, meta)
            VALUES ($1, '60', '{\"sink\": \"noop\"}'))
        INSERT INTO schedule_runs(schedule_id, next_id, next_at, paused) VALUES ($1, $2, $3, $4)";
    let later = Utc::now() + Duration::hours(1);
    for (id, next_id, next_at, paused) in [
        ("ended", None, None, false),
        ("ended-paused", None, None, true),
        ("paused", None, Some(later), true),
        ("stopped", None, Some(later), false),
        ("lost-job", Some(999_999_i64), Some(later), false),
    ] {
        sqlx::query(insert)
            .bind(id)
            .bind(next_id)
            .bind(next_at)
            .bind(paused)
            .execute(&pool)
            .await?;
    }
    // a finished schedule with a job left
    sqlx::query(
        "WITH s AS (INSERT INTO schedules(schedule_id, rule, meta) VALUES ('ended-with-job', '60', '{}'))
        INSERT INTO schedule_runs(schedule_id) VALUES ('ended-with-job')",
    )
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO jobs(meta, schedule_id) VALUES ('{}', 'ended-with-job')")
        .execute(&pool)
        .await?;

    assert_eq!(purge(&pool).await?, 1);
    let left: Vec<String> =
        sqlx::query_scalar("SELECT schedule_id FROM schedules ORDER BY schedule_id")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        left,
        [
            "ended-paused",
            "ended-with-job",
            "lost-job",
            "paused",
            "stopped"
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn retention_leaves_a_schedule_that_a_declaration_in_flight_gives_a_time(
    pool: PgPool,
) -> anyhow::Result<()> {
    sqlx::query(
        "WITH s AS (INSERT INTO schedules(schedule_id, rule, meta) VALUES ('s', '60', '{}'))
        INSERT INTO schedule_runs(schedule_id) VALUES ('s')",
    )
    .execute(&pool)
    .await?;
    // a declaration that has the row, and has not committed
    let mut declaration = pool.begin().await?;
    sqlx::query("SELECT 1 FROM schedules WHERE schedule_id = 's' FOR NO KEY UPDATE")
        .execute(&mut *declaration)
        .await?;
    sqlx::query("UPDATE schedule_runs SET next_at = now() + interval '1 hour'")
        .execute(&mut *declaration)
        .await?;
    let purging = tokio::spawn({
        let pool = pool.clone();
        async move { purge(&pool).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    declaration.commit().await?;
    assert_eq!(
        purging.await??,
        0,
        "the row is looked at again, with its time"
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules").await,
        1
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_schedule_paused_past_its_until_ends_on_resume_and_retention_deletes_it(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    api.declare("s", &interval("")).await;
    api.post("schedules/s/pause").await;
    // the time passes: its slot and its end are behind
    sqlx::raw_sql(
        "UPDATE schedule_runs SET next_at = now() - interval '2 hours';
        UPDATE schedules SET until = now() - interval '1 hour'",
    )
    .execute(&pool)
    .await?;
    assert_eq!(api.post("schedules/s/resume").await, StatusCode::NO_CONTENT);
    let row = api.row("s").await;
    assert_eq!((row.next_id, row.next_at, row.paused), (None, None, false));
    assert_eq!(api.runs("s").await, 1, "no run was made");

    sqlx::query("DELETE FROM jobs").execute(&pool).await?;
    assert_eq!(purge(&pool).await?, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_ui_shows_what_a_schedule_is_doing_and_its_button(pool: PgPool) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let json = interval(&format!(r#","until":{}"#, next_hour()));
    for id in ["active", "finished", "stopped"] {
        api.declare(id, &json).await;
    }
    api.declare(
        "paused",
        &json.replace("noop://x", "http://localhost:1/hook"),
    )
    .await;
    api.post("schedules/paused/pause").await;
    api.complete("finished").await;
    let run = api.row("stopped").await.next_id.expect("a run");
    assert_eq!(
        api.post(&format!("jobs/{run}/cancel")).await,
        StatusCode::NO_CONTENT
    );
    // a job that retention deleted is shown by the declaration
    sqlx::query("UPDATE jobs SET meta = '{\"sink\": \"noop\"}' WHERE schedule_id = 'active'")
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM jobs WHERE schedule_id = 'paused'")
        .execute(&pool)
        .await?;

    let uri = format!("http://{}/ui/schedules", api.addr);
    let (status, _, html) = crate::ui::send(&api.state, Method::GET, &uri, false, "").await;
    assert_eq!(status, StatusCode::OK);
    let row = |id: &str| {
        let from = html.find(&format!("title=\"{id}\"")).expect(id);
        let rest = &html[from..];
        &rest[..rest.find("</tr>").expect("the end of the row")]
    };
    assert!(
        row("paused").contains("http://localhost:1/hook"),
        "the declaration shows the request of a job that is gone"
    );
    for (id, label, pause, resume) in [
        ("active", "Active", true, false),
        ("paused", "Paused", false, true),
        ("finished", "Finished", false, false),
        ("stopped", "Stopped", false, true),
    ] {
        let html = row(id);
        assert!(html.contains(&format!(">{label}</span>")), "{id}: {html}");
        for (action, shown) in [("pause", pause), ("resume", resume)] {
            let form = format!("action=\"/ui/schedules/{id}/{action}\"");
            assert_eq!(html.contains(&form), shown, "{id} {action}: {html}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_rule_that_does_not_parse_stops_the_schedule_and_keeps_the_result_of_the_run(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let run = api.declare("s", &interval("")).await;
    sqlx::query("UPDATE schedules SET rule = 'not a rule'")
        .execute(&pool)
        .await?;
    api.complete("s").await;
    assert_eq!(
        common::processed_status(&pool, run.id).await.as_deref(),
        Some("completed")
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM claimed").await,
        0
    );
    let row = api.row("s").await;
    assert_eq!(row.next_id, None);
    assert!(
        row.next_at.is_some() && !row.paused,
        "stopped: not paused, not ended"
    );
    assert_eq!(api.runs("s").await, 1);

    // a resume cannot say when: a server error that changes nothing
    let before = api.row("s").await;
    assert_eq!(
        api.post("schedules/s/resume").await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(api.row("s").await, before);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_run_after_a_changed_declaration_has_its_request_and_a_retried_run_its_own(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let old = interval(r#","timeout":111"#);
    let new = interval(r#","timeout":222"#);
    api.declare("s", &old).await;
    api.complete("s").await;
    let second = api.row("s").await.next_id.expect("the second run");
    assert_eq!(api.timeout(second).await, 111);

    // the second run is taken back by the new declaration, and retried by hand
    let third = api.declare("s", &new).await;
    assert_eq!(api.timeout(third.id).await, 222);
    assert_eq!(
        api.post(&format!("jobs/{second}/retry")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(common::run_enqueued(&api.state).await, 1);
    assert_eq!(api.timeout(second).await, 111, "a job is not changed");
    assert_eq!(api.row("s").await.next_id, Some(third.id));

    // the third run goes on with the new request
    api.complete("s").await;
    let fourth = api.row("s").await.next_id.expect("the fourth run");
    assert_ne!(fourth, third.id);
    assert_eq!(api.timeout(fourth).await, 222);
    Ok(())
}

/// The schedule as `0002` left it, and then `0003`.
#[sqlx::test(migrations = false)]
async fn the_migration_copies_the_declaration_and_ends_a_schedule_whose_last_run_is_done(
    pool: PgPool,
) -> anyhow::Result<()> {
    static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./sql/migrations");
    let migration = |version| MIGRATOR.migrations.iter().find(|m| m.version == version);
    for version in [1, 2] {
        let sql = &migration(version).expect("migration").sql;
        sqlx::raw_sql(sql.as_str()).execute(&pool).await?;
    }
    let latest = migration(3).expect("0003");
    let past = "now() - interval '1 day'";
    let live = old_schedule(&pool, "live", "NULL", "scheduled").await?;
    old_schedule(&pool, "ended", past, "processed").await?;
    // before `0003` a finished schedule still had its last run as `next_id`
    let later = "now() + interval '30 seconds'";
    old_schedule(&pool, "done", later, "processed").await?;
    old_schedule(&pool, "cancelled", later, "cancelled").await?;
    old_schedule(&pool, "paused", later, "processed").await?;
    sqlx::query("UPDATE schedules SET paused = true WHERE schedule_id = 'paused'")
        .execute(&pool)
        .await?;
    let last = old_schedule(&pool, "last", past, "scheduled").await?;
    let others = ["enqueued", "waiting", "claimed"];
    for kind in others {
        old_schedule(&pool, kind, past, kind).await?;
    }
    // a schedule whose job retention deleted
    sqlx::query("INSERT INTO schedules(schedule_id, rule, next_id) VALUES ('lost', '60', 424242)")
        .execute(&pool)
        .await?;

    sqlx::raw_sql(latest.sql.as_str()).execute(&pool).await?;
    // the later migrations, for the code that runs the jobs below
    for later in MIGRATOR.migrations.iter().filter(|m| m.version > 3) {
        sqlx::raw_sql(later.sql.as_str()).execute(&pool).await?;
    }

    let ids: Vec<String> = sqlx::query_scalar("SELECT schedule_id FROM schedules ORDER BY 1")
        .fetch_all(&pool)
        .await?;
    assert_eq!(
        ids,
        [
            "cancelled",
            "claimed",
            "done",
            "ended",
            "enqueued",
            "last",
            "live",
            "paused",
            "waiting"
        ],
        "the one with no job is deleted"
    );
    for kind in others {
        let next_id: Option<i64> =
            sqlx::query_scalar("SELECT next_id FROM schedule_runs WHERE schedule_id = $1")
                .bind(kind)
                .fetch_one(&pool)
                .await?;
        assert!(next_id.is_some(), "{kind}: its last run is not done");
    }
    type Declaration = (
        Option<i64>,
        Option<i64>,
        serde_json::Value,
        serde_json::Value,
        Vec<u8>,
        Option<DateTime<Utc>>,
        Option<i32>,
    );
    let declaration: Declaration = sqlx::query_as(
        "SELECT r.next_id, r.last_id, meta, headers, body, start_at, delay
        FROM schedules JOIN schedule_runs AS r USING (schedule_id) WHERE schedule_id = 'live'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(declaration.0, Some(live));
    assert_eq!(declaration.1, Some(live));
    assert_eq!(declaration.2["timeout"], 1500);
    assert_eq!(declaration.3["x-a"], "1");
    assert_eq!(declaration.4, b"body");
    assert_eq!((declaration.5, declaration.6), (None, None));

    let state = |id: &'static str| {
        sqlx::query_as::<_, (Option<i64>, Option<DateTime<Utc>>)>(
            "SELECT next_id, next_at FROM schedule_runs WHERE schedule_id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
    };
    let (next_id, next_at) = state("ended").await?;
    assert_eq!(
        (next_id, next_at),
        (None, None),
        "ended by until, its run is done"
    );
    let (next_id, next_at) = state("done").await?;
    assert_eq!(
        (next_id, next_at),
        (None, None),
        "ended by its last run, done"
    );
    for id in ["cancelled", "paused"] {
        let (next_id, next_at) = state(id).await?;
        assert!(
            next_id.is_some() && next_at.is_some(),
            "{id}: stopped, a resume makes its run"
        );
    }
    let (next_id, next_at) = state("last").await?;
    assert_eq!(next_id, Some(last), "its last run is still waiting");
    assert!(next_at.is_some());

    // the last run, done, closes the schedule itself
    let app = common::state(pool.clone());
    common::enqueue_all_scheduled(&app).await;
    // the two scheduled runs, the enqueued one, the waiting one the claim promotes
    assert_eq!(common::run_enqueued(&app).await, 4);
    assert_eq!(state("last").await?, (None, None));
    assert_ne!(
        state("live").await?.0,
        Some(live),
        "a schedule with time goes on"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_schedule_row_has_its_last_run(pool: PgPool) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let run = api.declare("s", &interval("")).await;
    let response = api.call(Method::GET, "schedules/s", "").await;
    let body: serde_json::Value = serde_json::from_str(&common::text(response).await)?;
    assert_eq!(body["last_id"], run.id);
    api.complete("s").await;
    let response = api.call(Method::GET, "schedules/s", "").await;
    let body: serde_json::Value = serde_json::from_str(&common::text(response).await)?;
    assert_eq!(body["last_id"], body["next_id"]);
    assert_ne!(body["last_id"], run.id);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_run_now_queues_a_new_job_and_leaves_the_schedule_as_it_is(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let addr = api.addr;
    let json = format!(r#"{{"url":"http://{addr}/echo","interval":3600}}"#);
    let declared = api.declare("s", &json).await;
    api.declare("p", &json).await;
    api.post("schedules/p/pause").await;
    let rows = (api.row("s").await, api.row("p").await);

    let mut runs = Vec::new();
    for id in ["s", "s", "p"] {
        let response = api
            .call(Method::POST, &format!("schedules/{id}/run"), "")
            .await;
        assert_eq!(response.status(), StatusCode::CREATED, "{id}");
        assert_eq!(
            common::header(&response, "irisqo-schedule-id").as_deref(),
            Some(id)
        );
        let key = common::header(&response, "irisqo-job-key").expect("a key");
        assert!(key.starts_with(&format!("{id}-")), "{key}");
        let run: i64 = common::header(&response, "irisqo-job-id")
            .expect("an id")
            .parse()?;
        assert_ne!(run, declared.id);
        runs.push(run);
    }
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM enqueued").await,
        3,
        "each run is a new job in the queue now, also of a paused schedule"
    );
    assert_eq!(common::run_enqueued(&api.state).await, 3);
    for run in runs {
        assert_eq!(
            common::processed_status(&pool, run).await.as_deref(),
            Some("completed")
        );
    }
    assert_eq!(
        (api.row("s").await, api.row("p").await),
        rows,
        "the next run keeps its time and the pause stays"
    );
    assert_eq!(api.post("schedules/none/run").await, StatusCode::NOT_FOUND);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_run_now_of_a_flow_waits_for_its_place_without_a_time_of_the_rule(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    api.declare("s", &interval(r#","flow_key":"f""#)).await;
    let run = api.run_now("s").await;
    let (waiting, scheduled_at): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM waiting WHERE id = $1 AND flow_key = 'f'), scheduled_at
        FROM jobs WHERE id = $1",
    )
    .bind(run)
    .fetch_one(&pool)
    .await?;
    assert_eq!((waiting, scheduled_at), (1, None));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_ui_runs_a_schedule_now_and_its_page_tells_it_from_a_run_of_the_rule(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let first = api.declare("s", &interval("")).await.id;
    let uri = |path: &str| format!("http://{}/ui/schedules{path}", api.addr);
    let (_, _, html) = crate::ui::send(&api.state, Method::GET, &uri(""), false, "").await;
    assert!(html.contains("action=\"/ui/schedules/s/run\""), "{html}");

    let (status, headers, _) =
        crate::ui::send(&api.state, Method::POST, &uri("/s/run"), true, "").await;
    assert_eq!(status, StatusCode::OK);
    let run: i64 = sqlx::query_scalar("SELECT id FROM enqueued")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        headers.get("hx-redirect").and_then(|v| v.to_str().ok()),
        Some(format!("/ui/jobs/{run}").as_str())
    );
    let job = |id: i64| format!("http://{}/ui/jobs/{id}", api.addr);
    let job_page = async |id: i64| {
        common::text(common::request(&api.state, Method::GET, &job(id)).await).await
    };
    let page = job_page(run).await;
    assert!(
        page.contains("<dt>Rule time</dt>") && page.contains(">run now<"),
        "{page}"
    );
    let page = job_page(first).await;
    assert!(
        page.contains("<dt>Rule time</dt>") && !page.contains(">run now<"),
        "{page}"
    );
    let (status, headers, _) =
        crate::ui::send(&api.state, Method::POST, &uri("/none/run"), false, "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get("location").and_then(|v| v.to_str().ok()),
        Some("/ui/schedules")
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_schedule_page_shows_its_declaration_and_its_runs_newest_first(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    // the id `nightly/a?b`, encoded
    let path = "/ui/schedules/nightly%2Fa%3Fb";
    let json = r#"{"url":"noop://x","interval":3600,"flow_key":"f","priority":3,
        "headers":{"x-tenant":"t1"},"body":"hello"}"#;
    let response = api
        .call(Method::PUT, "schedules/nightly%2Fa%3Fb", json)
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        common::header(&response, "location").as_deref(),
        Some("/api/v1/schedules/nightly%2Fa%3Fb")
    );
    let first_id: i64 = common::header(&response, "irisqo-job-id")
        .expect("an id")
        .parse()?;
    let manual = api.run_now("nightly%2Fa%3Fb").await;

    let state = &api.state;
    let get =
        |uri: String| async move { crate::ui::send(state, Method::GET, &uri, false, "").await };
    let (status, _, html) = get(format!("http://{}{path}", api.addr)).await;
    assert_eq!(status, StatusCode::OK);
    for text in [
        "noop",
        "every 1 h",
        "x-tenant",
        "hello",
        ">f<",
        ">3<",
        "run now",
        "Active",
    ] {
        assert!(html.contains(text), "{text}: {html}");
    }
    let (newest, older) = (
        html.find(&format!("/ui/jobs/{manual}\""))
            .expect("the run now"),
        html.find(&format!("/ui/jobs/{first_id}\""))
            .expect("the first run"),
    );
    assert!(newest < older, "newest first");
    // the run of the list; the chart names a run now in its legend and tooltips too
    assert_eq!(
        html.matches("Rule time </span>run now<").count(),
        1,
        "{html}"
    );
    assert!(html.contains(&format!("action=\"{path}/pause\"")), "{html}");
    assert!(!html.contains(">Older<"), "{html}");
    assert!(html.contains(&format!("hx-get=\"{path}\"")), "{html}");

    let (_, _, list) = get(format!("http://{}/ui/schedules", api.addr)).await;
    assert!(list.contains(&format!("href=\"{path}\"")), "{list}");
    let (_, _, job) = get(format!("http://{}/ui/jobs/{manual}", api.addr)).await;
    assert!(job.contains(&format!("href=\"{path}\"")), "{job}");

    let (status, _, _) = get(format!("http://{}/ui/schedules/none", api.addr)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn an_action_on_the_schedule_page_goes_back_to_that_page_and_its_deletion_to_the_list(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    api.declare("s", &interval("")).await;
    let page = format!("http://{}/ui/schedules/s", api.addr);
    let current = format!("{page}?live=0");
    let htmx = [("hx-request", "true"), ("hx-current-url", current.as_str())];
    let response = common::send(
        &api.state,
        Method::POST,
        &format!("{page}/pause"),
        &htmx,
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        common::header(&response, "location").as_deref(),
        Some("/ui/schedules/s?live=0")
    );
    let response = common::request_with(&api.state, Method::GET, &current, &htmx).await;
    let html = common::text(response).await;
    assert!(
        html.contains("id=\"schedule\"") && html.contains("Paused"),
        "{html}"
    );

    let response = common::send(
        &api.state,
        Method::POST,
        &format!("{page}/delete"),
        &htmx,
        "",
    )
    .await;
    assert_eq!(
        common::header(&response, "location").as_deref(),
        Some("/ui/schedules/s?live=0")
    );
    // the page that htmx follows to is gone: it goes to the list
    let response = common::request_with(&api.state, Method::GET, &current, &htmx).await;
    assert_eq!(
        common::header(&response, "hx-redirect").as_deref(),
        Some("/ui/schedules")
    );
    let response = common::request(&api.state, Method::GET, &page).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_list_pages_by_fifty_and_searches_the_id_and_the_url(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    for n in 0..101 {
        api.declare(&format!("s-{n:03}"), &interval("")).await;
    }
    sqlx::query(
        "UPDATE schedules SET meta = meta || '{\"url\": \"http://shop/Bill_1\"}'
        WHERE schedule_id IN ('s-000', 's-100')",
    )
    .execute(&pool)
    .await?;
    let get = async |path: &str| {
        let uri = format!("http://{}{path}", api.addr);
        let (status, _, html) = crate::ui::send(&api.state, Method::GET, &uri, false, "").await;
        assert_eq!(status, StatusCode::OK, "{path}");
        html
    };
    // the title of the id: once per row, in the order of the page
    let ids = |html: &str| -> Vec<String> {
        html.split("title=\"s-")
            .skip(1)
            .map(|rest| rest[..3].to_owned())
            .collect()
    };
    let expected =
        |from: i32, to: i32| -> Vec<String> { (from..=to).map(|n| format!("{n:03}")).collect() };

    let html = get("/ui/schedules").await;
    assert_eq!(ids(&html), expected(0, 49));
    assert!(!html.contains(">First<"), "{html}");
    assert!(
        html.contains("href=\"/ui/schedules?cursor=s-049\""),
        "{html}"
    );

    // a later page refreshes itself from its own URL
    let html = get("/ui/schedules?cursor=s-049").await;
    assert_eq!(ids(&html), expected(50, 99));
    assert!(
        html.contains("hx-get=\"/ui/schedules?cursor=s-049\""),
        "{html}"
    );
    let html = get("/ui/schedules?cursor=s-099&live=0").await;
    assert_eq!(ids(&html), expected(100, 100));
    assert!(!html.contains(">Next<"), "{html}");
    assert!(
        html.contains("href=\"/ui/schedules?live=0\""),
        "First: {html}"
    );
    let html = get("/ui/schedules?cursor=s-100").await;
    assert!(html.contains("No more schedules."), "{html}");

    // a part of the id, with its pages; exactly one page has no next
    let html = get("/ui/schedules?q=S-0").await;
    assert_eq!(ids(&html), expected(0, 49));
    assert!(
        html.contains("href=\"/ui/schedules?q=S-0&#38;cursor=s-049\""),
        "{html}"
    );
    let html = get("/ui/schedules?q=S-0&cursor=s-049").await;
    assert_eq!(ids(&html), expected(50, 99));
    assert!(!html.contains(">Next<"), "{html}");

    // a part of the URL; `_` and `%` match themselves
    let html = get("/ui/schedules?q=bill_").await;
    assert_eq!(ids(&html), ["000", "100"]);
    assert!(html.contains("value=\"bill_\""), "{html}");
    for q in ["s_0", "%25", "none"] {
        let html = get(&format!("/ui/schedules?q={q}")).await;
        assert!(html.contains("No match."), "{q}: {html}");
    }

    // a later page of a search emptied meanwhile: the matches before it are still there
    let html = get("/ui/schedules?q=s-&cursor=s-100").await;
    assert!(html.contains("No more schedules."), "{html}");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_schedule_called_table_has_its_page_and_the_runs_page_by_fifty(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    api.declare("table", &interval("")).await;
    for _ in 0..50 {
        api.run_now("table").await;
    }
    let uri = format!("http://{}/ui/schedules/table", api.addr);
    let page = async || crate::ui::send(&api.state, Method::GET, &uri, false, "").await;
    let (status, _, html) = page().await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("<h1>Schedule"),
        "the page, not the table: {html}"
    );
    assert_eq!(html.matches("<details id=\"job-").count(), 50);
    // without its own, the history takes `#schedule` of the page out of its answer: nothing
    assert!(
        html.contains("hx-select=\"\" hx-swap=\"innerHTML\""),
        "{html}"
    );
    assert!(html.contains(">Older<"), "51 runs: {html}");
    sqlx::query("DELETE FROM jobs WHERE id = (SELECT min(id) FROM jobs)")
        .execute(&pool)
        .await?;
    let (_, _, html) = page().await;
    assert!(!html.contains(">Older<"), "50 runs, one page: {html}");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_run_now_waits_for_no_result_and_retention_keeps_its_schedule(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    api.declare("s", &interval("")).await;
    // a run's result in progress: it holds the schedule's row
    let mut result = pool.begin().await?;
    sqlx::query("SELECT 1 FROM schedules WHERE schedule_id = 's' FOR NO KEY UPDATE")
        .execute(&mut *result)
        .await?;
    // if it waited, it would wait until the rollback; 10 s leaves room for a loaded machine
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        api.call(Method::POST, "schedules/s/run", ""),
    )
    .await
    .expect("a run now does not wait for the result");
    assert_eq!(run.status(), StatusCode::CREATED);
    result.rollback().await?;

    // a finished schedule with no jobs, and a run now not yet committed
    sqlx::raw_sql("DELETE FROM jobs; UPDATE schedule_runs SET next_id = NULL, next_at = NULL")
        .execute(&pool)
        .await?;
    let mut run_now = pool.begin().await?;
    sqlx::query("INSERT INTO jobs(meta, schedule_id) VALUES ('{}', 's')")
        .execute(&mut *run_now)
        .await?;
    assert_eq!(purge(&pool).await?, 0, "skipped");
    run_now.commit().await?;
    assert_eq!(purge(&pool).await?, 0, "it has a job");
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM jobs WHERE schedule_id = 's'").await,
        1
    );
    Ok(())
}

/// A schedule of `0002`: its run is the next one, `job` says where it is, `until` is SQL.
async fn old_schedule(pool: &PgPool, id: &str, until: &str, job: &str) -> anyhow::Result<i64> {
    let job_id: i64 = sqlx::query_scalar(
        "INSERT INTO jobs(meta, headers, body, key) VALUES
        ('{\"sink\": \"noop\", \"timeout\": 1500}', '{\"x-a\": \"1\"}', 'body', $1)
        RETURNING id",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO schedules(schedule_id, rule, next_id, next_at, until)
        VALUES ($1, '60', $2, now() + interval '1 minute', {until})"
    )))
    .bind(id)
    .bind(job_id)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE jobs SET schedule_id = $1 WHERE id = $2")
        .bind(id)
        .bind(job_id)
        .execute(pool)
        .await?;
    if let Some(status) = match job {
        "processed" => Some("completed"),
        "cancelled" => Some("cancelled"),
        _ => None,
    } {
        sqlx::query(
            "INSERT INTO processed(id, attempt, instance_id, status) VALUES ($1, 0, 'i', $2)",
        )
        .bind(job_id)
        .bind(status)
        .execute(pool)
        .await?;
    } else {
        let sql = match job {
            "enqueued" => "INSERT INTO enqueued(id) VALUES ($1)",
            "waiting" => "INSERT INTO waiting(id, flow_key) VALUES ($1, 'q')",
            "claimed" => {
                "INSERT INTO claimed(id, attempt, instance_id, until)
                VALUES ($1, 0, 'i', now() + interval '1 hour')"
            }
            _ => "INSERT INTO scheduled(id, at) VALUES ($1, now() + interval '1 minute')",
        };
        sqlx::query(sql).bind(job_id).execute(pool).await?;
    }
    Ok(job_id)
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_ui_changes_a_schedule_in_its_form_by_its_id_its_values_change_nothing_and_only_a_changed_declaration_refuses_an_old_form(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let json = format!(
        r#"{{"url":"http://{}/echo","cron":"0 9 * * *","tz":"Europe/Berlin",
            "headers":{{"authorization":"Bearer s"}},"callback":{{"url":"http://{}/echo"}}}}"#,
        api.addr, api.addr
    );
    assert_eq!(
        api.declare("daily", &json).await.status,
        StatusCode::CREATED
    );
    let ui = |path: &str| format!("http://{}{path}", api.addr);
    let page = common::text(
        common::request(&api.state, Method::GET, &ui("/ui/schedules/daily/edit")).await,
    )
    .await;
    for text in [
        "Change schedule daily",
        r#"name="schedule_of" value="daily""#,
        r#"name="zone" value="Europe/Berlin""#,
        r#"value="0 9 * * *""#,
        "••••",
        r#"value="daily" readonly"#,
    ] {
        assert!(page.contains(text), "{text}: {page}");
    }
    assert!(!page.contains("Bearer s"), "{page}");
    let version = page
        .split(r#"name="version" value=""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("a version")
        .to_owned();
    let declared = || async {
        sqlx::query_as::<_, (String, serde_json::Value, serde_json::Value)>(
            "SELECT rule, headers, meta - 'traceparent' - 'tracestate' FROM schedules WHERE schedule_id = 'daily'",
        )
        .fetch_one(&pool)
        .await
        .expect("the schedule")
    };
    let before = declared().await;
    // runs, a pause and a resume write the state of the runs, not the version of the declaration
    api.post("schedules/daily/pause").await;
    api.post("schedules/daily/resume").await;
    sqlx::query("UPDATE schedule_runs SET next_at = next_at + interval '1 day'")
        .execute(&pool)
        .await?;
    let send_as = |key: &str, cron: &str| {
        let form = format!(
            "method=POST&url=http%3A%2F%2F{}%2Fecho&content_type=&body=&when=now&repeat=cron&cron={cron}&tz=Asia%2FTokyo&retry=none&key={key}&schedule_of=daily&zone=Europe%2FBerlin&version={version}&header_name=authorization&header_value=%E2%80%A2%E2%80%A2%E2%80%A2%E2%80%A2",
            api.addr
        );
        let state = Arc::clone(&api.state);
        let uri = ui("/ui/jobs");
        async move { common::text(common::send(&state, Method::POST, &uri, &[], &form).await).await }
    };
    let send = |cron: &str| send_as("daily", cron);
    // the key is the id of the schedule changed: another key changes this one, not another
    let html = send_as("weekly", "0+9+*+*+*").await;
    assert!(
        html.contains("declared, no job queued"),
        "unchanged: {html}"
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules").await,
        1
    );
    let html = send("0+9+*+*+*").await;
    assert!(
        html.contains("declared, no job queued"),
        "unchanged: {html}"
    );
    assert_eq!(declared().await, before);

    let html = send("0+10+*+*+*").await;
    assert!(html.contains("queued"), "{html}");
    let (rule, headers, meta) = declared().await;
    assert_eq!(rule, "0 10 * * *");
    assert_eq!(
        (headers, meta),
        (before.1, before.2),
        "the hidden value and the callback stay"
    );

    // the form opened before the change
    let html = send("0+11+*+*+*").await;
    assert!(html.contains("the schedule changed since"), "{html}");
    assert_eq!(declared().await.0, "0 10 * * *");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_schedule_page_shows_the_runs_of_the_period_it_charts(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let run = api.declare("h", &interval("")).await.id;
    // the run of three hours ago, made a minute before, finished an hour later at its second attempt:
    // it is of the hour of its rule
    let at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "WITH d AS (DELETE FROM scheduled WHERE id = $1),
        j AS (
            UPDATE jobs SET scheduled_at = now() - interval '3 hours',
                created_at = now() - interval '3 hours 1 minute'
            WHERE id = $1 RETURNING scheduled_at
        ), p AS (
            INSERT INTO processed (id, attempt, instance_id, at, status, started_at)
            VALUES ($1, 1, 'test', now() - interval '2 hours', 'completed', now() - interval '2 hours 2 seconds')
        )
        SELECT scheduled_at FROM j",
    )
    .bind(run)
    .fetch_one(&pool)
    .await?;
    let hour = at.format("%Y-%m-%dT%H:00:00Z");
    let page = async |query: &str| {
        let uri = format!("http://{}/ui/schedules/h{query}", api.addr);
        let (status, _, html) = crate::ui::send(&api.state, Method::GET, &uri, false, "").await;
        assert_eq!(status, StatusCode::OK, "{query}");
        html
    };
    let link = format!("/ui/jobs/{run}\"");

    let day = page("").await;
    assert!(day.contains(&link), "{day}");
    for tile in ["Completed</span><strong>1<", "Retried</span><strong>1<"] {
        assert!(day.contains(tile), "{tile}: {day}");
    }
    assert!(
        day.contains(&format!("href=\"/ui/schedules/h?period=1h&#38;at={hour}\"")),
        "its bar opens its hour: {day}"
    );
    let its_hour = page(&format!("?period=1h&at={hour}")).await;
    assert!(its_hour.contains(&link), "{its_hour}");
    assert!(
        !its_hour.contains("hx-trigger=\"every 2s\""),
        "a past hour is not live"
    );
    let last_hour = page("?period=1h").await;
    assert!(!last_hour.contains(&link), "{last_hour}");
    assert!(
        last_hour.contains("Completed</span><strong>0<"),
        "{last_hour}"
    );
    assert!(
        last_hour.contains("hx-get=\"/ui/schedules/h?period=1h\""),
        "it refreshes its own period: {last_hour}"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_run_now_made_while_the_next_run_waits_leaves_that_run_in_its_period(
    pool: PgPool,
) -> anyhow::Result<()> {
    let api = Api::new(pool.clone()).await;
    let run = api.declare("w", &interval("")).await.id;
    let manual = api.run_now("w").await;
    // the run of the last hour was made an hour before its time, the run now half an hour before it
    let hour: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "WITH h AS (SELECT date_trunc('hour', now()) - interval '1 hour' AS at),
        d AS (DELETE FROM scheduled WHERE id = $1),
        r AS (
            UPDATE jobs SET scheduled_at = h.at, created_at = h.at - interval '1 hour'
            FROM h WHERE id = $1
        ), m AS (
            UPDATE jobs SET created_at = h.at - interval '30 minutes' FROM h WHERE id = $2
        ), p AS (
            INSERT INTO processed (id, attempt, instance_id, at, status, started_at)
            SELECT $1, 0, 'test', h.at + interval '2 seconds', 'completed', h.at + interval '1 second' FROM h
        )
        SELECT at FROM h",
    )
    .bind(run)
    .bind(manual)
    .fetch_one(&pool)
    .await?;
    let uri = format!(
        "http://{}/ui/schedules/w?period=1h&at={}",
        api.addr,
        hour.format("%Y-%m-%dT%H:%M:%SZ")
    );
    let (status, _, html) = crate::ui::send(&api.state, Method::GET, &uri, false, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&format!("/ui/jobs/{run}\"")), "{html}");
    assert!(html.contains("Completed</span><strong>1<"), "{html}");
    assert!(
        !html.contains(&format!("/ui/jobs/{manual}\"")),
        "of the hour before: {html}"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn run_job_now_takes_slot_of_schedule(pool: PgPool) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let json = format!(r#"{{"url":"http://{}/echo","interval":3600}}"#, api.addr);
    let run = api.declare("early", &json).await.id;
    let slot = api.row("early").await.next_at.expect("a slot");

    assert_eq!(
        api.post(&format!("jobs/{run}/run")).await,
        StatusCode::NO_CONTENT
    );
    api.finish(common::fetch(&api.state, 10).await).await;

    let row = api.row("early").await;
    assert_ne!(row.next_id, Some(run));
    assert_eq!(row.next_at, Some(slot + Duration::hours(1)));
    assert_eq!(api.runs("early").await, 2);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn claim_gives_lateness_only_of_due_run(pool: PgPool) -> anyhow::Result<()> {
    let api = Api::new(pool).await;
    let json = format!(r#"{{"url":"http://{}/echo","interval":3600}}"#, api.addr);
    let early = api.declare("early", &json).await.id;
    let due = api.declare("due", &json).await.id;
    sqlx::query("UPDATE jobs SET scheduled_at = now() - interval '1 minute' WHERE id = $1")
        .bind(due)
        .execute(&api.pool)
        .await?;
    for run in [early, due] {
        let status = api.post(&format!("jobs/{run}/run")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    let rows = sqlx::query(db::jobqueue::CLAIM_SQL)
        .bind(10)
        .bind(&api.state.instance_id)
        .bind(std::time::Duration::from_secs(60))
        .bind(true)
        .fetch_all(&api.pool)
        .await?;
    let late = |id: i64| -> Option<f64> {
        let row = rows.iter().find(|row| row.get::<i64, _>("id") == id);
        row.expect("claimed").get("late")
    };
    assert_eq!(late(early), None);
    assert!(late(due).is_some_and(|secs| secs >= 60.0));
    Ok(())
}
