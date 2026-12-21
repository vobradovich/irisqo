//! `POST /api/v1/jobs` and `PUT /api/v1/schedules/{id}`: a job described in JSON (job format v1).
//! What the job is made of and which values are refused is checked without a database by
//! `handlers::jobs::tests` and `features::schedules::http::tests`.

use hyper::{Method, StatusCode};
use sqlx::PgPool;

use crate::common;

async fn post_job(
    state: &irisqo::AppState,
    addr: std::net::SocketAddr,
    json: &str,
) -> hyper::Response<hyper::body::Incoming> {
    request(state, addr, Method::POST, "jobs", json).await
}

async fn put_schedule(
    state: &irisqo::AppState,
    addr: std::net::SocketAddr,
    schedule_id: &str,
    json: &str,
) -> hyper::Response<hyper::body::Incoming> {
    request(
        state,
        addr,
        Method::PUT,
        &format!("schedules/{schedule_id}"),
        json,
    )
    .await
}

async fn request(
    state: &irisqo::AppState,
    addr: std::net::SocketAddr,
    method: Method,
    path: &str,
    json: &str,
) -> hyper::Response<hyper::body::Incoming> {
    let uri = format!("http://{addr}/api/v1/{path}");
    let headers = [("content-type", "application/json")];
    common::send(state, method, &uri, &headers, json).await
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_api_describes_itself(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let uri = format!("http://{addr}/api/v1/openapi.json");
    let response = common::send(&state, Method::GET, &uri, &[], "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let doc: serde_json::Value = serde_json::from_str(&common::text(response).await)?;
    assert!(doc["paths"]["/api/v1/jobs"]["post"].is_object());
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn flow_and_priority_reach_the_tables(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let job = |extra: &str| format!(r#"{{"url":"noop://x",{extra}"key":"k"}}"#);
    let sql = "SELECT flow_key, priority FROM enqueued UNION ALL SELECT flow_key, priority FROM waiting UNION ALL SELECT flow_key, priority FROM scheduled";
    let stored = || async {
        sqlx::query_as::<_, (Option<String>, i32)>(sql)
            .fetch_all(&pool)
            .await
    };
    let clear = || async { sqlx::query("DELETE FROM jobs").execute(&pool).await };

    // enqueued now, from JSON and from `/to/`
    let r = post_job(&state, addr, &job(r#""priority":5,"#)).await;
    assert_eq!(r.status(), StatusCode::CREATED);
    assert_eq!(stored().await?, [(None, 5)]);
    clear().await?;
    let uri = format!("http://{addr}/to/http://{addr}/echo?_flow_key=order-42");
    let r = common::send(&state, Method::POST, &uri, &[], "").await;
    assert_eq!(r.status(), StatusCode::CREATED);
    assert_eq!(stored().await?, [(Some("order-42".to_owned()), 0)]);
    clear().await?;

    // delayed
    post_job(&state, addr, &job(r#""flow_key":"q","delay":3600,"#)).await;
    assert_eq!(stored().await?, [(Some("q".to_owned()), 0)]);
    clear().await?;

    // a bad flow name
    for extra in [r#""flow_key":"Bad Name","#] {
        let r = post_job(&state, addr, &job(extra)).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{extra}");
    }

    // every run of a schedule has them
    let json = r#"{"url":"noop://x","interval":3600,"priority":3}"#;
    assert_eq!(
        put_schedule(&state, addr, "s", json).await.status(),
        StatusCode::CREATED
    );
    assert_eq!(stored().await?, [(None, 3)]);
    let (id,): (i64,) = sqlx::query_as("SELECT next_id FROM schedule_runs")
        .fetch_one(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    let next =
        irisqo::features::schedules::advance(&mut tx, "s", id, None, chrono::Utc::now(), "t")
            .await?;
    tx.commit().await?;
    assert!(next.is_some());
    assert_eq!(stored().await?, [(None, 3), (None, 3)]);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn json_job_is_queued_and_delivered(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;

    let json = format!(
        r#"{{"method":"PUT","url":"http://{addr}/echo",
              "retry":{{"policy":"fixed","count":2,"delay":1}},"timeout":5000,
            "headers":{{"x-a":"b"}},"body":{{"n":1}},"key":"v1-job"}}"#
    );
    let response = post_job(&state, addr, &json).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let job_id: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("job id");
    assert_eq!(
        common::header(&response, "location"),
        Some(format!("/api/v1/jobs/{job_id}"))
    );

    // a repeated key returns the same job
    let again = post_job(&state, addr, &json).await;
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(
        common::header(&again, "irisqo-job-id"),
        Some(job_id.to_string())
    );
    assert_eq!(
        common::text(again).await,
        format!(r#"{{"id":{job_id},"key":"v1-job"}}"#)
    );

    assert_eq!(common::run_enqueued(&state).await, 1);
    assert_eq!(
        common::processed_status(&pool, job_id).await.as_deref(),
        Some("completed")
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn json_job_with_delay_is_scheduled(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;

    let json = format!(r#"{{"method":"POST","url":"http://{addr}/echo","delay":3600}}"#);
    let response = post_job(&state, addr, &json).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_job_stores_its_urls_in_their_canonical_form(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;

    // a delay keeps the job from running: the hosts do not resolve
    let json = r#"{"url":"https://Пример.РФ:443/a/../путь","delay":3600,
                   "callback":{"url":"HTTPS://München.DE:443/./hook"}}"#;
    let response = post_job(&state, addr, json).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let stored: (String, String) =
        sqlx::query_as("SELECT meta->>'url', meta->'callback'->>'url' FROM jobs")
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored,
        (
            "https://xn--e1afmkfd.xn--p1ai/%D0%BF%D1%83%D1%82%D1%8C".to_owned(),
            "https://xn--mnchen-3ya.de/hook".to_owned(),
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn an_invalid_job_is_a_problem_and_is_not_stored(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;

    // every invalid field is reported
    let json = r#"{"method":"GET","url":"ftp://a.example/",
                   "headers":{"host":"x"},"key":"a\u0001b"}"#;
    let response = post_job(&state, addr, json).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = common::text(response).await;
    assert!(body.contains("\"parameter\":\"url\""), "{body}");

    // not JSON, no url
    for bad in ["nope", r#"{"method":"GET"}"#, "{}"] {
        let response = post_job(&state, addr, bad).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(common::count(&pool, "SELECT count(*) FROM jobs").await, 0);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_schedule_is_declared_with_put(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let job = |interval: u32, path: &str| {
        format!(r#"{{"method":"POST","url":"http://{addr}/{path}","interval":{interval}}}"#)
    };

    // created with its first run
    let response = put_schedule(&state, addr, "nightly", &job(3600, "echo")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        common::header(&response, "location").as_deref(),
        Some("/api/v1/schedules/nightly")
    );
    assert_eq!(
        common::header(&response, "irisqo-schedule-id").as_deref(),
        Some("nightly")
    );
    let first = common::header(&response, "irisqo-job-id").expect("job id");
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules").await,
        1
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );

    // a declaration replaces the waiting run (cancelled, as by a pause) with a new job: the new
    // job and rule, one run waiting
    let changed = put_schedule(&state, addr, "nightly", &job(7200, "error")).await;
    assert_eq!(changed.status(), StatusCode::OK);
    let second = common::header(&changed, "irisqo-job-id").expect("job id");
    assert_ne!(second, first);
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules").await,
        1
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );
    assert_eq!(
        common::count(
            &pool,
            "SELECT count(*) FROM processed WHERE status = 'cancelled'"
        )
        .await,
        1
    );
    let (rule, url): (String, String) = sqlx::query_as(
        "SELECT s.rule, j.meta->>'url' FROM schedules s JOIN schedule_runs r USING (schedule_id) JOIN jobs j ON j.id = r.next_id",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(rule, "7200");
    assert!(url.ends_with("/error"), "{url}");

    // the same declaration again changes nothing: the run is the one it was
    let again = put_schedule(&state, addr, "nightly", &job(7200, "error")).await;
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(
        common::header(&again, "irisqo-job-id").as_deref(),
        Some(second.as_str())
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );

    // the pause stays under a declaration, the same or changed
    sqlx::query("UPDATE schedule_runs SET paused = true")
        .execute(&pool)
        .await?;
    put_schedule(&state, addr, "nightly", &job(7200, "error")).await;
    put_schedule(&state, addr, "nightly", &job(3600, "error")).await;
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedule_runs WHERE paused").await,
        1
    );

    // not a schedule (no cron or interval), not an id
    let no_rule = format!(r#"{{"method":"POST","url":"http://{addr}/echo"}}"#);
    assert_eq!(
        put_schedule(&state, addr, "nightly", &no_rule)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let response = put_schedule(&state, addr, "a%01b", &job(60, "echo")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    // the key of the alias is the id of the path, and is named so
    let body: serde_json::Value = serde_json::from_str(&common::text(response).await)?;
    assert_eq!(body["errors"][0]["parameter"], "id", "{body}");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn concurrent_post_declarations_create_one_schedule_and_one_run(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    for i in 0..20 {
        let json = format!(r#"{{"url":"noop://x","interval":3600,"key":"nightly-{i}"}}"#);
        let (first, second) =
            tokio::join!(post_job(&state, addr, &json), post_job(&state, addr, &json));
        let mut statuses = [first.status().as_u16(), second.status().as_u16()];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 201]);
        assert_eq!(
            common::header(&first, "irisqo-job-id"),
            common::header(&second, "irisqo-job-id")
        );
    }
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules").await,
        20
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM processed").await,
        0,
        "no run is replaced"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_cron_schedule_runs_in_its_time_zone(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let declare = |tz: &'static str| {
        let state = state.clone();
        async move {
            let json = format!(
                r#"{{"method":"POST","url":"http://{addr}/echo",
                    "cron":"0 0 9 * * *","tz":"{tz}"}}"#
            );
            put_schedule(&state, addr, "morning", &json).await
        }
    };
    // the hour of the next run in UTC
    let next = || async {
        sqlx::query_as::<_, (String, i32)>(
            "SELECT tz, extract(hour FROM r.next_at AT TIME ZONE 'UTC')::int FROM schedules JOIN schedule_runs AS r USING (schedule_id)",
        )
        .fetch_one(&pool)
        .await
    };

    // 9:00 in Tokyo is 0:00 UTC
    assert_eq!(declare("Asia/Tokyo").await.status(), StatusCode::CREATED);
    assert_eq!(next().await?, ("Asia/Tokyo".to_owned(), 0));

    // another zone is another declaration: the waiting run is replaced
    assert_eq!(declare("UTC").await.status(), StatusCode::OK);
    assert_eq!(next().await?, ("UTC".to_owned(), 9));
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_schedule_through_to_is_declared_the_same_way(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let target = |interval: u32| format!("http://{addr}/echo?_interval={interval}&_key=nightly");

    let first = common::create(&state, addr, &target(3600)).await;
    assert_eq!(first.status(), StatusCode::CREATED);
    assert_eq!(
        common::header(&first, "irisqo-schedule-id").as_deref(),
        Some("nightly")
    );

    // the same key with another rule changes the schedule: one schedule, one waiting run
    let second = common::create(&state, addr, &target(7200)).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_ne!(
        common::header(&second, "irisqo-job-id"),
        common::header(&first, "irisqo-job-id")
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules").await,
        1
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules WHERE rule = '7200'").await,
        1
    );

    // no key: a new schedule with its own id
    let anonymous = common::create(&state, addr, &format!("http://{addr}/echo?_interval=60")).await;
    let id = common::header(&anonymous, "irisqo-schedule-id").expect("schedule id");
    assert_eq!(id.len(), 26, "{id}");
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedules").await,
        2
    );
    Ok(())
}

/// A run of a schedule has the key `{schedule_id}-{ulid}`: the run that continues a cancelled
/// one at its time does not clash with it.
#[sqlx::test(migrations = "./sql/migrations")]
async fn a_run_after_a_cancelled_one_has_its_own_key(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let json = format!(r#"{{"method":"POST","url":"http://{addr}/echo","interval":3600}}"#);
    let response = put_schedule(&state, addr, "nightly", &json).await;
    let run: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|id| id.parse().ok())
        .expect("job id");
    let at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT at FROM scheduled")
        .fetch_one(&pool)
        .await?;

    let cancel = common::request(
        &state,
        Method::POST,
        &format!("http://{addr}/api/v1/jobs/{run}/cancel"),
    )
    .await;
    assert_eq!(cancel.status(), StatusCode::NO_CONTENT);
    let old: String = sqlx::query_scalar("SELECT key FROM jobs WHERE id = $1")
        .bind(run)
        .fetch_one(&pool)
        .await?;
    assert!(old.starts_with("nightly-"));

    // the run that continues the schedule comes after the time of the cancelled one
    let mut tx = pool.begin().await?;
    let next =
        irisqo::features::schedules::advance(&mut tx, "nightly", run, None, at, "test").await?;
    tx.commit().await?;
    assert!(next.is_some());
    let key: String = sqlx::query_scalar("SELECT key FROM jobs WHERE id = $1")
        .bind(next)
        .fetch_one(&pool)
        .await?;
    assert!(key.starts_with("nightly-"));
    assert_ne!(key, old);
    Ok(())
}

/// A run that finishes while a declaration is in flight must not continue the old schedule.
#[sqlx::test(migrations = "./sql/migrations")]
async fn a_run_that_finishes_during_a_declaration_does_not_continue_the_old_schedule(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let json = format!(r#"{{"method":"POST","url":"http://{addr}/echo","interval":3600}}"#);
    let response = put_schedule(&state, addr, "nightly", &json).await;
    let old_run: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|id| id.parse().ok())
        .expect("job id");

    // a declaration in flight: the new run is the next one, and it is not committed yet
    let new_run: i64 = sqlx::query_scalar(
        "INSERT INTO jobs(meta, schedule_id) VALUES ('{\"sink\": \"noop\", \"retry\": \"none\"}', 'nightly') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    // as `upsert`: the schedule first, then the state of its runs
    let mut declaration = pool.begin().await?;
    sqlx::query("SELECT 1 FROM schedules WHERE schedule_id = 'nightly' FOR NO KEY UPDATE")
        .execute(&mut *declaration)
        .await?;
    sqlx::query("UPDATE schedule_runs SET next_id = $1")
        .bind(new_run)
        .execute(&mut *declaration)
        .await?;

    // the old run finishes: it waits for the row of the schedule
    let worker = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await?;
            let next = irisqo::features::schedules::advance(
                &mut tx,
                "nightly",
                old_run,
                None,
                chrono::Utc::now(),
                "test",
            )
            .await?;
            tx.commit().await?;
            Ok::<_, irisqo::models::Error>(next)
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    declaration.commit().await?;

    assert_eq!(
        worker.await??,
        None,
        "the old run is not the next one any more"
    );
    let next_id: Option<i64> = sqlx::query_scalar("SELECT next_id FROM schedule_runs")
        .fetch_one(&pool)
        .await?;
    assert_eq!(next_id, Some(new_run));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn instances_api_lists_state_and_work(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    // by start: c, b, a; not by id
    sqlx::query(
        "INSERT INTO instances (instance_id, roles, version, started_at, seen_at, stopped_at) VALUES
            ('x:c', '{worker,api}', '2', now(), now(), NULL),
            ('z:b', '{worker}', '1', now() - interval '1 hour', now() - interval '20 seconds', NULL),
            ('y:a', '{ui}', '1', now() - interval '2 hours', now() - interval '1 hour', now() - interval '1 hour')",
    )
    .execute(&pool)
    .await?;
    let ids = common::insert_enqueued(&pool, 2).await;
    sqlx::query(
        "INSERT INTO claimed (id, attempt, instance_id, until)
        SELECT id, 0, 'x:c', now() + interval '1 minute' FROM unnest($1::bigint[]) AS id",
    )
    .bind(&ids)
    .execute(&pool)
    .await?;
    let get = async |query: &str| {
        let url = format!("http://{addr}/api/v1/instances{query}");
        common::send_json(&state, Method::GET, &url, "").await
    };
    let listed = |page: &serde_json::Value| -> Vec<(String, String, i64)> {
        let rows = page["data"].as_array().expect("data");
        rows.iter()
            .map(|row| {
                let text = |field: &str| row[field].as_str().expect("text").to_owned();
                let processing = row["processing"].as_i64().expect("number");
                (text("instance_id"), text("status"), processing)
            })
            .collect()
    };
    let row = |id: &str, status: &str, n| (id.to_owned(), status.to_owned(), n);
    let (status, page) = get("").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        listed(&page),
        [
            row("x:c", "running", 2),
            row("z:b", "stale", 0),
            row("y:a", "stopped", 0)
        ]
    );
    assert_eq!(
        page["data"][0]["roles"],
        serde_json::json!(["worker", "api"])
    );
    assert_eq!(page["data"][0]["version"], "2");
    assert!(page["data"][0]["started_at"].is_string());

    let (_, page) = get("?limit=1&status=live").await;
    let next = page["next_cursor"]
        .as_str()
        .expect("a next page")
        .to_owned();
    let (_, page) = get(&format!("?limit=1&status=live&cursor={next}")).await;
    assert_eq!(page["cursor"], next);
    assert_eq!(listed(&page), [row("z:b", "stale", 0)]);
    assert!(page["next_cursor"].is_null(), "the stopped one is left out");

    for (status, id) in [("running", "x:c"), ("stale", "z:b"), ("stopped", "y:a")] {
        let (_, page) = get(&format!("?status={status}")).await;
        let rows = listed(&page);
        assert_eq!(rows.len(), 1, "{status}");
        assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), (id, status));
    }
    for (query, parameter) in [("?status=dead", "status"), ("?cursor=x:c", "cursor")] {
        let (status, problem) = get(query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(problem["errors"][0]["parameter"], parameter);
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn instances_api_pages_past_deleted_one(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    // a microsecond apart, two at the same time
    sqlx::query(
        "INSERT INTO instances (instance_id, roles, version, started_at)
        SELECT id, '{worker}', '1', now() - n * interval '1 microsecond'
        FROM (VALUES ('a', 0), ('b', 1), ('d', 2), ('c', 2), ('e', 3)) AS v(id, n)",
    )
    .execute(&pool)
    .await?;
    let mut listed = Vec::new();
    let mut query = "?limit=1".to_owned();
    loop {
        let url = format!("http://{addr}/api/v1/instances{query}");
        let (status, page) = common::send_json(&state, Method::GET, &url, "").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let id = page["data"][0]["instance_id"]
            .as_str()
            .expect("a row")
            .to_owned();
        // as the retention does between two pages
        sqlx::query("DELETE FROM instances WHERE instance_id = $1")
            .bind(&id)
            .execute(&pool)
            .await?;
        listed.push(id);
        match page["next_cursor"].as_str() {
            Some(next) => query = format!("?limit=1&cursor={next}"),
            None => break,
        }
    }
    assert_eq!(listed, ["a", "b", "d", "c", "e"]);
    Ok(())
}
