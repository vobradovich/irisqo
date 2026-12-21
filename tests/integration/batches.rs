use std::{net::SocketAddr, sync::Arc};

use hyper::{Method, StatusCode};
use irisqo::{
    AppState, db,
    features::batches,
    services::{retentionservice::RetentionService, schedulerservice::SchedulerService},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::common::*;

async fn call(
    state: &AppState,
    method: Method,
    addr: SocketAddr,
    path: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let uri = format!("http://{addr}/api/v1{path}");
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    send_json(state, method, &uri, &body).await
}

async fn post(state: &AppState, addr: SocketAddr, path: &str, body: &Value) -> (StatusCode, Value) {
    call(state, Method::POST, addr, path, body).await
}

async fn get(state: &AppState, addr: SocketAddr, path: &str) -> Value {
    let (status, body) = call(state, Method::GET, addr, path, &Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    body
}

/// Creates the batch through the API: its id and the ids of its jobs.
async fn created(state: &AppState, addr: SocketAddr, batch: &Value) -> (i64, Vec<i64>) {
    let (status, body) = post(state, addr, "/batches", batch).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let jobs = body["job_ids"].as_array().expect("job_ids");
    (
        body["id"].as_i64().expect("id"),
        jobs.iter().map(|id| id.as_i64().expect("id")).collect(),
    )
}

async fn tick(state: &Arc<AppState>) {
    SchedulerService::new(Arc::clone(state)).tick().await;
}

/// The job that delivers the callback of the batch, and its body.
async fn callback(pool: &PgPool, batch: i64) -> Option<(i64, Value)> {
    let row: Option<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT j.id, j.body FROM batches b JOIN jobs j ON j.id = b.callback_job_id WHERE b.id = $1",
    )
    .bind(batch)
    .fetch_optional(pool)
    .await
    .expect("callback");
    row.map(|(id, body)| (id, serde_json::from_slice(&body).expect("json")))
}

fn noop() -> Value {
    json!({ "url": "noop://x" })
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn create_queues_every_job_in_order(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let batch = json!({ "key": "b1", "jobs": [
        { "url": "https://a.example/0", "body": { "n": 0 }, "priority": 3 },
        { "url": "https://a.example/1", "flow_key": "f" },
        { "url": "https://a.example/2", "at": "2100-01-01T00:00:00Z", "key": "k2" },
    ]});
    let (id, jobs) = created(&state, addr, &batch).await;
    let rows: Vec<(i64, Option<i64>, String, String)> = sqlx::query_as(
        "SELECT j.id, j.batch_id, j.meta->>'url', h.kind FROM jobs j JOIN history h USING (id) ORDER BY j.id",
    )
    .fetch_all(&pool)
    .await?;
    let expected: Vec<_> = ["enqueued", "waiting", "scheduled"]
        .into_iter()
        .enumerate()
        .map(|(n, kind)| {
            (
                jobs[n],
                Some(id),
                format!("https://a.example/{n}"),
                kind.to_owned(),
            )
        })
        .collect();
    assert_eq!(rows, expected);
    for (sql, job) in [
        ("SELECT id FROM enqueued WHERE priority = 3", jobs[0]),
        ("SELECT id FROM waiting WHERE flow_key = 'f'", jobs[1]),
        ("SELECT id FROM scheduled WHERE at > now()", jobs[2]),
    ] {
        assert_eq!(count(&pool, sql).await, job);
    }
    // a repeat of the key: the same batch, whatever the jobs, also with its own job keys
    for repeat in [batch, json!({ "key": "b1", "jobs": [noop()] })] {
        let (status, body) = post(&state, addr, "/batches", &repeat).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "id": id, "key": "b1", "job_ids": jobs }));
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 3);
    let job = get(&state, addr, &format!("/jobs/{}", jobs[0])).await;
    assert_eq!(job["batch_id"], id);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn invalid_job_refuses_batch_and_names_every_error(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let (status, body) = post(
        &state,
        addr,
        "/batches",
        &json!({
            "key": "a b",
            "jobs": [
                noop(),
                { "url": "ftp://x" },
                { "url": "noop://x", "cron": "0 9 * * *", "tz": "Europe/Berlin" },
                { "url": "noop://x", "priority": "high" },
                { "url": "noop://x", "key": "k" },
                { "url": "noop://x", "key": "k", "callback": { "url": "ftp://x" } },
                { "url": "noop://x", "key": "k" },
            ],
            "callback": { "url": "https://a.example", "method": "GET", "types": ["irisqo.job.failed"] },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let errors = body["errors"].as_array().expect("errors");
    let names: Vec<_> = errors
        .iter()
        .map(|e| e["parameter"].as_str().expect("parameter"))
        .collect();
    assert_eq!(
        names,
        [
            "key",
            "jobs[1].url",
            "jobs[2].cron",
            "jobs[2].tz",
            "jobs[3]",
            "jobs[5].callback.url",
            "jobs[6].key",
            "callback.types",
            "callback.method",
        ]
    );
    for (batch, expected) in [
        (json!({ "jobs": [] }), StatusCode::BAD_REQUEST),
        (json!({}), StatusCode::BAD_REQUEST),
        (
            json!({ "jobs": vec![noop(); 1001] }),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            json!({ "jobs": [{ "url": "noop://x", "body": "x".repeat(70_000) }] }),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, body) = post(&state, addr, "/batches", &batch).await;
        assert_eq!(status, expected, "{body}");
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM batches").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 0);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn taken_job_key_refuses_batch_with_conflict(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let (_, job) = post(
        &state,
        addr,
        "/jobs",
        &json!({ "url": "noop://x", "key": "k" }),
    )
    .await;
    let batch = json!({ "jobs": [noop(), { "url": "noop://x", "key": "k" }] });
    let (status, body) = post(&state, addr, "/batches", &batch).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["errors"],
        json!([{ "parameter": "jobs[1].key", "detail": format!("is the key of job {}", job["id"]) }])
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM batches").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn concurrent_creates_of_one_key_make_one_batch(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let batch = json!({ "key": "b", "jobs": [{ "url": "noop://x", "key": "k" }, noop()] });
    let answers = futures::future::join_all((0..8).map(|_| post(&state, addr, "/batches", &batch)));
    let mut statuses: Vec<_> = answers.await.into_iter().map(|a| a.0.as_u16()).collect();
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 200, 200, 200, 200, 200, 200, 201]);
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 2);
    Ok(())
}

/// Two batches with the same job keys in another order: neither waits for a key while it holds one
/// that the other waits for.
#[sqlx::test(migrations = "./sql/migrations")]
async fn batches_with_crossed_job_keys_make_one_and_conflict(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    // each batch is in the middle of its keys while the other goes through them
    slow_inserts(&pool, 0.001).await?;
    for round in 0..3 {
        let mut jobs: Vec<_> = (0..200)
            .map(|n| json!({ "url": "noop://x", "key": format!("{round}-{n}") }))
            .collect();
        let batch = json!({ "jobs": jobs });
        jobs.reverse();
        let reversed = json!({ "jobs": jobs });
        let (a, b) = tokio::join!(
            post(&state, addr, "/batches", &batch),
            post(&state, addr, "/batches", &reversed),
        );
        let mut statuses = [a.0.as_u16(), b.0.as_u16()];
        statuses.sort_unstable();
        assert_eq!(statuses, [201, 409], "round {round}");
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 600);
    let deadlocks = count(
        &pool,
        "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()",
    );
    assert_eq!(deadlocks.await, 0);
    Ok(())
}

/// The jobs are inserted by key; their ids and rows are still those of the request.
#[sqlx::test(migrations = "./sql/migrations")]
async fn create_keeps_order_of_request(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let batch = json!({ "jobs": [
        { "url": "noop://x", "key": "c", "priority": 3 },
        { "url": "noop://x", "priority": 9 },
        { "url": "noop://x", "key": "a", "priority": 1 },
        { "url": "noop://x", "key": "b", "priority": 2 },
    ] });
    let (status, body) = post(&state, addr, "/batches", &batch).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let rows: Vec<(i64, Option<String>, i32)> = sqlx::query_as(
        "SELECT j.id, j.key, e.priority FROM jobs AS j JOIN enqueued AS e USING (id) ORDER BY j.id",
    )
    .fetch_all(&pool)
    .await?;
    let ids: Vec<i64> = rows.iter().map(|(id, _, _)| *id).collect();
    assert_eq!(body["job_ids"], json!(ids));
    let jobs: Vec<_> = rows
        .iter()
        .map(|(_, key, n)| (key.as_deref(), *n))
        .collect();
    assert_eq!(
        jobs,
        [(Some("c"), 3), (None, 9), (Some("a"), 1), (Some("b"), 2)]
    );
    Ok(())
}

/// A transaction of SQL takes the keys as it likes: Postgres ends the batch (`40P01`).
#[sqlx::test(migrations = "./sql/migrations")]
async fn batch_deadlocked_with_sql_is_repeated_and_conflicts(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let mut tx = pool.begin().await?;
    // the batch looks for the deadlock first
    sqlx::query("SET LOCAL deadlock_timeout = '1min'")
        .execute(&mut *tx)
        .await?;
    let enqueue = "SELECT enqueue_v1(jsonb_build_object('url', 'noop://x', 'key', $1::text))";
    sqlx::query(enqueue).bind("b").execute(&mut *tx).await?;
    let batch = json!({ "jobs": [
        { "url": "noop://x", "key": "a" },
        { "url": "noop://x", "key": "b" },
    ] });
    let sql = async {
        // the batch has `a` and waits for `b`: of this database, others run on the server
        let waits = "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'";
        let waiting = async {
            while count(&pool, waits).await == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("the batch waits for a key");
        sqlx::query(enqueue).bind("a").execute(&mut *tx).await?;
        tx.commit().await
    };
    let ((status, body), committed) = tokio::join!(post(&state, addr, "/batches", &batch), sql);
    committed?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 2);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn finish_counts_outcomes_and_makes_one_callback(pool: PgPool) -> anyhow::Result<()> {
    let state = state_with(pool.clone(), &["--public-url", "https://irisqo.example"]);
    let addr = spawn_app(&state).await;
    let (id, jobs) = created(
        &state,
        addr,
        &json!({
            "key": "b1",
            "jobs": [
                noop(),
                { "url": format!("http://{addr}/echo?status=404"), "key": "bad" },
                { "url": "noop://x", "delay": 1000 },
                { "url": "noop://x", "delay": 1000 },
            ],
            "callback": { "url": format!("http://{addr}/echo"), "headers": { "x-secret": "s" } },
        }),
    )
    .await;
    run_enqueued(&state).await;
    tick(&state).await;
    let open = get(&state, addr, &format!("/batches/{id}")).await;
    assert!(open.get("finished_at").is_none() && open.get("succeeded").is_none());
    assert_eq!(
        [&open["completed"], &open["failed"], &open["remaining"]],
        [1, 1, 2]
    );
    assert!(callback(&pool, id).await.is_none());

    let (status, _) = post(
        &state,
        addr,
        &format!("/jobs/{}/cancel", jobs[2]),
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    db::jobqueue::delete(&pool, jobs[3]).await?;
    // two schedulers at once
    tokio::join!(tick(&state), tick(&state));
    tick(&state).await;

    let row = get(&state, addr, &format!("/batches/{id}")).await;
    let (callback_job_id, body) = callback(&pool, id).await.expect("a callback");
    let counters = json!({
        "total": 4, "completed": 1, "failed": 1, "cancelled": 1, "deleted": 1, "succeeded": false,
    });
    for (field, value) in counters.as_object().expect("an object") {
        assert_eq!(&row[field], value, "{field}");
        assert_eq!(&body["data"]["batch"][field], value, "{field}");
    }
    assert_eq!(row["remaining"], 0);
    assert_eq!(row["callback_job_id"], callback_job_id);
    assert_eq!(row["callback"]["headers"]["x-secret"], "••••");
    assert_eq!(body["type"], "irisqo.batch.finished");
    assert_eq!(body["timestamp"], row["finished_at"]);
    assert_eq!(
        body["data"]["unsuccessful"],
        json!([
            { "id": jobs[1], "key": "bad", "status": "failed" },
            { "id": jobs[2], "status": "cancelled" },
        ])
    );
    assert_eq!(
        body["data"]["url"],
        format!("https://irisqo.example/api/v1/batches/{id}")
    );
    let callbacks = "SELECT count(*) FROM jobs WHERE meta ? 'callback_batch_id'";
    assert_eq!(count(&pool, callbacks).await, 1);
    assert_eq!(
        history(&pool, callback_job_id).await,
        [("enqueued".into(), Some(format!("callback of batch {id}")))]
    );
    // it is delivered, and is no job of the batch
    assert_eq!(run_enqueued(&state).await, 1);
    assert_eq!(
        processed_status(&pool, callback_job_id).await.as_deref(),
        Some("completed")
    );
    let callback_job = get(&state, addr, &format!("/jobs/{callback_job_id}")).await;
    assert!(callback_job.get("batch_id").is_none());

    // a retry by hand of a finished batch changes nothing
    let (status, _) = post(
        &state,
        addr,
        &format!("/jobs/{}/retry", jobs[2]),
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    run_enqueued(&state).await;
    tick(&state).await;
    assert_eq!(get(&state, addr, &format!("/batches/{id}")).await, row);
    assert_eq!(count(&pool, callbacks).await, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn relay_callback_sends_summary_with_batch_headers(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let batch = json!({
        "key": "b1", "jobs": [noop()],
        "callback": { "url": format!("http://{addr}/echo"), "mode": "relay", "flow_key": "cb" },
    });
    let (id, _) = created(&state, addr, &batch).await;
    run_enqueued(&state).await;
    tick(&state).await;
    let (callback_job_id, body) = callback(&pool, id).await.expect("a callback");
    assert_eq!(body["data"]["batch"]["succeeded"], true);
    assert_eq!(body["data"]["unsuccessful"], json!([]));
    assert_eq!(body["data"]["url"], format!("/api/v1/batches/{id}"));
    let headers: Value = sqlx::query_scalar("SELECT headers FROM jobs WHERE id = $1")
        .bind(callback_job_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(headers["irisqo-batch-id"], id.to_string());
    assert_eq!(headers["irisqo-batch-key"], "b1");
    assert_eq!(headers["irisqo-event-type"], "irisqo.batch.finished");
    assert_eq!(
        count(&pool, "SELECT id FROM waiting WHERE flow_key = 'cb'").await,
        callback_job_id
    );
    assert_eq!(run_enqueued(&state).await, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn job_between_retries_keeps_batch_open(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let (id, jobs) = created(
        &state,
        addr,
        &json!({ "jobs": [{
            "url": format!("http://{addr}/echo?status=500"),
            "retry": { "policy": "fixed", "count": 1, "delay": 100 },
        }]}),
    )
    .await;
    run_enqueued(&state).await;
    tick(&state).await;
    let jobs_now = get(&state, addr, &format!("/batches/{id}/jobs?status=retrying")).await;
    assert_eq!(jobs_now["data"].as_array().map(Vec::len), Some(1));
    assert_eq!(jobs_now["data"][0]["id"], jobs[0]);
    assert_eq!(jobs_now["data"][0]["status"], "retrying");
    assert_eq!(
        get(&state, addr, &format!("/batches/{id}")).await["remaining"],
        1
    );
    enqueue_all_scheduled(&state).await;
    run_enqueued(&state).await;
    tick(&state).await;
    let row = get(&state, addr, &format!("/batches/{id}")).await;
    assert_eq!([&row["failed"], &row["remaining"]], [1, 0]);
    assert!(row["finished_at"].is_string() && row.get("callback_job_id").is_none());
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn retry_by_hand_keeps_open_batch_waiting(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let (id, jobs) = created(&state, addr, &json!({ "jobs": [noop(), noop()] })).await;
    run_enqueued(&state).await;
    // found ended, then retried before it is finished
    assert_eq!(batches::db::next_ended(&pool, 0).await?, Some(id));
    assert_eq!(batches::db::next_ended(&pool, id).await?, None);
    db::jobqueue::requeue_job(&pool, jobs[0], &state.instance_id).await?;
    let mut conn = pool.acquire().await?;
    let path = format!("/batches/{id}");
    for finishes in [false, true] {
        let queued = batches::db::finish(&mut conn, id, None).await?;
        assert_eq!(queued, batches::db::QueuedCallback::None);
        let batch = get(&state, addr, &path).await;
        assert_eq!(batch["finished_at"].is_string(), finishes);
        run_enqueued(&state).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn callback_of_deleted_job_is_listed_under_callbacks(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let job = json!({ "url": "noop://x", "callback": { "url": format!("http://{addr}/echo") } });
    let (status, job) = post(&state, addr, "/jobs", &job).await;
    assert_eq!(status, StatusCode::CREATED, "{job}");
    run_enqueued(&state).await;
    let callback: i64 = sqlx::query_scalar("SELECT id FROM jobs WHERE parent_id IS NOT NULL")
        .fetch_one(&pool)
        .await?;
    db::jobqueue::delete(&pool, job["id"].as_i64().expect("id")).await?;
    for (source, is_shown) in [("callbacks", true), ("direct", false), ("schedule", false)] {
        let uri = format!("http://{addr}/ui/jobs?status=all&source={source}");
        let list = text(request(&state, Method::GET, &uri).await).await;
        let link = format!("/ui/jobs/{callback}\"");
        assert_eq!(list.contains(&link), is_shown, "{source}");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn repeated_finish_queues_no_second_callback(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let batch = json!({ "jobs": [noop()], "callback": { "url": format!("http://{addr}/echo") } });
    let (id, _) = created(&state, addr, &batch).await;
    run_enqueued(&state).await;
    let mut conn = pool.acquire().await?;
    let path = format!("/batches/{id}");
    let queued = batches::db::finish(&mut conn, id, None).await?;
    assert_eq!(queued, batches::db::QueuedCallback::Enqueued);
    let finished = get(&state, addr, &path).await;
    let queued = batches::db::finish(&mut conn, id, None).await?;
    assert_eq!(queued, batches::db::QueuedCallback::None);
    assert_eq!(get(&state, addr, &path).await, finished);
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 2);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn locked_batch_is_skipped_not_waited_for(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let (id, _) = created(&state, addr, &json!({ "jobs": [noop()] })).await;
    run_enqueued(&state).await;
    let mut other = pool.begin().await?;
    sqlx::query("SELECT 1 FROM batches FOR UPDATE")
        .execute(&mut *other)
        .await?;
    let mut conn = pool.acquire().await?;
    let finish = batches::db::finish(&mut conn, id, None);
    let finished = tokio::time::timeout(std::time::Duration::from_secs(5), finish).await??;
    assert_eq!(finished, batches::db::QueuedCallback::None);
    let path = format!("/batches/{id}");
    assert!(get(&state, addr, &path).await.get("finished_at").is_none());
    other.rollback().await?;
    tick(&state).await;
    assert!(get(&state, addr, &format!("/batches/{id}")).await["finished_at"].is_string());
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn tick_past_its_time_leaves_newer_batches_to_next_tick(pool: PgPool) -> anyhow::Result<()> {
    // every tick is past its time after one batch
    let state = state_with_scheduler(pool.clone(), std::time::Duration::from_nanos(1), 100);
    let addr = spawn_app(&state).await;
    for _ in 0..3 {
        created(&state, addr, &json!({ "jobs": [noop()] })).await;
    }
    run_enqueued(&state).await;
    let scheduler = SchedulerService::new(Arc::clone(&state));
    for finished in 1..=3_i64 {
        scheduler.tick().await;
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM batches WHERE finished_at IS NOT NULL ORDER BY id")
                .fetch_all(&pool)
                .await?;
        assert_eq!(ids, (1..=finished).collect::<Vec<_>>());
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn cancel_takes_waiting_jobs_and_leaves_running(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let batch = json!({ "jobs": [
        noop(), noop(),
        { "url": "noop://x", "delay": 1000, "callback": { "url": "https://cb.example" } },
        { "url": "noop://x", "flow_key": "f" },
    ]});
    let (id, _) = created(&state, addr, &batch).await;
    let running = claim(&state, 1).await;
    let path = format!("/batches/{id}/cancel");
    let (status, row) = post(&state, addr, &path, &Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!([&row["cancelled"], &row["remaining"]], [3, 1]);
    // the callback of the cancelled job itself
    let callbacks = "SELECT count(*) FROM jobs WHERE parent_id IS NOT NULL";
    assert_eq!(count(&pool, callbacks).await, 1);
    for job in running {
        irisqo::services::jobrunner::job_run(&state, job).await;
    }
    tick(&state).await;
    let (status, _) = post(&state, addr, &path, &Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = post(&state, addr, "/batches/999/cancel", &Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn list_filters_and_pages_newest_first(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let mut ids = Vec::new();
    for n in 0..3 {
        let batch = json!({ "key": format!("b{n}"), "jobs": [noop()] });
        ids.push(created(&state, addr, &batch).await.0);
        if n == 0 {
            run_enqueued(&state).await;
            tick(&state).await;
        }
    }
    for (query, expected) in [
        ("", vec![ids[2], ids[1], ids[0]]),
        ("?state=open", vec![ids[2], ids[1]]),
        ("?state=finished", vec![ids[0]]),
        ("?key=b1", vec![ids[1]]),
        ("?key=b1&state=finished", vec![]),
        ("?limit=1", vec![ids[2]]),
    ] {
        let page = get(&state, addr, &format!("/batches{query}")).await;
        let more = query == "?limit=1";
        assert_eq!(
            page["next_cursor"],
            json!(more.then_some(ids[2])),
            "{query}"
        );
        let found: Vec<_> = page["data"]
            .as_array()
            .expect("data")
            .iter()
            .map(|b| b["id"].as_i64().expect("id"))
            .collect();
        assert_eq!(found, expected, "{query}");
    }
    let page = get(&state, addr, "/batches?limit=100").await;
    assert_eq!(page["limit"], 100);
    let page = get(&state, addr, &format!("/batches?limit=2&cursor={}", ids[2])).await;
    assert_eq!(page["cursor"], ids[2]);
    assert_eq!(page["next_cursor"], json!(null));
    assert_eq!(
        [&page["data"][0]["id"], &page["data"][1]["id"]],
        [ids[1], ids[0]]
    );
    for path in ["/batches/999", "/batches/999/jobs"] {
        let (status, _) = call(&state, Method::GET, addr, path, &Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn retention_counts_jobs_from_end_of_batch(pool: PgPool) -> anyhow::Result<()> {
    let state = state_with(
        pool.clone(),
        &["--retention", "1h", "--retention-failed", "2h"],
    );
    let addr = spawn_app(&state).await;
    let (open, jobs) = created(
        &state,
        addr,
        &json!({ "jobs": [noop(), { "url": "noop://x", "delay": 1000 }] }),
    )
    .await;
    run_enqueued(&state).await;
    let (done, _) = created(&state, addr, &json!({ "key": "done", "jobs": [noop()] })).await;
    run_enqueued(&state).await;
    tick(&state).await;
    let mut service = RetentionService::new(Arc::clone(&state));
    service.purge().await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 3);
    // the jobs are old, the batch has just finished: they count from its end
    sqlx::query("UPDATE processed SET at = at - interval '3 hours'")
        .execute(&pool)
        .await?;
    service.purge().await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 3);
    sqlx::query("UPDATE batches SET finished_at = finished_at - interval '3 hours'")
        .execute(&pool)
        .await?;
    service.purge().await;
    let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM jobs ORDER BY id")
        .fetch_all(&pool)
        .await?;
    assert_eq!(left, jobs);
    let batches: Vec<i64> = sqlx::query_scalar("SELECT id FROM batches")
        .fetch_all(&pool)
        .await?;
    assert_eq!(batches, [open], "{done} is gone with its jobs");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn purge_goes_on_past_jobs_it_keeps(pool: PgPool) -> anyhow::Result<()> {
    // 1500 old jobs of an open batch before 10 that may go
    sqlx::query(
        "WITH b AS (INSERT INTO batches(meta, total) VALUES ('{}', 1501) RETURNING id),
        j AS (
            INSERT INTO jobs(meta, batch_id)
            SELECT '{\"sink\": \"noop\"}', CASE WHEN n <= 1500 THEN b.id END FROM b, generate_series(1, 1510) AS n
            RETURNING id
        )
        INSERT INTO processed(id, attempt, instance_id, status, at)
        SELECT id, 0, 'i', 'completed', now() - interval '3 hours' FROM j",
    )
    .execute(&pool)
    .await?;
    let state = state_with(pool.clone(), &["--retention", "1h"]);
    RetentionService::new(state).purge().await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 1500);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn finished_counters_outlive_jobs(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let (id, jobs) = created(&state, addr, &json!({ "jobs": [noop(), noop()] })).await;
    run_enqueued(&state).await;
    tick(&state).await;
    let row = get(&state, addr, &format!("/batches/{id}")).await;
    assert_eq!(row["succeeded"], true);
    db::jobqueue::delete(&pool, jobs[0]).await?;
    assert_eq!(get(&state, addr, &format!("/batches/{id}")).await, row);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn enqueue_batch_v1_creates_as_the_api(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let enqueue = async |batch: Value| {
        sqlx::query_scalar::<_, i64>("SELECT enqueue_batch_v1($1)")
            .bind(batch)
            .fetch_one(&pool)
            .await
    };
    let batch = json!({
        "key": "b1",
        "jobs": [noop(), { "url": "noop://x", "key": "k", "delay": 100 }],
        "callback": { "url": "https://cb.example", "retry": { "policy": "fixed", "count": 2 } },
    });
    let id = enqueue(batch).await?;
    assert_eq!(enqueue(json!({ "key": "b1" })).await?, id);
    for (batch, message, code) in [
        (json!([]), "invalid batch: must be a JSON object", "22023"),
        (
            json!({ "jobs": [] }),
            "invalid batch: jobs must have 1 to 1000 jobs",
            "22023",
        ),
        (
            json!({ "jobs": null }),
            "invalid batch: jobs must be an array",
            "22023",
        ),
        (
            json!({ "jobs": [noop()], "x": 1 }),
            "invalid batch: fields that are not known: x",
            "22023",
        ),
        (
            json!({ "key": "", "jobs": [noop()] }),
            "invalid batch: key must be 1 to 255 visible ASCII characters, no space",
            "22023",
        ),
        (
            json!({ "key": "a b", "jobs": [noop()] }),
            "invalid batch: key must be 1 to 255 visible ASCII characters, no space",
            "22023",
        ),
        (
            json!({ "jobs": [noop()], "callback": { "url": "https://x", "types": ["irisqo.job.failed"] } }),
            "invalid batch: callback.types is not for a batch",
            "22023",
        ),
        (
            json!({ "jobs": [noop()], "callback": { "url": "https://x", "mode": "y" } }),
            "invalid batch: callback.mode must be webhook or relay",
            "22023",
        ),
        (
            json!({ "jobs": [noop(), { "url": "noop://x", "cron": "* * * * *" }] }),
            "jobs[1]: invalid job: fields that are not known: cron",
            "22023",
        ),
        (
            json!({ "jobs": [noop(), { "url": "noop://x", "key": "k" }] }),
            "jobs[1]: key k is the key of job 2",
            "23505",
        ),
    ] {
        let err = enqueue(batch).await.expect_err(message);
        let err = err.as_database_error().expect("a database error");
        assert_eq!(err.message(), message);
        assert_eq!(err.code().as_deref(), Some(code), "{message}");
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 2);
    enqueue_all_scheduled(&state).await;
    run_enqueued(&state).await;
    tick(&state).await;
    assert!(callback(&pool, id).await.is_some());
    Ok(())
}

/// Creates jobs of one key, four at a time, while another connection deletes them.
async fn create_while_key_is_freed<T>(
    pool: &PgPool,
    create: impl AsyncFn() -> anyhow::Result<T>,
) -> anyhow::Result<Vec<T>> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let deletes = async {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            sqlx::query("DELETE FROM jobs").execute(pool).await?;
        }
        anyhow::Ok(())
    };
    let creates = async {
        let mut made = Vec::new();
        for _ in 0..300 {
            made.extend(futures::future::join_all((0..4).map(|_| create())).await);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        made
    };
    let (deleted, made) = tokio::join!(deletes, creates);
    deleted?;
    made.into_iter().collect()
}

/// The insert meets the key, and the job of it is deleted before the function looks for it: the
/// function used to return `NULL` and queue nothing.
#[sqlx::test(migrations = "./sql/migrations")]
async fn enqueue_v1_queues_job_when_its_key_is_freed_meanwhile(pool: PgPool) -> anyhow::Result<()> {
    let ids = create_while_key_is_freed(&pool, async || {
        let sql = "SELECT enqueue_v1('{\"url\": \"noop://x\", \"key\": \"k\"}')";
        let id: Option<i64> = sqlx::query_scalar(sql).fetch_one(&pool).await?;
        Ok(id)
    })
    .await?;
    assert!(ids.iter().all(Option::is_some));
    Ok(())
}

/// The same race in the API, which used to answer with the conflict of the key, a 500.
#[sqlx::test(migrations = "./sql/migrations")]
async fn create_queues_job_when_its_key_is_freed_meanwhile(pool: PgPool) -> anyhow::Result<()> {
    create_while_key_is_freed(&pool, async || {
        let job = irisqo::models::JobCreate {
            key: irisqo::models::JobKey::try_from("k".to_owned()).ok(),
            ..Default::default()
        };
        Ok(db::jobqueue::create(&pool, job, "i").await?)
    })
    .await?;
    Ok(())
}

/// Every insert into `jobs` takes `seconds` more.
async fn slow_inserts(pool: &PgPool, seconds: f64) -> sqlx::Result<()> {
    let sql = format!(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN PERFORM pg_sleep({seconds}); RETURN NEW; END';
        CREATE TRIGGER slow BEFORE INSERT ON jobs FOR EACH ROW EXECUTE FUNCTION slow()"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await?;
    Ok(())
}

async fn unavailable(state: &AppState, addr: SocketAddr, path: &str, body: &Value) {
    let uri = format!("http://{addr}/api/v1{path}");
    let headers = [("content-type", "application/json")];
    let response = send(state, Method::POST, &uri, &headers, &body.to_string()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
    assert_eq!(response.headers()["retry-after"], "1", "{path}");
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn batch_past_its_deadline_is_unavailable(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    slow_inserts(&pool, 6.0).await?;
    let batch = json!({ "jobs": [{ "url": "noop://x" }] });
    unavailable(&state, addr, "/batches", &batch).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM batches").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 0);
    Ok(())
}

/// The connection goes back to the pool: its next statements must wait as before.
#[sqlx::test(migrations = "./sql/migrations")]
async fn create_leaves_lock_timeout_of_connection(pool: PgPool) -> anyhow::Result<()> {
    let one = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let timeout = async || -> sqlx::Result<String> {
        sqlx::query_scalar("SHOW lock_timeout")
            .fetch_one(&one)
            .await
    };
    let before = timeout().await?;
    let job = irisqo::models::JobCreate {
        key: irisqo::models::JobKey::try_from("k".to_owned()).ok(),
        ..Default::default()
    };
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO jobs(meta, key) VALUES ('{}', 'k')")
        .execute(&mut *tx)
        .await?;
    let refused = db::jobqueue::create(&one, job.clone(), "i");
    let refused = tokio::time::timeout(std::time::Duration::from_secs(5), refused).await?;
    let Err(irisqo::models::Error::DbError(sqlx::Error::Database(err))) = refused else {
        panic!("not a database error: {refused:?}");
    };
    assert_eq!(err.code().as_deref(), Some("55P03"));
    assert_eq!(timeout().await?, before, "after an error");
    tx.rollback().await?;
    db::jobqueue::create(&one, job, "i").await?;
    assert_eq!(timeout().await?, before, "after an insert");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn key_held_by_open_transaction_is_unavailable(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT enqueue_v1('{\"url\": \"noop://x\", \"key\": \"k\"}')")
        .execute(&mut *tx)
        .await?;
    let job = json!({ "url": "noop://x", "key": "k" });
    let delayed = json!({ "url": "noop://x", "key": "k", "delay": 60 });
    let batch = json!({ "jobs": [job] });
    let answers = async {
        tokio::join!(
            unavailable(&state, addr, "/jobs", &job),
            unavailable(&state, addr, "/jobs", &delayed),
            unavailable(&state, addr, "/batches", &batch),
        )
    };
    tokio::time::timeout(std::time::Duration::from_secs(8), answers).await?;
    tx.commit().await?;
    let (status, body) = post(&state, addr, "/jobs", &job).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn purge_batches_skips_locked_batch(pool: PgPool) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO batches(meta, total, finished_at)
        SELECT '{}', 1, now() - interval '3 hours' FROM generate_series(1, 2)",
    )
    .execute(&pool)
    .await?;
    let mut other = pool.begin().await?;
    sqlx::query("SELECT 1 FROM batches WHERE id = 1 FOR UPDATE")
        .execute(&mut *other)
        .await?;
    let hour = std::time::Duration::from_secs(3600);
    let purge = db::retention::purge_batches(&pool, hour, None, 10);
    let purged = tokio::time::timeout(std::time::Duration::from_secs(5), purge).await??;
    assert_eq!((purged.seen, purged.deleted), (2, 1));
    other.rollback().await?;
    let purged = db::retention::purge_batches(&pool, hour, None, 10).await?;
    assert_eq!((purged.seen, purged.deleted), (1, 1));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn require_schema_refuses_invalid_index(pool: PgPool) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;
    db::setup::require_schema(&mut conn).await?;
    // as an interrupted CREATE INDEX CONCURRENTLY leaves it
    sqlx::query(
        "UPDATE pg_index SET indisvalid = false WHERE indexrelid = 'ix_jobs_batch_id'::regclass",
    )
    .execute(&pool)
    .await?;
    let err = db::setup::require_schema(&mut conn)
        .await
        .expect_err("refused");
    assert!(
        err.to_string().contains("no valid index ix_jobs_batch_id"),
        "{err}"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn ui_shows_batch_and_cancels_it(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let page = async |path: &str| {
        let response = request(&state, Method::GET, &format!("http://{addr}/ui{path}")).await;
        (response.status(), text(response).await)
    };
    let (_, empty) = page("/batches").await;
    assert!(empty.contains("No batches here."));
    let batch = json!({
        "key": "invoices", "jobs": [noop(), { "url": "noop://x", "delay": 1000 }],
        "callback": { "url": format!("http://{addr}/echo") },
    });
    let (id, jobs) = created(&state, addr, &batch).await;
    run_enqueued(&state).await;
    for path in [
        "/batches".to_owned(),
        "/batches?state=open".to_owned(),
        "/batches?q=invoices".to_owned(),
        format!("/batches?q={id}"),
    ] {
        let (_, list) = page(&path).await;
        assert!(
            list.contains("1 / 2") && list.contains(&format!("/ui/batches/{id}\"")),
            "{path}"
        );
    }
    let (_, none) = page("/batches?state=finished").await;
    assert!(!none.contains("1 / 2"));
    let (_, shown) = page(&format!("/batches/{id}")).await;
    for job in &jobs {
        assert!(shown.contains(&format!("/ui/jobs/{job}\"")));
    }
    assert!(shown.contains("irisqo.batch.finished") && shown.contains("none yet"));
    let (_, filtered) = page(&format!("/batches/{id}?status=scheduled")).await;
    assert!(!filtered.contains(&format!("/ui/jobs/{}\"", jobs[0])));
    let (_, job) = page(&format!("/jobs/{}", jobs[0])).await;
    assert!(job.contains(&format!("/ui/batches/{id}\"")));

    let uri = format!("http://{addr}/ui/batches/{id}/cancel");
    let response = request(&state, Method::POST, &uri).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header(&response, "location"),
        Some(format!("/ui/batches/{id}"))
    );
    tick(&state).await;
    let (callback_job_id, _) = callback(&pool, id).await.expect("a callback");
    let (_, shown) = page(&format!("/batches/{id}")).await;
    assert!(shown.contains("1 cancelled") && !shown.contains("/cancel\""));
    assert!(shown.contains(&format!("#{callback_job_id}</a>")));
    let (_, job) = page(&format!("/jobs/{callback_job_id}")).await;
    assert!(job.contains("Callback of") && job.contains(&format!("/ui/batches/{id}\"")));
    for (source, is_shown) in [("callbacks", true), ("direct", false)] {
        let (_, list) = page(&format!("/jobs?status=all&source={source}")).await;
        assert_eq!(
            list.contains(&format!("batch {id}</a>")),
            is_shown,
            "{source}"
        );
    }
    let (status, _) = page("/batches/999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

/// SQL takes a URL that the server cannot read: the API and the UI still answer.
#[sqlx::test(migrations = "./sql/migrations")]
async fn unreadable_meta_does_not_fail_lists(pool: PgPool) -> anyhow::Result<()> {
    let state = state(pool.clone());
    let addr = spawn_app(&state).await;
    let callback = json!({ "url": "http://999.1.1.1/hook" });
    let job = json!({ "url": "noop://x", "callback": callback });
    let bad_job: i64 = sqlx::query_scalar("SELECT enqueue_v1($1)")
        .bind(job)
        .fetch_one(&pool)
        .await?;
    let batch = json!({ "jobs": [{ "url": "noop://x" }], "callback": callback });
    let bad_batch: i64 = sqlx::query_scalar("SELECT enqueue_batch_v1($1)")
        .bind(batch)
        .fetch_one(&pool)
        .await?;
    let batch = json!({ "jobs": [{ "url": "noop://x" }] });
    let (good_batch, _) = created(&state, addr, &batch).await;

    let list = get(&state, addr, "/batches").await;
    let ids: Vec<_> = list["data"]
        .as_array()
        .expect("data")
        .iter()
        .map(|batch| batch["id"].as_i64())
        .collect();
    assert_eq!(ids, [Some(good_batch), Some(bad_batch)]);
    get(&state, addr, &format!("/jobs/{bad_job}")).await;
    for path in [
        "/batches".to_owned(),
        format!("/batches/{bad_batch}"),
        "/jobs?status=all".to_owned(),
        format!("/jobs/{bad_job}"),
        format!("/jobs/{bad_job}/clone"),
    ] {
        let uri = format!("http://{addr}/ui{path}");
        let response = request(&state, Method::GET, &uri).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        // not a form of an empty job
        let refused = text(response).await.contains("cannot be read");
        assert_eq!(refused, path.ends_with("/clone"), "{path}");
    }
    Ok(())
}
