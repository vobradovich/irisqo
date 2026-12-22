//! Jobs that are Kafka messages, from the request to the topic of an in-process broker, one test of
//! a real one.

use std::{path::PathBuf, sync::Arc, time::Duration};

use irisqo::AppState;
use krafka::{
    Kafka,
    admin::{CreateTopicsOptions, NewTopic},
    consumer::{AutoOffsetReset, ConsumerRecord},
    error::ErrorCode,
    testing::{ApiKey, Control, FakeBroker},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    callbacks::{callbacks, webhook},
    common::*,
};

/// A broker with the topic `t` of 8 partitions.
async fn broker() -> FakeBroker {
    let broker = FakeBroker::start().await.expect("a broker");
    broker.create_topic("t", 8);
    broker
}

/// The state with the cluster `orders` at `servers`, with short limits.
fn state_of(pool: &PgPool, servers: &str, args: &[&str]) -> Arc<AppState> {
    let limits = "max.block.ms=300\nrequest.timeout.ms=300\ndelivery.timeout.ms=400";
    state_with_settings(
        pool,
        &format!("bootstrap.servers={servers}\n{limits}"),
        args,
    )
}

/// The state with the cluster `orders` of `settings`.
fn state_with_settings(pool: &PgPool, settings: &str, args: &[&str]) -> Arc<AppState> {
    let file: PathBuf =
        std::env::temp_dir().join(format!("irisqo-{}.properties", irisqo::models::new_ulid()));
    std::fs::write(&file, settings).expect("settings");
    let kafka = format!("orders={}", file.display());
    let state = state_with(pool.clone(), &[&["--kafka", kafka.as_str()], args].concat());
    std::fs::remove_file(&file).expect("settings");
    state
}

async fn enqueue(pool: &PgPool, job: Value) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT enqueue_v1($1)")
        .bind(job)
        .fetch_one(pool)
        .await
}

#[sqlx::test(migrations = "sql/migrations")]
async fn kafka_job_writes_message_and_keeps_its_place(pool: PgPool) {
    let broker = broker().await;
    let state = state_of(
        &pool,
        &broker.bootstrap_servers(),
        &["--signing-key", SIGNING_KEY],
    );
    let addr = spawn_app(&state).await;
    let url = format!("http://{addr}/to/kafka://orders/t?key=order%2042&_key=paid-7&_flow_key=f");
    let headers = [
        ("content-type", "application/json"),
        ("irisqo-forward-x-source", "billing"),
    ];
    let response = send(&state, hyper::Method::POST, &url, &headers, r#"{"n":7}"#).await;
    assert_eq!(response.status(), hyper::StatusCode::CREATED);
    let id: i64 = header(&response, "irisqo-job-id")
        .and_then(|id| id.parse().ok())
        .expect("id");
    assert_eq!(run_enqueued(&state).await, 1);

    let records = broker.all_records("t").expect("records");
    let [record] = records.as_slice() else {
        panic!("{records:?}");
    };
    // the key of the message is the one of the URL, not of the job or of its flow
    assert_eq!(record.key.as_deref(), Some(&b"order 42"[..]));
    assert_eq!(record.value.as_deref(), Some(&br#"{"n":7}"#[..]));
    let id_text = id.to_string();
    for (name, value) in [
        ("content-type", "application/json"),
        ("x-source", "billing"),
        ("irisqo-job-id", id_text.as_str()),
        ("irisqo-attempt", "0"),
        ("irisqo-job-key", "paid-7"),
    ] {
        assert_eq!(record.headers.get_str(name), Some(value), "{name}");
    }
    for name in ["irisqo-signature", "irisqo-timestamp", "traceparent"] {
        assert!(record.headers.get_str(name).is_some(), "{name}");
    }

    assert_eq!(
        processed_status(&pool, id).await.as_deref(),
        Some("completed")
    );
    let api = format!("http://{addr}/api/v1/jobs/{id}");
    let (_, job) = send_json(&state, hyper::Method::GET, &api, "").await;
    assert_eq!(job["meta"]["sink"], "kafka");
    assert_eq!(job["meta"]["url"], "kafka://orders/t?key=order+42");
    let (_, result) = send_json(&state, hyper::Method::GET, &format!("{api}/result"), "").await;
    assert_eq!(result["meta"]["result"], "kafka");
    assert_eq!(result["meta"]["partition"], record.partition);
    assert_eq!(result["meta"]["offset"], 0);
    let page = request(
        &state,
        hyper::Method::GET,
        &format!("http://{addr}/ui/jobs/{id}"),
    )
    .await;
    let page = text(page).await;
    assert!(page.contains("kafka://orders/t?key=order+42"), "{page}");
    assert!(page.contains("offset 0"), "{page}");
    // the clone keeps the header it hides for the same topic, the one for another topic is refused
    for target in ["orders/t?key=other", "orders/u"] {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("clone_of", &id.to_string())
            .append_pair("url", &format!("kafka://{target}"))
            .append_pair("header_name", "x-source")
            .append_pair("header_value", "••••")
            .finish();
        let uri = format!("http://{addr}/ui/jobs");
        send(&state, hyper::Method::POST, &uri, &[], &form).await;
        let jobs = count(&pool, "SELECT count(*) FROM jobs").await;
        assert_eq!(jobs, 2, "{target}");
    }
    let source: String =
        sqlx::query_scalar("SELECT headers->>'x-source' FROM jobs ORDER BY id DESC LIMIT 1")
            .fetch_one(&pool)
            .await
            .expect("the clone");
    assert_eq!(source, "billing");
    let clone = format!("http://{addr}/ui/jobs/{id}/clone");
    let clone = text(request(&state, hyper::Method::GET, &clone).await).await;
    assert!(
        clone.contains("value=\"kafka://orders/t?key=order+42\""),
        "{clone}"
    );
}

#[sqlx::test(migrations = "sql/migrations")]
async fn enqueue_v1_queues_kafka_message(pool: PgPool) {
    let broker = broker().await;
    let state = state_of(&pool, &broker.bootstrap_servers(), &[]);
    let id = enqueue(
        &pool,
        json!({ "url": "kafka://orders/t?key=a%2Bb", "body": "hi" }),
    )
    .await
    .expect("queued");
    let empty = enqueue(&pool, json!({ "url": "kafka://orders/t", "flow_key": "f" }))
        .await
        .expect("queued");
    assert_eq!(run_enqueued(&state).await, 2);
    for id in [id, empty] {
        assert_eq!(
            processed_status(&pool, id).await.as_deref(),
            Some("completed")
        );
    }
    let records = broker.all_records("t").expect("records");
    let mut messages: Vec<_> = records
        .iter()
        .map(|r| (r.key.as_deref(), r.value.as_deref()))
        .collect();
    messages.sort_unstable();
    // no body is no tombstone, a flow is no key
    let expected = [
        (None, Some(&b""[..])),
        (Some(&b"a+b"[..]), Some(&b"hi"[..])),
    ];
    assert_eq!(messages, expected);
}

#[sqlx::test(migrations = "sql/migrations")]
async fn tombstone_writes_null_value(pool: PgPool) {
    let broker = broker().await;
    let state = state_of(&pool, &broker.bootstrap_servers(), &[]);
    let addr = spawn_app(&state).await;
    let api = format!("http://{addr}/api/v1");
    let bodies = [
        (json!({ "tombstone": true }), None),
        (
            json!({ "tombstone": true, "body": null, "body_base64": null }),
            None,
        ),
        (json!({ "tombstone": false, "body": "x" }), Some("x")),
        (json!({ "tombstone": null }), Some("")),
        (json!({ "body": null }), Some("")),
        (json!({}), Some("")),
        (json!({ "body": "" }), Some("")),
        (json!({ "body": "null" }), Some("null")),
    ];
    let mut expected = Vec::new();
    let mut jobs = Vec::new();
    for (i, (body, value)) in bodies.into_iter().enumerate() {
        for way in ["api", "sql", "batch"] {
            let key = format!("{way}-{i}");
            let mut job = body.clone();
            job["url"] = json!(format!("kafka://orders/t?key={key}"));
            match way {
                "api" => {
                    let url = format!("{api}/jobs");
                    let (status, answer) =
                        send_json(&state, hyper::Method::POST, &url, &job.to_string()).await;
                    assert!(status.is_success(), "{answer}");
                }
                "sql" => _ = enqueue(&pool, job).await.expect("queued"),
                _ => jobs.push(job),
            }
            expected.push((key, value.map(str::to_owned)));
        }
    }
    let batch = json!({ "jobs": jobs }).to_string();
    let url = format!("{api}/batches");
    let (status, answer) = send_json(&state, hyper::Method::POST, &url, &batch).await;
    assert!(status.is_success(), "{answer}");
    for (key, query, value) in [("to-1", "&_tombstone=true", None), ("to-2", "", Some(""))] {
        job_id(&state, addr, &format!("kafka://orders/t?key={key}{query}")).await;
        expected.push((key.to_owned(), value.map(str::to_owned)));
    }
    // a run of a schedule has the request of its declaration
    let schedule =
        json!({ "url": "kafka://orders/t?key=schedule", "interval": 60, "tombstone": true })
            .to_string();
    let url = format!("{api}/schedules/tick");
    let (status, answer) = send_json(&state, hyper::Method::PUT, &url, &schedule).await;
    assert_eq!(status, hyper::StatusCode::CREATED, "{answer}");
    let (status, _) = send_json(&state, hyper::Method::POST, &format!("{url}/run"), "").await;
    assert_eq!(status, hyper::StatusCode::CREATED);
    expected.push(("schedule".to_owned(), None));
    // an empty value is another declaration
    let empty = schedule.replace("true", "false");
    for (declaration, empty_ones) in [(&schedule, 0), (&empty, 1)] {
        let (status, _) = send_json(&state, hyper::Method::PUT, &url, declaration).await;
        assert_eq!(status, hyper::StatusCode::OK);
        let empties = "SELECT count(*) FROM schedules WHERE NOT meta ? 'tombstone'";
        assert_eq!(count(&pool, empties).await, empty_ones);
    }

    while run_enqueued(&state).await > 0 {}
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).expect("text");
    let mut messages: Vec<_> = broker
        .all_records("t")
        .expect("records")
        .iter()
        .map(|r| {
            (
                text(r.key.as_deref().expect("key")),
                r.value.as_deref().map(text),
            )
        })
        .collect();
    messages.sort_unstable();
    expected.sort_unstable();
    assert_eq!(messages, expected);
}

#[sqlx::test(migrations = "sql/migrations")]
async fn tombstone_is_shown_and_not_cloned(pool: PgPool) {
    let state = state_of(&pool, "127.0.0.1:1", &[]);
    let addr = spawn_app(&state).await;
    let id = enqueue(
        &pool,
        json!({ "url": "kafka://orders/t?key=a", "tombstone": true }),
    )
    .await
    .expect("queued");
    let api = format!("http://{addr}/api/v1/jobs/{id}");
    let (_, job) = send_json(&state, hyper::Method::GET, &api, "").await;
    assert_eq!(job["meta"]["tombstone"], true, "{job}");
    let get = async |path: &str| {
        let uri = format!("http://{addr}/ui/jobs/{id}{path}");
        text(request(&state, hyper::Method::GET, &uri).await).await
    };
    let page = get("").await;
    assert!(page.contains("<p class=\"muted\">null</p>"), "{page}");
    let clone = get("/clone").await;
    assert!(clone.contains("has a tombstone"), "{clone}");
}

#[sqlx::test(migrations = "sql/migrations")]
async fn tombstone_of_no_key_or_with_body_is_refused(pool: PgPool) {
    let state = state_of(&pool, "127.0.0.1:1", &[]);
    let addr = spawn_app(&state).await;
    let api = format!("http://{addr}/api/v1/jobs");
    let url = "kafka://orders/t?key=a";
    for job in [
        json!({ "url": "kafka://orders/t", "tombstone": true }),
        json!({ "url": "https://x.example/?key=a", "tombstone": true }),
        json!({ "url": "noop://x", "tombstone": true }),
        json!({ "url": url, "tombstone": true, "body": "" }),
        json!({ "url": url, "tombstone": true, "body": {} }),
        json!({ "url": url, "tombstone": true, "body_base64": "" }),
        json!({ "url": url, "tombstone": "true" }),
        json!({ "url": url, "tombstone": 1 }),
    ] {
        let (status, answer) = send_json(&state, hyper::Method::POST, &api, &job.to_string()).await;
        assert_eq!(status, hyper::StatusCode::BAD_REQUEST, "{job}: {answer}");
        // a wrong type is an error of the whole body, as for every field
        let field = if job["tombstone"] == true {
            "tombstone"
        } else {
            "body"
        };
        assert_eq!(answer["errors"][0]["parameter"], field, "{job}: {answer}");
        let err = enqueue(&pool, job.clone()).await.expect_err("refused");
        assert!(err.to_string().contains("tombstone"), "{job}: {err}");
    }
    for (query, body) in [
        ("_tombstone=true", ""),
        ("key=a&_tombstone=yes", ""),
        ("key=a&_tombstone=false&_tombstone=true", ""),
        ("key=a&_tombstone=true&%5Ftombstone=false", ""),
        ("key=a&_tombstone=true", "x"),
    ] {
        let uri = format!("http://{addr}/to/kafka://orders/t?{query}");
        let (status, answer) = send_json(&state, hyper::Method::POST, &uri, body).await;
        assert_eq!(status, hyper::StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(answer["errors"][0]["parameter"], "tombstone", "{answer}");
    }
    // an address that does not parse is the only error
    let uri = format!("http://{addr}/to/kafka://orders/a/../t?key=a&_tombstone=true");
    let (_, answer) = send_json(&state, hyper::Method::POST, &uri, "").await;
    assert_eq!(
        answer["errors"].as_array().map(Vec::len),
        Some(1),
        "{answer}"
    );
    assert_eq!(answer["errors"][0]["parameter"], "url", "{answer}");
    // without the _ it is a parameter of the address, which has only the key
    let response = create(&state, addr, "kafka://orders/t?key=a&tombstone=true").await;
    assert_eq!(response.status(), hyper::StatusCode::BAD_REQUEST);
}

/// The API and `enqueue_v1` take the same addresses.
#[sqlx::test(migrations = "sql/migrations")]
async fn api_and_enqueue_v1_refuse_same_kafka_urls(pool: PgPool) {
    let state = state_of(&pool, "127.0.0.1:1", &[]);
    let addr = spawn_app(&state).await;
    let api = format!("http://{addr}/api/v1/jobs");
    let long = format!("kafka://orders/{}", "t".repeat(250));
    let long_key = format!("kafka://orders/t?key={}", "/".repeat(4097));
    for (url, valid) in [
        ("kafka://orders/T.x_1-a", true),
        ("kafka://orders/t?key=order-42", true),
        ("kafka://orders/t?key=a=b/..", true),
        ("kafka://orders/...", true),
        ("kafka://orders/t?key=", false),
        ("kafka://orders/t?key", false),
        ("kafka://orders/t?kye=1", false),
        ("kafka://orders/t?key=a&key=b", false),
        ("kafka://orders/t?key=a&", false),
        ("kafka://orders/t?", false),
        ("kafka://orders/t?key=%ZZ", false),
        ("kafka://orders/t?key=%7f%c2%80%DF%BF", true),
        ("kafka://orders/t?key=%E0%A0%80%ED%9F%BF%EE%80%80", true),
        ("kafka://orders/t?key=%EF%BF%BD", true),
        (
            "kafka://orders/t?key=%F0%90%80%80%F1%80%80%80%F4%8F%BF%BF",
            true,
        ),
        ("kafka://orders/t?key=%FF", false),
        ("kafka://orders/t?key=%80", false),
        ("kafka://orders/t?key=%C1%BF", false),
        ("kafka://orders/t?key=%D0", false),
        ("kafka://orders/t?key=%D0a", false),
        ("kafka://orders/t?key=%E0%9F%BF", false),
        ("kafka://orders/t?key=%ED%A0%80", false),
        ("kafka://orders/t?key=%F0%8F%BF%BF", false),
        ("kafka://orders/t?key=%F4%90%80%80", false),
        (long_key.as_str(), false),
        ("kafka://orders/t?key=order#42", false),
        ("kafka://orders:9092/t", false),
        ("kafka://user:pass@orders/t", false),
        ("kafka://orders:/t", false),
        ("kafka://@orders/t", false),
        ("kafka://Orders/t", false),
        ("kafka://orders/t/x", false),
        ("kafka://orders/..", false),
        ("kafka://orders/a/../t", false),
        ("kafka://orders/t?key=a ", false),
        ("kafka://orders/t?key=a\tb", false),
        ("kafka://orders/", false),
        ("kafka://orders", false),
        ("kafka:orders/t", false),
        (long.as_str(), false),
    ] {
        let job = json!({ "url": url });
        let (status, answer) = send_json(&state, hyper::Method::POST, &api, &job.to_string()).await;
        assert_eq!(status.is_success(), valid, "{url}: {status} {answer}");
        let queued = enqueue(&pool, job).await;
        assert_eq!(queued.is_ok(), valid, "{url}: {queued:?}");
    }
    // `/to/` passes the query on as it came: the parser of the address refuses a bad key
    for (query, url) in [
        ("key=%EF%BF%BD", Some("kafka://orders/t?key=%EF%BF%BD")),
        ("key=%2B7&_retry=1", Some("kafka://orders/t?key=%2B7")),
        ("key=%FF", None),
        ("k%65y=a", None),
        ("key=a%20b&_delay=0", Some("kafka://orders/t?key=a+b")),
        ("key=%ZZ", None),
        ("key=100%", None),
    ] {
        let response = create(&state, addr, &format!("KAFKA://orders/t?{query}")).await;
        assert_eq!(response.status().is_success(), url.is_some(), "{query}");
        if let Some(url) = url {
            let stored: String =
                sqlx::query_scalar("SELECT meta->>'url' FROM jobs ORDER BY id DESC LIMIT 1")
                    .fetch_one(&pool)
                    .await
                    .expect("the job");
            assert_eq!(stored, url);
        }
    }
    // an encoded target is decoded first: its `#` would cut the key short
    let encoded = "kafka%3A%2F%2Forders%2Ft%3Fkey%3Dorder";
    for (target, status) in [
        (format!("{encoded}42"), hyper::StatusCode::CREATED),
        (format!("{encoded}%2342"), hyper::StatusCode::BAD_REQUEST),
        (format!("{encoded}%20"), hyper::StatusCode::BAD_REQUEST),
        (
            "kafka://orders/a/../t".to_owned(),
            hyper::StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = create(&state, addr, &target).await;
        assert_eq!(response.status(), status, "{target}");
    }
}

#[sqlx::test(migrations = "sql/migrations")]
async fn kafka_job_with_timeout_is_refused(pool: PgPool) {
    let state = state_of(&pool, "127.0.0.1:1", &[]);
    let addr = spawn_app(&state).await;
    let api = format!("http://{addr}/api/v1/jobs");
    let job = json!({ "url": "kafka://orders/t", "timeout": 1000 });
    let (status, answer) = send_json(&state, hyper::Method::POST, &api, &job.to_string()).await;
    assert_eq!(status, hyper::StatusCode::BAD_REQUEST);
    assert_eq!(answer["errors"][0]["parameter"], "timeout", "{answer}");
    let response = create(&state, addr, "kafka://orders/t?_timeout=1000").await;
    assert_eq!(response.status(), hyper::StatusCode::BAD_REQUEST);
    let err = enqueue(&pool, job).await.expect_err("refused").to_string();
    assert!(err.contains("timeout"), "{err}");
}

#[sqlx::test(migrations = "sql/migrations")]
async fn unknown_cluster_is_refused_by_api_and_retried_by_worker(pool: PgPool) {
    let state = state_of(&pool, "127.0.0.1:1", &[]);
    let addr = spawn_app(&state).await;
    let response = create(&state, addr, "kafka://ordes/t").await;
    assert_eq!(response.status(), hyper::StatusCode::BAD_REQUEST);
    // SQL does not know the settings of the server
    let id = enqueue(
        &pool,
        json!({ "url": "kafka://ordes/t", "retry": { "policy": "fixed", "count": 1 } }),
    )
    .await
    .expect("queued");
    assert_eq!(run_enqueued(&state).await, 1);
    assert_eq!(processed_status(&pool, id).await, None, "it is retried");
    assert_eq!(run_enqueued(&state).await, 1);
    assert_eq!(processed_status(&pool, id).await.as_deref(), Some("failed"));
    let history = history(&pool, id).await;
    assert!(
        history
            .iter()
            .any(|(_, m)| m.as_deref().is_some_and(|m| m.contains("\"ordes\""))),
        "{history:?}"
    );
}

#[sqlx::test(migrations = "sql/migrations")]
async fn kafka_job_is_retried_unless_message_is_refused(pool: PgPool) {
    let broker = broker().await;
    let state = state_of(&pool, &broker.bootstrap_servers(), &[]);
    let job = json!({
        "url": "kafka://orders/t", "body": "x", "retry": { "policy": "fixed", "count": 3 }
    });
    let id = enqueue(&pool, job.clone()).await.expect("queued");
    {
        let _fault = broker.on(ApiKey::Produce, |_| {
            Control::Error(ErrorCode::NotEnoughReplicas)
        });
        assert_eq!(run_enqueued(&state).await, 1);
        assert_eq!(processed_status(&pool, id).await, None, "it is retried");
        broker.clear_faults();
    }
    assert_eq!(run_enqueued(&state).await, 1);
    assert_eq!(
        processed_status(&pool, id).await.as_deref(),
        Some("completed")
    );

    let id = enqueue(&pool, job).await.expect("queued");
    let _fault = broker.on(ApiKey::Produce, |_| {
        Control::Error(ErrorCode::TopicAuthorizationFailed)
    });
    assert_eq!(run_enqueued(&state).await, 1);
    assert_eq!(processed_status(&pool, id).await.as_deref(), Some("failed"));

    // the names that come with a job are no labels: the topic, a cluster that is not in --kafka
    enqueue(&pool, json!({ "url": "kafka://made-up/t" }))
        .await
        .expect("queued");
    assert_eq!(run_enqueued(&state).await, 1);
    let metrics = crate::otel::scrape();
    let series: Vec<_> = metrics
        .lines()
        .filter(|l| l.starts_with("messaging_client_operation_duration_seconds_count"))
        .collect();
    for label in [
        "irisqo_kafka_cluster=\"orders\"",
        "error_type=\"refused\"",
        "error_type=\"unavailable\"",
        "error_type=\"unknown_cluster\"",
    ] {
        assert!(
            series.iter().any(|l| l.contains(label)),
            "{label}: {series:?}"
        );
    }
    assert!(!metrics.contains("made-up"), "{series:?}");
}

#[sqlx::test(migrations = "sql/migrations")]
async fn schedule_of_kafka_messages_is_declared_once(pool: PgPool) {
    let state = state_of(&pool, "127.0.0.1:1", &[]);
    let addr = spawn_app(&state).await;
    let uri = format!("http://{addr}/api/v1/schedules/tick");
    // one key, encoded in two ways, is the same declaration
    for (url, status) in [
        ("kafka://orders/t?key=a%20b", hyper::StatusCode::CREATED),
        ("kafka://orders/t?key=a+b", hyper::StatusCode::OK),
    ] {
        let body = json!({ "url": url, "interval": 60 }).to_string();
        let (got, answer) = send_json(&state, hyper::Method::PUT, &uri, &body).await;
        assert_eq!(got, status, "{url}: {answer}");
    }
    let runs = count(&pool, "SELECT count(*) FROM jobs").await;
    assert_eq!(runs, 1);
}

#[sqlx::test(migrations = "sql/migrations")]
async fn callback_to_kafka_is_refused(pool: PgPool) {
    let state = state_of(&pool, "127.0.0.1:1", &[]);
    let addr = spawn_app(&state).await;
    let job = json!({ "url": "noop://x", "callback": { "url": "kafka://orders/t" } });
    let api = format!("http://{addr}/api/v1/jobs");
    let (status, answer) = send_json(&state, hyper::Method::POST, &api, &job.to_string()).await;
    assert_eq!(status, hyper::StatusCode::BAD_REQUEST);
    assert_eq!(answer["errors"][0]["parameter"], "callback.url", "{answer}");
    assert!(enqueue(&pool, job).await.is_err());
}

/// The webhook of a message names its URL and where it was written.
#[sqlx::test(migrations = "sql/migrations")]
async fn webhook_of_kafka_job_says_where_message_is(pool: PgPool) {
    let broker = broker().await;
    let state = state_of(&pool, &broker.bootstrap_servers(), &[]);
    let id = enqueue(
        &pool,
        json!({ "url": "kafka://orders/t", "callback": { "url": "https://me.example/hook" } }),
    )
    .await
    .expect("queued");
    assert_eq!(run_enqueued(&state).await, 1);
    let made = callbacks(&pool, id).await;
    let webhook = webhook(&pool, made[0]).await;
    assert_eq!(webhook["type"], "irisqo.job.completed");
    assert_eq!(webhook["data"]["job"]["url"], "kafka://orders/t");
    assert_eq!(
        webhook["data"]["result"]["meta"]["result"], "kafka",
        "{webhook}"
    );
    assert_eq!(webhook["data"]["result"]["meta"]["offset"], 0);
}

/// What the in-process broker takes for granted: the protocol of Kafka itself, read back by another
/// client than the one that wrote.
#[sqlx::test(migrations = "sql/migrations")]
#[ignore = "needs a Kafka at KAFKA_BOOTSTRAP"]
async fn real_broker_keeps_messages_as_sent(pool: PgPool) {
    let servers = std::env::var("KAFKA_BOOTSTRAP").expect("KAFKA_BOOTSTRAP");
    let kafka = Kafka::builder(servers.as_str())
        .connect()
        .await
        .expect("a broker");
    let topic = format!("irisqo-{}", irisqo::models::new_ulid());
    let created = kafka
        .admin()
        .create_topics(
            [NewTopic::new(&topic, 8, 1).expect("a topic")],
            CreateTopicsOptions::default(),
        )
        .await
        .expect("an answer");
    assert!(created[&topic].is_ok(), "{created:?}");

    let state = state_with_settings(&pool, &format!("bootstrap.servers={servers}"), &[]);
    let binary = &b"\x00\xff\n"[..];
    let mut sent = Vec::new();
    for (query, key, value, mut job) in [
        (
            "?key=order-42",
            Some("order-42"),
            Some(binary),
            json!({ "body_base64": "AP8K", "headers": { "x-source": "billing" } }),
        ),
        (
            "?key=order-42",
            Some("order-42"),
            None,
            json!({ "tombstone": true }),
        ),
        (
            "?key=%D1%8E",
            Some("ю"),
            Some(br#"{"n": 7}"#),
            json!({ "body": { "n": 7 } }),
        ),
        ("", None, Some(b""), json!({})),
    ] {
        job["url"] = json!(format!("kafka://orders/{topic}{query}"));
        let id = enqueue(&pool, job).await.expect("queued");
        // one by one: the offsets of a partition go in the order of the jobs
        assert_eq!(run_enqueued(&state).await, 1);
        let result: Value = sqlx::query_scalar("SELECT outcome FROM processed WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("processed");
        assert_eq!(result["result"], "kafka", "{result}");
        sent.push((id, key, value, result));
    }

    let consumer = kafka
        .consumer_without_group()
        .auto_offset_reset(AutoOffsetReset::Earliest)
        .build()
        .await
        .expect("a consumer");
    consumer
        .assign(&topic, (0..8).collect())
        .await
        .expect("assigned");
    let mut records: Vec<ConsumerRecord> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while records.len() < sent.len() {
        assert!(tokio::time::Instant::now() < deadline, "{records:?}");
        records.extend(consumer.poll(Duration::from_secs(1)).await.expect("read"));
    }
    assert_eq!(records.len(), sent.len(), "{records:?}");
    for (id, key, value, result) in sent {
        let id = id.to_string();
        let record = records
            .iter()
            .find(|r| r.headers.get_str("irisqo-job-id") == Some(id.as_str()))
            .expect("the message of the job");
        assert_eq!(record.key.as_deref(), key.map(str::as_bytes), "{record:?}");
        assert_eq!(record.value.as_deref(), value, "{record:?}");
        assert_eq!(result["partition"], record.partition, "{result}");
        assert_eq!(result["offset"], record.offset, "{result}");
        // where the Java client puts this key among 8 partitions
        if key == Some("order-42") {
            assert_eq!(record.partition, 0);
        }
        if value == Some(binary) {
            assert_eq!(record.headers.get_str("x-source"), Some("billing"));
        }
    }
}
