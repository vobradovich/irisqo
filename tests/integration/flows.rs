use hyper::{Method, StatusCode};
use sqlx::PgPool;

use crate::{common, ui::send};

async fn json(
    state: &irisqo::AppState,
    method: Method,
    uri: &str,
    body: &str,
) -> (StatusCode, serde_json::Value) {
    let response = common::send(
        state,
        method,
        uri,
        &[("content-type", "application/json")],
        body,
    )
    .await;
    let status = response.status();
    let text = common::text(response).await;
    (status, serde_json::from_str(&text).unwrap_or_default())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_flow_is_declared_changed_paused_and_deleted(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let url = format!("http://{addr}/api/v1/flows");

    let (status, row) = json(
        &state,
        Method::PUT,
        &format!("{url}/emails"),
        r#"{"concurrency": 3, "rate": 5, "rate_period": 60}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    assert_eq!(row["flow_id"], "emails");
    assert_eq!(row["concurrency"], 3);
    assert_eq!(row["rate"], 5);
    assert_eq!(row["rate_period"], 60);
    assert!(row.get("ordered").is_none(), "{row}");
    assert_eq!(row["paused"], false);

    let (status, body) = json(
        &state,
        Method::PUT,
        &format!("{url}/Bad"),
        r#"{"concurrency": 0}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(2), "{body}");

    // the settings are replaced as a whole: the rate goes
    let (status, row) = json(
        &state,
        Method::PUT,
        &format!("{url}/emails"),
        r#"{"concurrency": 2}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["concurrency"], 2);
    assert!(row["rate"].is_null());
    // no body is all the defaults; a new name is created
    let (status, row) = json(&state, Method::PUT, &format!("{url}/nope"), "").await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    assert_eq!(row["concurrency"], 1);
    let gone = common::request(&state, Method::DELETE, &format!("{url}/nope")).await;
    assert_eq!(gone.status(), StatusCode::NO_CONTENT);

    let paused = |at: &'static str| {
        let (state, url) = (state.clone(), format!("{url}/emails{at}"));
        async move { common::request(&state, Method::POST, &url).await.status() }
    };
    assert_eq!(paused("/pause").await, StatusCode::NO_CONTENT);
    let (_, row) = json(&state, Method::GET, &format!("{url}/emails"), "").await;
    assert_eq!(row["paused"], true);
    // a paused flow holds its jobs
    common::insert_in_flow(&pool, "emails", 1).await;
    assert!(common::fetch(&state, 10).await.is_empty());
    // the list counts the waiting job, next to the flow's own fields
    let (_, list) = json(&state, Method::GET, &url, "").await;
    let first = &list["data"][0];
    assert_eq!(first["flow_id"], "emails", "{list}");
    assert_eq!(
        (&first["waiting"], &first["processing"]),
        (&1.into(), &0.into()),
        "{list}"
    );
    assert_eq!(paused("/resume").await, StatusCode::NO_CONTENT);
    assert_eq!(common::fetch(&state, 10).await.len(), 1);

    let deleted = common::request(&state, Method::DELETE, &format!("{url}/emails")).await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let deleted = common::request(&state, Method::DELETE, &format!("{url}/emails")).await;
    assert_eq!(deleted.status(), StatusCode::NOT_FOUND);
    // the jobs use the name: it is no longer declared, but still counted
    let (_, list) = json(&state, Method::GET, &url, "").await;
    assert!(list["data"].as_array().is_some_and(Vec::is_empty), "{list}");
    let other = format!("http://{addr}/api/v1/undeclared-flows");
    let (_, list) = json(&state, Method::GET, &other, "").await;
    assert_eq!(list["data"][0]["flow_id"], "emails", "{list}");
    assert_eq!(list["data"][0]["processing"], 1, "{list}");
    let (status, _) = json(&state, Method::GET, &format!("{url}/emails"), "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_ui_manages_flows(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let base = format!("http://{addr}/ui/flows");

    let (status, _, html) = send(&state, Method::GET, &base, false, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("No declared flows")
            && html.contains(r#"<a href="/ui/flows" aria-current="page">"#)
    );

    // a wrong form is shown again with the reasons
    let (status, _, html) = send(
        &state,
        Method::POST,
        &base,
        false,
        "flow_key=reports&concurrency=x",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("must be a whole number") && html.contains(r#"value="reports""#));

    let (status, _, _) = send(
        &state,
        Method::POST,
        &base,
        false,
        "flow_key=reports&concurrency=4&rate=10&rate_period=60",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, _, html) = send(&state, Method::GET, &base, false, "").await;
    assert!(
        html.contains("reports") && html.contains("10 per 1 min"),
        "{html}"
    );

    let (status, _, html) = send(
        &state,
        Method::GET,
        &format!("{base}/reports/edit"),
        false,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"value="4""#));
    let (status, _, _) = send(
        &state,
        Method::POST,
        &format!("{base}/reports/edit"),
        false,
        "concurrency=2",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let concurrency: i32 =
        sqlx::query_scalar("SELECT concurrency FROM flows WHERE flow_id = 'reports'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(concurrency, 2);

    for (action, shows) in [
        ("pause", ["Paused", "Resume"]),
        ("resume", ["Active", "Pause"]),
        ("delete", ["No declared flows", "No declared flows"]),
    ] {
        let uri = format!("{base}/reports/{action}");
        let (status, headers, _) = send(&state, Method::POST, &uri, true, "").await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{action}");
        assert_eq!(
            headers.get("location").and_then(|v| v.to_str().ok()),
            Some("/ui/flows")
        );
        let (_, _, html) = send(&state, Method::GET, &base, false, "").await;
        assert!(
            shows.iter().all(|text| html.contains(text)),
            "{action}: {html}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_flow_named_new_or_table_is_edited_from_the_ui(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let base = format!("http://{addr}/ui/flows");
    for (key, form) in [
        ("new", "flow_key=new&concurrency=4"),
        ("table", "flow_key=table&concurrency=4"),
    ] {
        let (status, _, _) = send(&state, Method::POST, &base, false, form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{key}");
        let edit = format!("{base}/{key}/edit");
        let (status, _, html) = send(&state, Method::GET, &edit, false, "").await;
        assert_eq!(status, StatusCode::OK, "{key}");
        assert!(
            html.contains(&format!(r#"action="/ui/flows/{key}/edit""#)),
            "{html}"
        );
        let (status, _, _) = send(&state, Method::POST, &edit, false, "concurrency=2").await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{key}");
        let concurrency: i32 =
            sqlx::query_scalar("SELECT concurrency FROM flows WHERE flow_id = $1")
                .bind(key)
                .fetch_one(&pool)
                .await?;
        assert_eq!(concurrency, 2, "{key}");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_ui_filters_and_pages_the_flows(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let base = format!("http://{addr}/ui/flows");
    // 52 declared flows, and jobs in two names that nobody declared
    sqlx::query("INSERT INTO flows(flow_id) SELECT 'q' || lpad(g::text, 2, '0') FROM generate_series(1, 52) g")
        .execute(&pool)
        .await?;
    for flow in ["free-a", "free-b"] {
        common::insert_in_flow(&pool, flow, 1).await;
    }

    // declared by default: a page of 50 by name, no others
    let (_, _, html) = send(&state, Method::GET, &base, false, "").await;
    assert!(html.contains("q01") && html.contains("q50") && !html.contains("q51"));
    assert!(!html.contains("free-a") && html.contains("Next"));
    let (_, _, html) = send(
        &state,
        Method::GET,
        &format!("{base}?part=declared&after=q50"),
        false,
        "",
    )
    .await;
    assert!(html.contains("q51") && html.contains("q52") && !html.contains("free-a"));

    let (_, _, html) = send(
        &state,
        Method::GET,
        &format!("{base}?show=undeclared"),
        false,
        "",
    )
    .await;
    assert!(html.contains("free-a") && html.contains("free-b") && !html.contains("q01"));

    // all: the declared first, then the others, on the page that has room
    let (_, _, html) = send(
        &state,
        Method::GET,
        &format!("{base}?show=all&part=declared&after=q50"),
        false,
        "",
    )
    .await;
    assert!(html.contains("q52") && html.contains("free-a") && html.contains("free-b"));
    assert!(html.find("q52") < html.find("free-a"));
    let (_, _, html) = send(&state, Method::GET, &format!("{base}?show=all"), false, "").await;
    assert!(!html.contains("free-a") && html.contains("Next"));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_repeated_declaration_keeps_the_spent_rate(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let url = format!("http://{addr}/api/v1/flows/q");
    common::insert_in_flow(&pool, "q", 3).await;
    let two_per_hour = r#"{"concurrency": 10, "rate": 2, "rate_period": 3600}"#;
    let (status, row) = json(&state, Method::PUT, &url, two_per_hour).await;
    assert_eq!(status, StatusCode::CREATED);
    // the declaration promoted two jobs: the answer carries their debt
    assert!(!row["next_at"].is_null(), "{row}");
    assert_eq!(common::claim(&state, 10).await.len(), 2);

    let (status, row) = json(&state, Method::PUT, &url, two_per_hour).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!row["next_at"].is_null(), "{row}");
    assert!(common::fetch(&state, 10).await.is_empty());
    // a twice shorter period halves the debt: the bucket is still empty
    let half_hour = r#"{"concurrency": 10, "rate": 2, "rate_period": 1800}"#;
    json(&state, Method::PUT, &url, half_hour).await;
    assert!(common::fetch(&state, 10).await.is_empty());
    let debt: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM next_at - now())::float8 FROM flows WHERE flow_id = 'q'",
    )
    .fetch_one(&pool)
    .await?;
    assert!((1700.0..=1800.0).contains(&debt), "{debt}");
    // without a rate there is no debt
    json(&state, Method::PUT, &url, r#"{"concurrency": 10}"#).await;
    assert_eq!(common::fetch(&state, 10).await.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_waiting_jobs_of_a_flow_count_apart_and_are_no_lag(pool: PgPool) -> anyhow::Result<()> {
    // two jobs of a flow, one of them an hour old; one job without a flow
    let ids = common::insert_in_flow(&pool, "q", 2).await;
    let plain = common::insert_enqueued(&pool, 1).await[0];
    sqlx::query("UPDATE waiting SET at = now() - interval '1 hour' WHERE id = $1")
        .bind(ids[0])
        .execute(&pool)
        .await?;
    let stats = irisqo::db::stats::queue_stats(&pool).await?;
    assert_eq!((stats.waiting, stats.enqueued), (2, 1));
    assert!(stats.lag < 60.0, "a waiting job is no lag: {}", stats.lag);

    // the job without a flow waits: that is the lag
    sqlx::query("UPDATE enqueued SET at = now() - interval '1 hour' WHERE id = $1")
        .bind(plain)
        .execute(&pool)
        .await?;
    let stats = irisqo::db::stats::queue_stats(&pool).await?;
    assert!(stats.lag > 3000.0, "{}", stats.lag);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_wait_is_of_the_oldest_waiting_job_paused_flows_apart(
    pool: PgPool,
) -> anyhow::Result<()> {
    let waits = irisqo::db::stats::queue_waits(&pool).await?;
    assert_eq!((waits.active, waits.paused), (0.0, 0.0));

    // declared, undeclared and paused flows; the newer job of a flow does not count
    sqlx::query("INSERT INTO flows(flow_id, paused) VALUES ('declared', false), ('paused', true)")
        .execute(&pool)
        .await?;
    for (flow, hours) in [("declared", 1), ("undeclared", 2), ("paused", 5)] {
        let ids = common::insert_in_flow(&pool, flow, 2).await;
        sqlx::query("UPDATE waiting SET at = now() - make_interval(hours => $2) WHERE id = $1")
            .bind(ids[0])
            .bind(hours)
            .execute(&pool)
            .await?;
    }
    let waits = irisqo::db::stats::queue_waits(&pool).await?;
    let hours = (waits.active / 3600.0, waits.paused / 3600.0);
    assert!(
        (2.0..2.1).contains(&hours.0) && (5.0..5.1).contains(&hours.1),
        "{hours:?}"
    );

    // a declared flow that is not paused counts as well
    sqlx::query(
        "UPDATE waiting SET at = now() - interval '3 hours'
         WHERE id = (SELECT min(id) FROM waiting WHERE flow_key = 'declared')",
    )
    .execute(&pool)
    .await?;
    let waits = irisqo::db::stats::queue_waits(&pool).await?;
    let hours = waits.active / 3600.0;
    assert!((3.0..3.1).contains(&hours), "{hours}");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_ui_shows_until_when_the_rate_limit_holds_the_jobs(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let base = format!("http://{addr}/ui/flows");
    sqlx::query(
        "INSERT INTO flows(flow_id, concurrency, rate, rate_period) VALUES ('q', 8, 1, 3600)",
    )
    .execute(&pool)
    .await?;
    common::insert_in_flow(&pool, "q", 2).await;
    // nothing started yet: two jobs wait, no limit holds them
    let (_, _, html) = send(&state, Method::GET, &base, false, "").await;
    assert!(
        !html.contains("Rate limited") && html.contains("1 per 1 h · 1 left"),
        "{html}"
    );

    // one start per hour: the second job waits until the bucket has a start free
    assert_eq!(common::fetch(&state, 10).await.len(), 1);
    let (_, _, html) = send(&state, Method::GET, &base, false, "").await;
    assert!(
        html.contains("Rate limited until") && html.contains("1 per 1 h · 0 left"),
        "{html}"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_lowered_limit_or_a_deleted_flow_promotes_again_only_below_it(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let url = format!("http://{addr}/api/v1/flows/q");
    let put = |body: &'static str| json(&state, Method::PUT, &url, body);
    let places = |table: &'static str| common::count(&pool, table);
    put(r#"{"concurrency": 8}"#).await;
    common::insert_in_flow(&pool, "q", 10).await;
    common::promote_sweep(&state).await;
    put(r#"{"concurrency": 1}"#).await;
    // the promoted jobs stay and run
    assert_eq!(places("SELECT count(*) FROM enqueued").await, 8);
    let claimed = common::claim(&state, 10).await;
    assert_eq!(claimed.len(), 8);
    sqlx::query("DELETE FROM claimed WHERE id = ANY($1)")
        .bind(claimed[..7].iter().map(|j| j.job.id).collect::<Vec<_>>())
        .execute(&pool)
        .await?;
    assert_eq!(common::promote_sweep(&state).await, 0);
    sqlx::query("DELETE FROM claimed").execute(&pool).await?;
    assert_eq!(common::promote_sweep(&state).await, 1);
    // a raised limit fills at once
    put(r#"{"concurrency": 3}"#).await;
    assert_eq!(places("SELECT count(*) FROM enqueued").await, 2);
    // undeclared: one place, and the two promoted jobs hold more
    let gone = common::request(&state, Method::DELETE, &url).await;
    assert_eq!(gone.status(), StatusCode::NO_CONTENT);
    common::insert_in_flow(&pool, "q", 1).await;
    assert_eq!(common::promote_sweep(&state).await, 0);
    assert_eq!(places("SELECT count(*) FROM enqueued").await, 2);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn deleting_an_undeclared_flow_answers_404_and_promotes_nothing(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    common::insert_in_flow(&pool, "q", 1).await;
    let url = format!("http://{addr}/api/v1/flows/q");
    let gone = common::request(&state, Method::DELETE, &url).await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM waiting").await,
        1
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_repeated_declaration_or_a_pause_and_resume_moves_no_job_and_spends_no_rate(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let url = format!("http://{addr}/api/v1/flows/q");
    let settings = r#"{"concurrency": 2, "rate": 1, "rate_period": 3600}"#;
    json(&state, Method::PUT, &url, settings).await;
    common::insert_in_flow(&pool, "q", 3).await;
    common::promote_sweep(&state).await;
    let snapshot = || {
        sqlx::query_as::<_, (i64, i64, Option<chrono::DateTime<chrono::Utc>>)>(
            "SELECT (SELECT count(*) FROM enqueued), (SELECT count(*) FROM waiting),
                    (SELECT next_at FROM flows WHERE flow_id = 'q')",
        )
        .fetch_one(&pool)
    };
    let before = snapshot().await?;
    assert_eq!((before.0, before.1), (1, 2));
    json(&state, Method::PUT, &url, settings).await;
    assert_eq!(snapshot().await?, before);
    json(&state, Method::POST, &format!("{url}/pause"), "").await;
    json(&state, Method::POST, &format!("{url}/resume"), "").await;
    assert_eq!(snapshot().await?, before);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_job_of_a_flow_is_waiting_in_its_history_until_its_promotion(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let response = common::create(&state, addr, "http://127.0.0.1:9/x?_flow_key=q").await;
    let by_api: i64 = common::header(&response, "irisqo-job-id")
        .expect("job id")
        .parse()?;
    let by_sql: i64 =
        sqlx::query_scalar(r#"SELECT enqueue_v1('{"url":"noop://x","flow_key":"r"}')"#)
            .fetch_one(&pool)
            .await?;
    let plain: i64 = sqlx::query_scalar(r#"SELECT enqueue_v1('{"url":"noop://x"}')"#)
        .fetch_one(&pool)
        .await?;
    let kinds = |id| {
        let pool = pool.clone();
        async move {
            common::history(&pool, id)
                .await
                .into_iter()
                .map(|(kind, _)| kind)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(kinds(by_api).await, ["waiting"]);
    assert_eq!(kinds(by_sql).await, ["waiting"]);
    assert_eq!(kinds(plain).await, ["enqueued"]);

    assert_eq!(common::fetch(&state, 10).await.len(), 3);
    assert_eq!(kinds(by_api).await, ["waiting", "enqueued", "claimed"]);
    assert_eq!(kinds(by_sql).await, ["waiting", "enqueued", "claimed"]);
    assert_eq!(kinds(plain).await, ["enqueued", "claimed"]);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_promotion_moves_at_most_promote_max_jobs_and_the_promoter_goes_on(
    pool: PgPool,
) -> anyhow::Result<()> {
    let max = irisqo::db::jobqueue::PROMOTE_MAX;
    let state = common::state(pool.clone());
    sqlx::query(
        r#"SELECT enqueue_v1('{"url":"noop://x","flow_key":"q"}') FROM generate_series(1, $1)"#,
    )
    .bind(max * 4)
    .execute(&pool)
    .await?;
    let addr = common::spawn_app(&state).await;
    let url = format!("http://{addr}/api/v1/flows/q");
    let (status, _) = json(&state, Method::PUT, &url, r#"{"concurrency": 100000}"#).await;
    assert_eq!(status, StatusCode::CREATED);
    let enqueued = || common::count(&pool, "SELECT count(*) FROM enqueued");
    assert_eq!(enqueued().await, i64::from(max));

    assert_eq!(common::promote_sweep(&state).await, max);
    state.wake_promoter(["q"]);
    // two batches: the first one hit the cap
    assert_eq!(common::promote_pending(&state).await, max * 2);
    assert_eq!(enqueued().await, i64::from(max * 4));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_cancel_hands_its_flow_to_the_promoter_only_when_it_frees_a_place(
    pool: PgPool,
) -> anyhow::Result<()> {
    use irisqo::db::jobqueue::cancel;
    let waiting = common::insert_in_flow(&pool, "q", 2).await;
    sqlx::query(
        "WITH w AS (DELETE FROM waiting WHERE id = $1 RETURNING id, flow_key)
         INSERT INTO enqueued(id, flow_key) SELECT id, flow_key FROM w",
    )
    .bind(waiting[1])
    .execute(&pool)
    .await?;
    let mut conn = pool.acquire().await?;
    // a job still waiting holds no place of its flow
    assert_eq!(
        cancel(&mut conn, waiting[0], "test", None).await?.0,
        Some(vec![])
    );
    assert_eq!(
        cancel(&mut conn, waiting[1], "test", None).await?.0,
        Some(vec!["q".to_owned()])
    );
    Ok(())
}
