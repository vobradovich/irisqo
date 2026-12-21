use std::{net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use irisqo::{
    AppState, db,
    models::{JobWithAttempt, new_instance_id},
    services::jobrunner,
};
use sqlx::PgPool;
use tokio::net::TcpListener;

/// A `--signing-key`: the key of the examples of the Standard Webhooks libraries.
pub const SIGNING_KEY: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

/// App state for tests: default options on top of the per-test pool.
pub fn state(pool: PgPool) -> Arc<AppState> {
    state_with(pool, &[])
}

/// App state for tests with command line `args`, e.g. `["--shutdown-timeout", "1"]`.
/// The environment is development (for `/echo` and the local targets) unless `args` set one.
pub fn state_with(pool: PgPool, args: &[&str]) -> Arc<AppState> {
    AppState::with_pool(pool, new_instance_id(), options_with(args))
}

fn options_with(args: &[&str]) -> irisqo::models::Options {
    crate::telemetry::telemetry();
    let mut args: Vec<_> = args.iter().map(Into::into).collect();
    if !args.iter().any(|arg| arg == "--env") {
        args.extend(["--env".into(), "development".into()]);
    }
    // the pool is given, the URL is not used
    args.extend(["--db-url".into(), "postgres://unused/unused".into()]);
    irisqo::cli::options_from_args(args).expect("options")
}

/// App state for tests whose scheduler moves `prefetch` jobs per statement for up to `poll_interval`.
pub fn state_with_scheduler(pool: PgPool, poll_interval: Duration, prefetch: u16) -> Arc<AppState> {
    let mut options = options_with(&[]);
    options.scheduler = irisqo::models::SchedulerOptions {
        poll_interval,
        prefetch,
    };
    AppState::with_pool(pool, new_instance_id(), options)
}

/// Serves the app (API, UI, and `/echo`, `/error` in development) on a random local port.
pub async fn spawn_app(state: &Arc<AppState>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let app = irisqo::app(state);
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .expect("serve");
    });
    addr
}

/// Sends a request through the app's own HTTP client.
pub async fn request(
    state: &AppState,
    method: hyper::Method,
    uri: &str,
) -> hyper::Response<hyper::body::Incoming> {
    request_with(state, method, uri, &[]).await
}

/// [`request`] with `headers`.
pub async fn request_with(
    state: &AppState,
    method: hyper::Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> hyper::Response<hyper::body::Incoming> {
    send(state, method, uri, headers, "").await
}

/// [`request_with`] and a `body`: a form (`application/x-www-form-urlencoded`) unless `headers`
/// bring their own `content-type`.
pub async fn send(
    state: &AppState,
    method: hyper::Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> hyper::Response<hyper::body::Incoming> {
    let mut req = hyper::Request::builder().method(method).uri(uri);
    if !body.is_empty()
        && !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        req = req.header("content-type", "application/x-www-form-urlencoded");
    }
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let req = req
        .body(Full::new(Bytes::copy_from_slice(body.as_bytes())))
        .expect("request");
    state.client.request(req).await.expect("response")
}

/// The body of a response as text.
pub async fn text(response: hyper::Response<hyper::body::Incoming>) -> String {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Sends a JSON body: the status and the JSON of the answer, `Null` when it has none.
pub async fn send_json(
    state: &AppState,
    method: hyper::Method,
    uri: &str,
    body: &str,
) -> (hyper::StatusCode, serde_json::Value) {
    let headers = [("content-type", "application/json")];
    let response = send(state, method, uri, &headers, body).await;
    let status = response.status();
    let body = text(response).await;
    (status, serde_json::from_str(&body).unwrap_or_default())
}

/// Inserts `n` jobs of the flow `flow`, waiting for a place of it; returns their ids.
pub async fn insert_in_flow(pool: &PgPool, flow: &str, n: i32) -> Vec<i64> {
    sqlx::query_scalar(
        "WITH a AS (
            INSERT INTO jobs(meta) SELECT '{\"sink\": \"noop\", \"timeout\": 1000}'::jsonb
            FROM generate_series(1, $2) RETURNING id
        )
        INSERT INTO waiting(id, flow_key) SELECT id, $1 FROM a RETURNING id",
    )
    .bind(flow)
    .bind(n)
    .fetch_all(pool)
    .await
    .expect("insert in flow")
}

/// The scheduler's promotion pass.
pub async fn promote_sweep(state: &AppState) -> i32 {
    db::jobqueue::promote_sweep(&state.pool, &state.instance_id)
        .await
        .expect("promote")
}

/// Promotes the jobs of the flows, then assigns up to `limit` enqueued jobs to this instance.
pub async fn fetch(state: &AppState, limit: i32) -> Vec<JobWithAttempt> {
    promote_sweep(state).await;
    claim(state, limit).await
}

/// [`fetch`] with a pass over `limit` flows, the undeclared first (from the instance's cursor).
pub async fn fetch_n(state: &AppState, limit: i32) -> Vec<JobWithAttempt> {
    sqlx::query("SELECT promote_sweep_v1($1, $2, 1000, 0)")
        .bind(&state.instance_id)
        .bind(limit)
        .execute(&state.pool)
        .await
        .expect("promote_sweep_v1");
    claim(state, limit).await
}

/// What the promoter does after a job ended or was created: the flows named so far take their places.
pub async fn promote_pending(state: &AppState) -> i32 {
    irisqo::services::promoter::promote_pending(state).await.0
}

/// Claims up to `limit` enqueued jobs for this instance, promoting nothing.
pub async fn claim(state: &AppState, limit: i32) -> Vec<JobWithAttempt> {
    let mut conn = state.pool.acquire().await.expect("a connection");
    db::jobqueue::fetch_job_with_attempt(&mut conn, &state.instance_id, limit)
        .await
        .expect("fetch_job_with_attempt")
}

/// The cursor of the walk over the undeclared flows of this instance.
pub async fn flow_cursor(state: &AppState) -> Option<String> {
    sqlx::query_scalar("SELECT flow_cursor FROM instances WHERE instance_id = $1")
        .bind(&state.instance_id)
        .fetch_one(&state.pool)
        .await
        .expect("flow_cursor")
}

/// Fetches and runs every enqueued job once; returns how many ran.
pub async fn run_enqueued(state: &AppState) -> usize {
    let jobs = fetch(state, 1000).await;
    let count = jobs.len();
    for job in jobs {
        jobrunner::job_run(state, job).await;
    }
    count
}

/// `processed.status` of a job, `None` while it is not processed.
pub async fn processed_status(pool: &PgPool, job_id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT status FROM processed WHERE id = $1")
        .bind(job_id)
        .fetch_optional(pool)
        .await
        .expect("processed status")
}

/// Creates a job through the API (`/to/...`) and returns the response.
pub async fn create(
    state: &AppState,
    addr: SocketAddr,
    target: &str,
) -> hyper::Response<hyper::body::Incoming> {
    request(
        state,
        hyper::Method::POST,
        &format!("http://{addr}/to/{target}"),
    )
    .await
}

/// A response header value as a string.
pub fn header(response: &hyper::Response<hyper::body::Incoming>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Queues a job by `/to/{target}`: its id.
pub async fn job_id(state: &AppState, addr: SocketAddr, target: &str) -> i64 {
    let response = create(state, addr, target).await;
    assert_eq!(response.status(), hyper::StatusCode::CREATED, "{target}");
    header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("job-id")
}

/// Makes every scheduled job due and moves it to `enqueued`.
pub async fn enqueue_all_scheduled(state: &AppState) -> u64 {
    sqlx::query("UPDATE scheduled SET at = to_timestamp(1)")
        .execute(&state.pool)
        .await
        .expect("make scheduled due");
    db::jobqueue::enqueue_scheduled(&state.pool, &state.instance_id, 10_000)
        .await
        .expect("enqueue_scheduled")
}

/// `DATABASE_URL` pointed at the database of the test, for a pool of the app's own.
pub fn database_url(pool: &PgPool) -> url::Url {
    let mut url = url::Url::parse(&std::env::var("DATABASE_URL").expect("DATABASE_URL"))
        .expect("DATABASE_URL");
    url.set_path(pool.connect_options().get_database().expect("database"));
    url
}

pub async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("count")
}

/// Inserts `n` noop jobs straight into `enqueued`; returns their ids.
pub async fn insert_enqueued(pool: &PgPool, n: i32) -> Vec<i64> {
    sqlx::query_scalar(
        "WITH a AS (
            INSERT INTO jobs(meta) SELECT '{\"sink\": \"noop\", \"timeout\": 1000}'::jsonb
            FROM generate_series(1, $1) RETURNING id
        )
        INSERT INTO enqueued(id) SELECT id FROM a RETURNING id",
    )
    .bind(n)
    .fetch_all(pool)
    .await
    .expect("insert enqueued")
}

/// Statuses of a job's history, oldest first.
pub async fn history(pool: &PgPool, job_id: i64) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT kind, message FROM history WHERE id = $1 ORDER BY seq")
        .bind(job_id)
        .fetch_all(pool)
        .await
        .expect("history")
}
