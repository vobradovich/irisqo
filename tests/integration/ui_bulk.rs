//! An action on all the jobs of a list: their ids, then portions of them.

use std::net::SocketAddr;

use hyper::{Method, StatusCode};
use irisqo::{
    AppState,
    db::jobview::{ALL_MAX, SEARCH_WINDOW},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::common::{self, job_id};

async fn get(state: &AppState, addr: SocketAddr, query: &str) -> (StatusCode, String) {
    let uri = format!("http://{addr}/ui/bulk/ids?{query}");
    let response = common::request(state, Method::GET, &uri).await;
    (response.status(), common::text(response).await)
}

/// The ids of the jobs, then of those of schedules.
async fn ids(state: &AppState, addr: SocketAddr, query: &str) -> (Vec<i64>, Vec<i64>) {
    let (status, body) = get(state, addr, query).await;
    assert_eq!(status, StatusCode::OK, "{query}: {body}");
    let body: Value = serde_json::from_str(&body).expect("json");
    let list = |name: &str| {
        let pairs = body[name].as_array().expect("pairs").iter();
        pairs.map(|pair| pair[0].as_i64().expect("id")).collect()
    };
    (list("jobs"), list("runs"))
}

async fn act(
    state: &AppState,
    addr: SocketAddr,
    action: &str,
    status: &str,
    jobs: &[(i64, i32)],
) -> (StatusCode, Value) {
    let uri = format!("http://{addr}/ui/bulk/{action}/ids");
    let body = json!({ "status": status, "jobs": jobs }).to_string();
    common::send_json(state, Method::POST, &uri, &body).await
}

fn done(done: u64) -> (StatusCode, Value) {
    (StatusCode::OK, json!({ "done": done, "stopped": false }))
}

/// A schedule and its pending run.
async fn scheduled_run(state: &AppState, addr: SocketAddr, pool: &PgPool) -> (String, i64) {
    let target = format!("http://{addr}/echo?_interval=60");
    let response = common::create(state, addr, &target).await;
    let schedule = common::header(&response, "irisqo-schedule-id").expect("schedule-id");
    let run = sqlx::query_scalar("SELECT next_id FROM schedule_runs WHERE schedule_id = $1")
        .bind(&schedule)
        .fetch_one(pool)
        .await
        .expect("a run");
    (schedule, run)
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_ids_follow_filter_of_list(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let failed = job_id(&state, addr, &format!("{echo}?status=404&rare=partner")).await;
    let other = job_id(&state, addr, &format!("{echo}?status=404&_key=order-7")).await;
    common::run_enqueued(&state).await;
    job_id(&state, addr, &format!("{echo}?n=1")).await;
    assert_eq!(common::fetch(&state, 10).await.len(), 1, "one is running");
    let enqueued = job_id(&state, addr, &format!("{echo}?n=2")).await;
    let in_flow = job_id(&state, addr, &format!("{echo}?_flow_key=q")).await;
    let scheduled = job_id(&state, addr, &format!("{echo}?_delay=600")).await;
    let (_, run) = scheduled_run(&state, addr, &pool).await;

    for (query, expected) in [
        ("status=failed", vec![other, failed]),
        ("status=failed&q=rare%3Dpartner", vec![failed]),
        ("status=failed&q=order-7", vec![other]),
        ("status=failed&q=none-such", vec![]),
        ("status=failed&source=callbacks", vec![]),
        ("status=retrying", vec![]),
        ("status=waiting", vec![in_flow]),
        ("status=enqueued", vec![enqueued]),
        ("status=scheduled", vec![scheduled]),
        // the pending ones, not the running
        ("status=active", vec![scheduled, in_flow, enqueued]),
    ] {
        assert_eq!(ids(&state, addr, query).await.0, expected, "{query}");
    }
    let by_id = ids(&state, addr, &format!("status=failed&q={failed}")).await;
    assert_eq!(by_id.0, [failed]);
    // the jobs of schedules apart
    assert_eq!(ids(&state, addr, "status=scheduled").await.1, [run]);
    assert_eq!(ids(&state, addr, "status=active").await.1, [run]);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_ids_search_past_window_of_list(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let target = format!("http://{addr}/echo?status=404&rare=partner");
    let old = job_id(&state, addr, &target).await;
    sqlx::query("SELECT setval(pg_get_serial_sequence('jobs', 'id'), $1)")
        .bind(old + SEARCH_WINDOW * 3 / 2)
        .execute(&pool)
        .await?;
    let new = job_id(&state, addr, &target).await;
    common::run_enqueued(&state).await;
    let found = ids(&state, addr, "status=failed&q=rare%3Dpartner").await;
    assert_eq!(found.0, [new, old]);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_ids_refuse_unclear_or_too_many_jobs(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    for query in [
        "status=all",
        "status=completed",
        "status=processing",
        "status=failed&q=ab",
    ] {
        let (status, text) = get(&state, addr, query).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {text}");
    }

    let jobs = common::insert_enqueued(&pool, ALL_MAX as i32).await;
    assert_eq!(ids(&state, addr, "status=enqueued").await.0.len(), ALL_MAX);
    common::insert_enqueued(&pool, 1).await;
    let (status, text) = get(&state, addr, "status=enqueued").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.starts_with("More than 20000 jobs match"), "{text}");

    let portion: Vec<_> = jobs[..201].iter().map(|id| (*id, 0)).collect();
    let (status, _) = act(&state, addr, "cancel", "enqueued", &portion).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = act(&state, addr, "retry", "enqueued", &portion[..1]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = act(&state, addr, "delete", "enqueued", &portion[..1]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_ids_run_one_long_search_at_a_time(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let mut other = pool.begin().await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended(current_schema() || '#all_jobs', 0))",
    )
    .execute(&mut *other)
    .await?;
    for query in ["status=failed&q=shop.test", "status=failed&source=direct"] {
        let (status, text) = get(&state, addr, query).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        assert!(text.starts_with("Another search"), "{query}: {text}");
    }
    // by the status or an id alone it is short
    ids(&state, addr, "status=failed").await;
    ids(&state, addr, "status=failed&q=7").await;
    other.rollback().await?;
    ids(&state, addr, "status=failed&q=shop.test").await;
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_portion_skips_job_of_another_attempt(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let failed = job_id(&state, addr, &format!("{echo}?status=404")).await;
    common::run_enqueued(&state).await;

    // the answer is lost, the job runs and fails again, the portion is sent again
    let portion = [(failed, 0)];
    assert_eq!(
        act(&state, addr, "retry", "failed", &portion).await,
        done(1)
    );
    common::run_enqueued(&state).await;
    assert_eq!(
        act(&state, addr, "retry", "failed", &portion).await,
        done(0)
    );
    assert_eq!(
        act(&state, addr, "retry", "failed", &[(failed, 1)]).await,
        done(1)
    );

    // the same for the two others
    let delayed = format!("{echo}?status=503&_delay=600&_retry=3|fixed|60");
    let job = job_id(&state, addr, &delayed).await;
    let portion = [(job, 0)];
    assert_eq!(
        act(&state, addr, "run", "scheduled", &portion).await,
        done(1)
    );
    common::run_enqueued(&state).await;
    assert_eq!(
        act(&state, addr, "run", "retrying", &portion).await,
        done(0)
    );
    assert_eq!(
        act(&state, addr, "cancel", "retrying", &portion).await,
        done(0)
    );
    assert_eq!(
        act(&state, addr, "cancel", "retrying", &[(job, 1)]).await,
        done(1)
    );
    assert_eq!(
        common::processed_status(&pool, job).await.as_deref(),
        Some("cancelled")
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_cancel_leaves_schedule_running(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let (schedule, run) = scheduled_run(&state, addr, &pool).await;
    let job = job_id(&state, addr, &format!("http://{addr}/echo?_delay=600")).await;

    // even when the run is asked for
    let both = [(job, 0), (run, 0)];
    assert_eq!(
        act(&state, addr, "cancel", "scheduled", &both).await,
        done(1)
    );
    assert_eq!(common::processed_status(&pool, run).await, None);

    // a run cancelled by a pause is not sent by a retry of the cancelled jobs
    let pause = format!("http://{addr}/api/v1/schedules/{schedule}/pause");
    common::request(&state, Method::POST, &pause).await;
    assert_eq!(
        ids(&state, addr, "status=cancelled").await,
        (vec![job], vec![run])
    );
    assert_eq!(
        act(&state, addr, "retry", "cancelled", &both).await,
        done(1)
    );
    assert_eq!(
        common::processed_status(&pool, run).await.as_deref(),
        Some("cancelled")
    );

    // run now and a retry of the failed ones take it
    let resume = format!("http://{addr}/api/v1/schedules/{schedule}/resume");
    common::request(&state, Method::POST, &resume).await;
    let (_, runs) = ids(&state, addr, "status=scheduled").await;
    assert_eq!(
        act(&state, addr, "run", "scheduled", &[(runs[0], 0)]).await,
        done(1)
    );
    sqlx::query("UPDATE processed SET status = 'failed' WHERE id = $1")
        .bind(run)
        .execute(&pool)
        .await?;
    assert_eq!(
        act(&state, addr, "retry", "failed", &[(run, 0)]).await,
        done(1)
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_ids_say_which_actions_leave_out_runs(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    scheduled_run(&state, addr, &pool).await;

    // bulk.js reads these names
    let (_, body) = get(&state, addr, "status=scheduled").await;
    let body: Value = serde_json::from_str(&body)?;
    let [run, cancel] = body["actions"].as_array().expect("actions").as_slice() else {
        panic!("{body}");
    };
    assert_eq!(run["action"], "run");
    assert_eq!(run["takes_runs"], true);
    assert_eq!(run["left_out"], Value::Null);
    assert_eq!(cancel["action"], "cancel");
    assert_eq!(cancel["takes_runs"], false);
    let left_out = cancel["left_out"].as_str().expect("a reason");
    assert!(
        left_out.starts_with("1 job of a schedule is left out: "),
        "{left_out}"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_portion_stopped_by_error_reports_jobs_done(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ids = common::insert_enqueued(&pool, 3).await;
    let broken = ids[1];
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE processed ADD CONSTRAINT broken CHECK (id <> {broken})"
    )))
    .execute(&pool)
    .await?;
    let portion: Vec<_> = ids.iter().map(|id| (*id, 0)).collect();
    assert_eq!(
        act(&state, addr, "cancel", "active", &portion).await,
        (StatusCode::OK, json!({ "done": 1, "stopped": true }))
    );
    // nothing done: an error
    let (status, _) = act(&state, addr, "cancel", "active", &portion).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    sqlx::query("ALTER TABLE processed DROP CONSTRAINT broken")
        .execute(&pool)
        .await?;
    assert_eq!(
        act(&state, addr, "cancel", "active", &portion).await,
        done(2)
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn all_matching_is_offered_past_one_page(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    common::insert_enqueued(&pool, 50).await;
    let offered = async |query: &str| -> bool {
        let uri = format!("http://{addr}/ui/jobs?{query}");
        let html = common::text(common::request(&state, Method::GET, &uri).await).await;
        html.contains("id=\"all-matching\"")
    };
    assert!(
        !offered("status=enqueued&select=1").await,
        "Select page has them all"
    );
    common::insert_enqueued(&pool, 1).await;
    assert!(offered("status=enqueued&select=1").await);
    assert!(offered("status=active&select=1").await);
    assert!(!offered("status=enqueued").await);
    assert!(!offered("status=all&select=1").await);
    assert!(!offered("status=enqueued&select=1&q=ab").await);
    Ok(())
}
