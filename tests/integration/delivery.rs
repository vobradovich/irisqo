use std::{collections::HashMap, sync::Arc, time::Duration};

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Method, StatusCode};
use irisqo::{db, models::SigningKeys, services::workerservice::WorkerService};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::common;

/// Request headers the target got, from a job to `/echo?headers=1`.
async fn received_headers(pool: &PgPool, job_id: i64) -> HashMap<String, String> {
    let body: Vec<u8> = sqlx::query_scalar("SELECT body FROM processed WHERE id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .expect("processed body");
    serde_json::from_slice(&body).expect("headers json")
}

/// `jobs.scheduled_at` of a job, in unix seconds as `Irisqo-Scheduled-At` has it.
async fn scheduled_at(pool: &PgPool, job_id: i64) -> String {
    let at: i64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM scheduled_at)::bigint FROM jobs WHERE id = $1",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await
    .expect("scheduled_at");
    at.to_string()
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn only_allowed_headers_are_forwarded(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let req = hyper::Request::post(format!("http://{addr}/to/http://{addr}/echo?headers=1"))
        .header("authorization", "Bearer caller")
        .header("cookie", "session=caller")
        .header("x-custom", "dropped")
        .header("irisqo-forward-authorization", "Bearer target")
        .header("irisqo-forward-x-custom", "kept")
        .header("content-type", "text/plain")
        .body(Full::new(Bytes::from_static(b"hello")))?;
    let response = state.client.request(req).await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("irisqo-job-id");

    common::run_enqueued(&state).await;

    let got = received_headers(&pool, job_id).await;
    assert_eq!(
        got.get("authorization").map(String::as_str),
        Some("Bearer target")
    );
    assert_eq!(got.get("x-custom").map(String::as_str), Some("kept"));
    assert_eq!(
        got.get("content-type").map(String::as_str),
        Some("text/plain")
    );
    assert!(!got.contains_key("cookie"));
    assert!(!got.keys().any(|k| k.starts_with("irisqo-forward-")));
    assert_eq!(got.get("irisqo-job-id"), Some(&job_id.to_string()));
    assert_eq!(got.get("irisqo-attempt").map(String::as_str), Some("0"));
    assert!(!got.contains_key("irisqo-schedule-id"));
    assert!(!got.contains_key("irisqo-scheduled-at"));
    assert!(!got.contains_key("irisqo-job-key"));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn delivery_carries_an_ascii_job_key(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let target = format!("http://{addr}/echo?headers=1&_key=order-42");
    let response = common::create(&state, addr, &target).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let ascii_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("irisqo-job-id");
    // a row of an older version, whose `enqueue_v1` took any text: this key is not a header value
    let other_id: i64 = sqlx::query_scalar("SELECT enqueue_v1($1::jsonb)")
        .bind(serde_json::json!({
            "url": format!("http://{addr}/echo?headers=1"),
        }))
        .fetch_one(&pool)
        .await?;
    sqlx::query("UPDATE jobs SET key = 'заказ-42' WHERE id = $1")
        .bind(other_id)
        .execute(&pool)
        .await?;

    common::run_enqueued(&state).await;

    let ascii = received_headers(&pool, ascii_id).await;
    assert_eq!(
        ascii.get("irisqo-job-key").map(String::as_str),
        Some("order-42")
    );
    let other = received_headers(&pool, other_id).await;
    assert!(!other.contains_key("irisqo-job-key"));
    assert!(other.contains_key("irisqo-job-id"));
    Ok(())
}

/// Queues a POST of `hello` to `/echo?headers=1` and returns the id of the job.
async fn post_echo(state: &irisqo::models::AppState, addr: std::net::SocketAddr) -> i64 {
    let uri = format!("http://{addr}/to/http://{addr}/echo?headers=1");
    let response = common::send(state, hyper::Method::POST, &uri, &[], "hello").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("irisqo-job-id")
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_signing_key_signs_the_job_id_the_time_and_the_body(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state_with(pool.clone(), &["--signing-key", common::SIGNING_KEY]);
    let addr = common::spawn_app(&state).await;
    let job_id = post_echo(&state, addr).await;

    common::run_enqueued(&state).await;

    let got = received_headers(&pool, job_id).await;
    let keys: SigningKeys = common::SIGNING_KEY.parse().expect("key");
    let timestamp: i64 = got["irisqo-timestamp"].parse()?;
    assert_eq!(
        got["irisqo-signature"],
        keys.sign(&job_id.to_string(), timestamp, b"hello")
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn without_a_signing_key_a_delivery_has_its_time_and_no_signature(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let job_id = post_echo(&state, addr).await;

    common::run_enqueued(&state).await;

    let got = received_headers(&pool, job_id).await;
    assert!(got["irisqo-timestamp"].parse::<i64>().is_ok());
    assert!(!got.contains_key("irisqo-signature"));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn redelivery_has_the_same_job_id_and_the_next_attempt(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let response = common::create(
        &state,
        addr,
        &format!("http://{addr}/echo?headers=1&status=503&_retry=1"),
    )
    .await;
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("irisqo-job-id");

    // first attempt: 503, retried at once; second one: 503 again, failed
    assert_eq!(common::run_enqueued(&state).await, 1);
    assert_eq!(common::run_enqueued(&state).await, 1);

    let got = received_headers(&pool, job_id).await;
    assert_eq!(got.get("irisqo-job-id"), Some(&job_id.to_string()));
    assert_eq!(got.get("irisqo-attempt").map(String::as_str), Some("1"));

    // the history says why each attempt ended
    let history = common::history(&pool, job_id).await;
    let steps: Vec<_> = history
        .iter()
        .map(|(kind, message)| (kind.as_str(), message.as_deref()))
        .collect();
    assert_eq!(
        steps,
        [
            ("enqueued", None),
            ("claimed", None),
            ("retried", Some("HTTP 503")),
            ("claimed", None),
            ("failed", Some("HTTP 503")),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn history_keeps_the_error_of_a_failed_connection(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    // nothing listens on port 9
    let response = common::create(&state, addr, "http://127.0.0.1:9/hook").await;
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("irisqo-job-id");
    assert_eq!(common::run_enqueued(&state).await, 1);

    let (kind, message) = common::history(&pool, job_id).await.pop().expect("history");
    assert_eq!(kind, "failed");
    assert!(
        message.unwrap_or_default().contains("Connect"),
        "the connect error is in the history"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn schedule_run_has_its_schedule_id_and_time(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let response = common::create(
        &state,
        addr,
        &format!("http://{addr}/echo?headers=1&_interval=60"),
    )
    .await;
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("job-id");
    let schedule_id = common::header(&response, "irisqo-schedule-id").expect("irisqo-schedule-id");
    let next_at: i64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM next_at)::bigint FROM schedule_runs WHERE schedule_id = $1",
    )
    .bind(&schedule_id)
    .fetch_one(&pool)
    .await?;
    common::enqueue_all_scheduled(&state).await;
    common::run_enqueued(&state).await;

    let got = received_headers(&pool, job_id).await;
    assert_eq!(got.get("irisqo-schedule-id"), Some(&schedule_id));
    // the time of the rule, not of the run made early here
    assert_eq!(got.get("irisqo-scheduled-at"), Some(&next_at.to_string()));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn schedule_run_retried_from_the_dead_letters_keeps_its_time(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let response = common::create(
        &state,
        addr,
        &format!("http://{addr}/echo?headers=1&status=500&_interval=60"),
    )
    .await;
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("job-id");
    let at = scheduled_at(&pool, job_id).await;
    common::enqueue_all_scheduled(&state).await;
    common::run_enqueued(&state).await;
    assert_eq!(
        common::processed_status(&pool, job_id).await.as_deref(),
        Some("failed")
    );

    // the schedule has gone on to its next run; this one is no longer its latest
    db::jobqueue::requeue_job(&pool, job_id, &state.instance_id).await?;
    common::run_enqueued(&state).await;

    let got = received_headers(&pool, job_id).await;
    assert_eq!(got.get("irisqo-attempt").map(String::as_str), Some("1"));
    assert_eq!(got.get("irisqo-scheduled-at"), Some(&at));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn schedule_run_declared_again_while_running_keeps_its_time(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let url = format!("http://{addr}/echo?headers=1&status=503");
    let response = common::create(&state, addr, &format!("{url}&_retry=1&_interval=60")).await;
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("job-id");
    let schedule_id = common::header(&response, "irisqo-schedule-id").expect("schedule-id");
    let at = scheduled_at(&pool, job_id).await;
    common::enqueue_all_scheduled(&state).await;
    let running = common::fetch(&state, 10).await;

    // declared again while the run is claimed: it goes on and stays the current run
    let declared = common::send(
        &state,
        hyper::Method::PUT,
        &format!("http://{addr}/api/v1/schedules/{schedule_id}"),
        &[("content-type", "application/json")],
        &format!(r#"{{"url":"{url}","interval":120}}"#),
    )
    .await;
    assert_eq!(declared.status(), StatusCode::OK);
    for job in running {
        irisqo::services::jobrunner::job_run(&state, job).await;
    }
    // its retry, still the current run of the new declaration
    common::run_enqueued(&state).await;

    let got = received_headers(&pool, job_id).await;
    assert_eq!(got.get("irisqo-attempt").map(String::as_str), Some("1"));
    assert_eq!(got.get("irisqo-scheduled-at"), Some(&at));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_response_above_a_mebibyte_is_written_whole_by_its_worker(
    pool: PgPool,
) -> anyhow::Result<()> {
    let limit = "4194304";
    let state = common::state_with(
        pool.clone(),
        &["--max-response-size", limit, "--max-body-size", limit],
    );
    let addr = common::spawn_app(&state).await;
    // `/echo` answers with the body of the delivery: 2 MiB, in many pieces
    let body: String = (0..2 * 1024 * 1024)
        .map(|i| char::from(b'a' + u8::try_from(i % 26).expect("a letter")))
        .collect();
    let response = common::send(
        &state,
        Method::POST,
        &format!("http://{addr}/to/http://{addr}/echo"),
        &[("content-type", "text/plain")],
        &body,
    )
    .await;
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("irisqo-job-id");

    let worker = tokio::spawn({
        let state = Arc::clone(&state);
        async move { WorkerService::new(state).run().await }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while common::processed_status(&pool, job_id).await.is_none() {
        assert!(tokio::time::Instant::now() < deadline, "result not written");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    state.shutdown_token.cancel();
    tokio::time::timeout(Duration::from_secs(5), worker).await??;

    let stored: Vec<u8> = sqlx::query_scalar("SELECT body FROM processed WHERE id = $1")
        .bind(job_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        common::processed_status(&pool, job_id).await.as_deref(),
        Some("completed")
    );
    assert!(
        stored == body.as_bytes(),
        "the body is stored as the target sent it"
    );
    assert!(
        state.held.columns().0.is_empty(),
        "the job is no longer held"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn shutdown_timeout_abandons_running_jobs(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state_with(pool.clone(), &["--shutdown-timeout", "1"]);
    let addr = common::spawn_app(&state).await;
    // a target that answers in 30 s
    let response = common::create(
        &state,
        addr,
        &format!("http://{addr}/echo?sleep_ms=30000&_timeout=60000"),
    )
    .await;
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("irisqo-job-id");

    let worker = tokio::spawn({
        let state = Arc::clone(&state);
        async move { WorkerService::new(state).run().await }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while common::count(&pool, "SELECT count(*) FROM claimed").await == 0 {
        assert!(tokio::time::Instant::now() < deadline, "job not started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    state.shutdown_token.cancel();
    // 1 s of shutdown timeout, not the 30 s of the job
    tokio::time::timeout(Duration::from_secs(5), worker).await??;
    assert_eq!(common::processed_status(&pool, job_id).await, None);

    // what main does on exit: the abandoned job runs again elsewhere, same attempt
    db::instances::kill(&pool, &state.instance_id).await?;
    let (attempt, locked): (i32, bool) = sqlx::query_as(
        "SELECT attempt, EXISTS (SELECT 1 FROM claimed WHERE id = $1) FROM enqueued WHERE id = $1",
    )
    .bind(job_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!((attempt, locked), (0, false));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn shutdown_finishes_running_job_and_releases_unstarted_one(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state_with(pool.clone(), &["--workers", "1", "--prefetch", "1"]);
    let addr = common::spawn_app(&state).await;
    let target = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/?_timeout=10000", target.local_addr()?);
    for _ in 0..2 {
        common::create(&state, addr, &url).await;
    }
    let worker = tokio::spawn({
        let state = Arc::clone(&state);
        async move { WorkerService::new(state).run().await }
    });
    // one runs until the target answers, the other is claimed and waits for the worker
    let limit = Duration::from_secs(5);
    let (mut request, _) = tokio::time::timeout(limit, target.accept()).await??;
    let deadline = tokio::time::Instant::now() + limit;
    while common::count(&pool, "SELECT count(*) FROM claimed").await < 2 {
        assert!(tokio::time::Instant::now() < deadline, "jobs not claimed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    state.shutdown_token.cancel();
    _ = request.read(&mut [0; 1024]).await?;
    request
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        .await?;
    tokio::time::timeout(limit, worker).await??;
    db::instances::kill(&pool, &state.instance_id).await?;
    let done = "SELECT count(*) FROM processed WHERE status = 'completed'";
    assert_eq!(common::count(&pool, done).await, 1);
    let released = "SELECT count(*) FROM enqueued WHERE attempt = 0";
    assert_eq!(common::count(&pool, released).await, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn shutdown_timeout_abandons_an_unfinished_request(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state_with(pool, &["--shutdown-timeout", "1"]);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut client = TcpStream::connect(listener.local_addr()?).await?;
    let server = tokio::spawn({
        let state = Arc::clone(&state);
        async move { irisqo::serve(&state, listener).await }
    });
    // 100 Continue: the handler reads the body, of which only one byte comes
    client
        .write_all(
            b"POST /api/v1/jobs HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
              Content-Length: 100\r\nExpect: 100-continue\r\n\r\n",
        )
        .await?;
    let mut answer = [0; 12];
    client.read_exact(&mut answer).await?;
    assert_eq!(&answer, b"HTTP/1.1 100");
    client.write_all(b"{").await?;

    state.shutdown_token.cancel();
    let stopped = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(5), server).await???;
    assert!(
        stopped.elapsed() >= Duration::from_secs(1),
        "an open request gets the shutdown timeout"
    );
    Ok(())
}

/// `POST /api/v1/jobs/{id}/run`.
async fn run_now(state: &irisqo::AppState, addr: std::net::SocketAddr, id: i64) -> StatusCode {
    let uri = format!("http://{addr}/api/v1/jobs/{id}/run");
    common::request(state, hyper::Method::POST, &uri)
        .await
        .status()
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn run_job_now_moves_only_scheduled_job(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let delayed = common::job_id(&state, addr, &format!("{echo}?_delay=600")).await;
    let retrying = format!("{echo}?status=503&_retry=3|fixed|600");
    let retried = common::job_id(&state, addr, &retrying).await;
    let in_flow = common::job_id(&state, addr, &format!("{echo}?_delay=600&_flow_key=f")).await;
    // the first attempt of the retried one fails
    assert_eq!(common::run_enqueued(&state).await, 1);

    for id in [delayed, retried, in_flow] {
        assert_eq!(run_now(&state, addr, id).await, StatusCode::NO_CONTENT);
        assert_eq!(run_now(&state, addr, id).await, StatusCode::CONFLICT);
    }
    assert_eq!(run_now(&state, addr, 999_999).await, StatusCode::NOT_FOUND);

    let queued: Vec<(i64, i32, bool)> = sqlx::query_as(
        "SELECT id, attempt, at <= now() FROM (
            SELECT id, attempt, at FROM enqueued UNION ALL SELECT id, attempt, at FROM waiting
        ) AS q ORDER BY id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        queued,
        [(delayed, 0, true), (retried, 1, true), (in_flow, 0, true)]
    );
    for (id, kind) in [
        (delayed, "enqueued"),
        (retried, "enqueued"),
        (in_flow, "waiting"),
    ] {
        assert_eq!(
            common::history(&pool, id).await.pop(),
            Some((kind.to_owned(), Some("run now by a user".to_owned())))
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn run_job_now_does_not_wait_for_locked_job(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let id = common::job_id(&state, addr, &format!("http://{addr}/echo?_delay=600")).await;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM scheduled WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let locked = crate::reliability::without_waiting(run_now(&state, addr, id)).await;
    assert_eq!(locked, StatusCode::CONFLICT);
    tx.rollback().await?;
    assert_eq!(run_now(&state, addr, id).await, StatusCode::NO_CONTENT);
    Ok(())
}
