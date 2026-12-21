use std::time::Duration;

use chrono::{DateTime, Utc};
use hyper::{Method, StatusCode};
use irisqo::{db, services::queuestats::close_buckets};
use sqlx::{PgConnection, PgExecutor, PgPool};

use crate::common;

/// The minutes from `from` minutes before the current one to the last one due: it ended
/// `MARGIN` (30 s) ago, the one before the current one or the one before it.
async fn minutes_due(conn: &mut PgConnection, from: i32) -> i64 {
    sqlx::query_scalar(
        "SELECT (extract(epoch FROM date_trunc('minute', now() - interval '90 seconds')
            - date_trunc('minute', now())) / 60)::int8 + $1 + 1",
    )
    .bind(from)
    .fetch_one(conn)
    .await
    .expect("minutes due")
}

/// A closed bucket without jobs, `span` long, that starts `ago` before the current minute.
async fn insert_empty_bucket(db: impl PgExecutor<'_>, ago: &str, span: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO stats (bucket, span, completed, failed, cancelled, retried, released, dur_sum, dur_count, dur_max)
        VALUES (date_trunc('minute', now()) - $1::interval, $2::interval, 0, 0, 0, 0, 0, 0, 0, 0)",
    )
    .bind(ago)
    .bind(span)
    .execute(db)
    .await?;
    Ok(())
}

/// Closes the buckets due now, a call each, as the service does; returns how many. On the
/// connection of the test's transaction: `now()` is the same in every statement of it, and no
/// minute ends between two of them.
async fn close(conn: &mut PgConnection) -> i64 {
    let mut closed: i64 = 0;
    while db::stats::close_bucket(conn).await.expect("close") {
        closed += 1;
    }
    closed
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn closing_buckets_counts_each_finished_job_once(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let ids = common::insert_enqueued(&pool, 4).await;
    assert_eq!(common::run_enqueued(&state).await, 4);
    let started: i64 = common::count(
        &pool,
        "SELECT count(*) FROM processed WHERE started_at IS NOT NULL",
    )
    .await;
    assert_eq!(started, 4, "a finished attempt keeps its start");

    let mut tx = pool.begin().await?;
    // the last closed bucket is 6 min ago: the next ones are closed up to the last one due
    insert_empty_bucket(&mut *tx, "6 minutes", "1 minute").await?;
    // all four in the first bucket to close: completed 2 s, completed 20 s, failed 1 s, cancelled
    sqlx::query(
        "UPDATE processed AS p
        SET at = date_trunc('minute', now()) - interval '5 minutes' + interval '30 seconds',
            status = v.status,
            started_at = date_trunc('minute', now()) - interval '5 minutes' + interval '30 seconds' - v.took
        FROM unnest($1::bigint[], $2::text[], $3::interval[]) AS v(id, status, took) WHERE p.id = v.id",
    )
    .bind(&ids)
    .bind(["completed", "completed", "failed", "cancelled"])
    .bind([Some("2 seconds"), Some("20 seconds"), Some("1 second"), None::<&str>])
    .execute(&mut *tx)
    .await?;
    // two retries and a release in the same minute, a retry in the minute before the first closed
    sqlx::query(
        "INSERT INTO history (id, attempt, kind, at)
        SELECT $1, 1, kind, date_trunc('minute', now()) - b + interval '10 seconds'
        FROM (VALUES ('retried', interval '5 minutes'), ('retried', interval '5 minutes'),
            ('released', interval '5 minutes'), ('retried', interval '7 minutes')) AS v(kind, b)",
    )
    .bind(ids[0])
    .execute(&mut *tx)
    .await?;

    // a minute is due once it ended 30 s ago: from 5 min before the current one to 1 or 2
    let closed = close(&mut tx).await;
    assert_eq!(closed, minutes_due(&mut tx, 5).await);
    let (buckets, empty): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE completed + failed + cancelled = 0)
        FROM stats",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(
        (buckets, empty),
        (1 + closed, closed),
        "an empty bucket gets its row of zeros"
    );
    let (completed, failed, cancelled, retried, released): (i32, i32, i32, i32, i32) =
        sqlx::query_as(
            "SELECT completed, failed, cancelled, retried, released FROM stats WHERE completed > 0",
        )
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!((completed, failed, cancelled), (2, 1, 1));
    assert_eq!((retried, released), (2, 1), "the one before is not counted");
    let (dur_sum, dur_count, dur_max): (f64, i32, f64) =
        sqlx::query_as("SELECT dur_sum, dur_count, dur_max FROM stats WHERE completed > 0")
            .fetch_one(&mut *tx)
            .await?;
    assert!((dur_sum - 23.0).abs() < 0.001, "{dur_sum}");
    assert_eq!(dur_count, 3, "cancelled has no duration");
    assert!((dur_max - 20.0).abs() < 0.001, "{dur_max}");
    let top: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, status FROM stats_top ORDER BY duration DESC")
            .fetch_all(&mut *tx)
            .await?;
    assert_eq!(
        top,
        vec![
            (ids[1], "completed".to_owned()),
            (ids[0], "completed".to_owned()),
            (ids[2], "failed".to_owned())
        ]
    );

    // a second tick changes nothing: the buckets are closed once
    assert_eq!(close(&mut tx).await, 0);
    sqlx::query("DELETE FROM processed")
        .execute(&mut *tx)
        .await?;
    assert_eq!(close(&mut tx).await, 0);
    let still: i32 = sqlx::query_scalar("SELECT sum(completed)::int FROM stats")
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(still, 2, "a closed bucket keeps what it counted");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn first_close_takes_the_last_bucket_due_and_goes_on_from_it(
    pool: PgPool,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    assert_eq!(close(&mut tx).await, 1, "the last minute due");
    let (bucket, due): (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT bucket, date_trunc('minute', now() - interval '90 seconds')
        FROM stats",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(bucket, due);
    assert_eq!(close(&mut tx).await, 0, "the next one is not due yet");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn close_buckets_catches_up_after_a_pause(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    insert_empty_bucket(&pool, "1 hour", "1 minute").await?;
    close_buckets(&state, Duration::from_secs(60)).await;
    // 40 s, not the margin of 30: a minute may come due after the call
    let left = common::count(
        &pool,
        "SELECT count(*) FROM (SELECT max(bucket + span) AS f FROM stats) AS n
        WHERE f + interval '1 minute' <= now() - interval '40 seconds'",
    )
    .await;
    assert_eq!(left, 0, "no bucket due is left");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn close_buckets_closes_one_when_budget_is_spent(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    insert_empty_bucket(&pool, "1 hour", "1 minute").await?;
    close_buckets(&state, Duration::ZERO).await;
    let closed = common::count(&pool, "SELECT count(*) - 1 FROM stats").await;
    assert_eq!(closed, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn closing_goes_on_from_the_end_of_a_longer_row(pool: PgPool) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    // an hour merged into one row ends an hour ago
    insert_empty_bucket(&mut *tx, "2 hours", "1 hour").await?;
    assert_eq!(
        close(&mut tx).await,
        minutes_due(&mut tx, 60).await,
        "the minutes from an hour ago to the last one due"
    );
    let first: bool = sqlx::query_scalar(
        "SELECT min(bucket) = date_trunc('minute', now()) - interval '1 hour'
        FROM stats WHERE span = '1 minute'",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert!(first, "the first minute after the row");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_live_tail_starts_where_the_closed_buckets_end(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let ids = common::insert_enqueued(&pool, 2).await;
    common::run_enqueued(&state).await;
    // one finished 10 min ago, closed with its minute; one now, in no bucket yet
    sqlx::query(
        "UPDATE processed SET at = now() - interval '10 minutes', started_at = now() - interval '10 minutes'
        WHERE id = $1",
    )
    .bind(ids[0])
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO stats (bucket, span, completed, failed, cancelled, retried, released, dur_sum, dur_count, dur_max)
        VALUES (date_trunc('minute', now()) - interval '10 minutes', '1 minute', 1, 0, 0, 0, 0, 0, 1, 0)",
    )
    .execute(&pool)
    .await?;
    let tail = state.stats.tail(&pool).await?;
    assert!(
        tail.since > Utc::now() - chrono::Duration::minutes(6),
        "at most 5 minutes back"
    );
    assert!(
        tail.closed_until.expect("a closed bucket") < Utc::now() - chrono::Duration::minutes(8),
        "the end of the last bucket: the minutes up to the tail are counted by neither"
    );
    assert_eq!(
        tail.rows.iter().map(|r| r.completed).sum::<i64>(),
        1,
        "only the job not closed"
    );
    // served again within a second, not counted again
    sqlx::query("DELETE FROM processed").execute(&pool).await?;
    let again = state.stats.tail(&pool).await?;
    assert_eq!(again.rows.iter().map(|r| r.completed).sum::<i64>(), 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn stats_page_shows_the_closed_buckets_the_tops_of_a_day_and_the_failing_schedules(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ids = common::insert_enqueued(&pool, 3).await;
    let (id, run, paused_run) = (ids[0], ids[1], ids[2]);
    common::run_enqueued(&state).await;
    // the last finished run of two schedules failed; one of them is paused
    sqlx::query(
        "WITH s AS (INSERT INTO schedules (schedule_id, rule, meta)
            VALUES ('nightly', '60', '{}'), ('paused', '60', '{}')),
        r AS (INSERT INTO schedule_runs (schedule_id, next_at, paused)
            VALUES ('nightly', now() + interval '1 hour', false), ('paused', now() + interval '1 hour', true)),
        j AS (UPDATE jobs SET schedule_id = CASE WHEN id = $1 THEN 'nightly' ELSE 'paused' END
            WHERE id IN ($1, $2))
        UPDATE processed SET status = 'failed' WHERE id IN ($1, $2)",
    )
    .bind(run)
    .bind(paused_run)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO stats (bucket, span, completed, failed, cancelled, retried, released, dur_sum, dur_count, dur_max)
        VALUES (date_trunc('minute', now()) - interval '1 hour', '1 minute', 7, 2, 0, 4, 0, 9, 9, 3)",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO stats_top (bucket, id, duration, attempt, status)
        VALUES (date_trunc('minute', now()) - interval '1 hour', $1, 1.5, 0, 'failed'),
            (date_trunc('minute', now()) - interval '2 hours', $1, 0.5, 0, 'completed')",
    )
    .bind(id)
    .execute(&pool)
    .await?;
    let page = async |query: &str| {
        let response = common::request(
            &state,
            Method::GET,
            &format!("http://{addr}/ui/stats?{query}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{query}");
        common::text(response).await
    };
    for period in ["6h", "24h", "7d", "30d"] {
        let html = page(&format!("period={period}")).await;
        // the closed 7 and, live, the job run above
        assert!(html.contains("<strong>8</strong>"), "{period}: completed");
        assert!(html.contains(" · live</strong>"), "{period}: the live bar");
        assert!(html.contains("<strong>4</strong>"), "{period}: retried");
        // a bar of 6 hours or a day may hold the live job too
        assert!(
            html.contains("7 completed</span>") || html.contains("8 completed</span>"),
            "{period}: the tooltip of its bar"
        );
        assert!(
            html.contains("/ui/schedules/nightly\""),
            "{period}: the schedule whose last run failed"
        );
        assert!(
            !html.contains("/ui/schedules/paused\""),
            "{period}: not a paused one"
        );
        let tops = html.matches(&format!("/ui/jobs/{id}\"")).count();
        if period.ends_with('h') {
            assert_eq!(tops, 1, "{period}: the slowest job, once for its two runs");
            assert!(html.contains("1.5 s"), "{period}: its duration");
            assert!(
                html.contains("status failed"),
                "{period}: the status of that run, not of the job now"
            );
        } else {
            assert_eq!(tops, 0, "{period}: no tops over a day");
        }
    }
    // a bar of 24 hours opens its hour: the one before the current holds the bucket of an hour ago
    // (in the first minutes of an hour it is cut to the latest hour, which holds it too)
    let html = page("period=24h").await;
    let links: Vec<&str> = html
        .split("period=1h&#38;at=")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert_eq!(links.len(), 24, "a link a bar");
    let hour = page(&format!("period=1h&at={}", links[22])).await;
    assert!(hour.contains("7 completed</span>"), "its minute");
    // 3 hours ago is past whatever the minute: the latest hour starts at most 62 minutes ago
    let past = page(&format!("period=1h&at={}", links[20])).await;
    assert!(
        past.contains(
            r#"href="/ui/stats?period=1h" role="button" class="secondary" aria-label="Latest""#
        ),
        "a past hour links the latest"
    );
    let latest = page(&format!("period=1h&at={}", links[23])).await;
    assert!(
        latest.contains(r#"aria-disabled="true" aria-label="Latest""#),
        "the current hour is the latest"
    );
    // the Jobs page sums the buckets of the last 24 hours: the jobs run above are not closed yet
    let response = common::request(&state, Method::GET, &format!("http://{addr}/ui/jobs")).await;
    let html = common::text(response).await;
    assert!(
        html.contains("of 9 processed"),
        "completed and failed of the bucket"
    );
    Ok(())
}

/// `GET /api/v1/{path}` of the app: the status and the JSON.
async fn get(
    state: &irisqo::AppState,
    addr: std::net::SocketAddr,
    path: &str,
) -> (StatusCode, serde_json::Value) {
    common::send_json(
        state,
        Method::GET,
        &format!("http://{addr}/api/v1/{path}"),
        "",
    )
    .await
}

fn time(value: &serde_json::Value) -> DateTime<Utc> {
    value.as_str().and_then(|at| at.parse().ok()).expect("time")
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn queue_stats_api_counts_states_once_a_second(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    common::insert_enqueued(&pool, 3).await;
    common::insert_in_flow(&pool, "erp", 2).await;
    let (status, first) = get(&state, addr, "stats/queue").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    for (field, count) in [
        ("scheduled", 0),
        ("waiting", 2),
        ("enqueued", 3),
        ("processing", 0),
        ("instances", 0),
    ] {
        assert_eq!(first[field], count, "{field}");
    }
    assert!(first["lag_seconds"].is_number(), "{first}");

    // many at once after the second: one count for all of them
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let gets = (0..10).map(|_| get(&state, addr, "stats/queue"));
    let answers = futures::future::join_all(gets).await;
    assert_ne!(answers[0].1["at"], first["at"], "counted again");
    for (_, answer) in &answers {
        assert_eq!(answer["at"], answers[0].1["at"], "the same count");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn job_stats_api_sums_closed_and_live_minutes_by_slot(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    common::insert_enqueued(&pool, 1).await;
    common::run_enqueued(&state).await;
    sqlx::query(
        "INSERT INTO stats (bucket, span, completed, failed, cancelled, retried, released, dur_sum, dur_count, dur_max)
        VALUES (date_trunc('minute', now()) - interval '1 hour', '1 minute', 7, 2, 1, 4, 3, 18, 9, 5)",
    )
    .execute(&pool)
    .await?;
    for (period, slots, step) in [
        ("6h", 72, 300),
        ("24h", 24, 3600),
        ("7d", 28, 21_600),
        ("30d", 30, 86_400),
    ] {
        let (status, stats) = get(&state, addr, &format!("stats/jobs?period={period}")).await;
        assert_eq!(status, StatusCode::OK, "{stats}");
        assert_eq!(stats["period"], period);
        let rows = stats["slots"].as_array().expect("slots");
        assert_eq!(rows.len(), slots, "{period}: the empty ones too");
        assert_eq!(rows[0]["at"], stats["since"], "{period}");
        assert_eq!(
            time(&rows[1]["at"]) - time(&rows[0]["at"]),
            chrono::Duration::seconds(step),
            "{period}"
        );
        let (since, until) = (time(&stats["since"]), time(&stats["until"]));
        assert_eq!(
            until - since,
            chrono::Duration::seconds(i64::try_from(slots)? * step),
            "{period}"
        );
        // the scheduler stood still for an hour: what is closed ends there, not 5 minutes ago
        let closed = Utc::now() - time(&stats["closed_until"]);
        assert!(
            (58..=60).contains(&closed.num_minutes()),
            "{period}: {closed}"
        );
        // the closed 7 and the live one
        let totals = &stats["totals"];
        assert_eq!(totals["completed"], 8, "{period}");
        assert_eq!(
            (&totals["failed"], &totals["cancelled"]),
            (&2.into(), &1.into())
        );
        assert_eq!(
            (&totals["retried"], &totals["released"]),
            (&4.into(), &3.into())
        );
        assert_eq!(totals["duration_max_seconds"], 5.0);
        let sum: i64 = rows
            .iter()
            .filter_map(|row| row["completed"].as_i64())
            .sum();
        assert_eq!(sum, 8, "{period}: the slots sum to the totals");
    }
    // a past day without jobs, from a time inside of a slot
    let day = Utc::now() - chrono::Duration::days(5);
    let at = day.format("%Y-%m-%dT05:07:30Z");
    let (status, stats) = get(&state, addr, &format!("stats/jobs?since={at}")).await;
    assert_eq!(status, StatusCode::OK, "{stats}");
    assert_eq!(stats["since"], day.format("%Y-%m-%dT05:00:00Z").to_string());
    assert_eq!(stats["closed_until"], stats["until"], "all closed");
    assert_eq!(stats["totals"]["completed"], 0);
    assert!(stats["totals"]["duration_avg_seconds"].is_null());
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn job_stats_api_counts_open_minutes_of_past_period(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    common::insert_enqueued(&pool, 1).await;
    common::run_enqueued(&state).await;
    // every time is from this minute: the test may go on into the next one
    let minute: DateTime<Utc> = sqlx::query_scalar("SELECT date_trunc('minute', now())")
        .fetch_one(&pool)
        .await?;
    let closed = minute - chrono::Duration::minutes(2);
    sqlx::query(
        "INSERT INTO stats (bucket, span, completed, failed, cancelled, retried, released, dur_sum, dur_count, dur_max)
        VALUES ($1 - interval '1 minute', '1 minute', 7, 0, 0, 0, 0, 0, 0, 0)",
    )
    .bind(closed)
    .execute(&pool)
    .await?;
    // finished in the last minute of the hour, not closed yet
    sqlx::query("UPDATE processed SET at = $1, started_at = $1")
        .bind(minute - chrono::Duration::seconds(30))
        .execute(&pool)
        .await?;
    let since = minute - chrono::Duration::hours(1);
    let path = format!(
        "stats/jobs?period=1h&since={}",
        since.format("%Y-%m-%dT%H:%M:%SZ")
    );
    let (status, stats) = get(&state, addr, &path).await;
    assert_eq!(status, StatusCode::OK, "{stats}");
    assert_eq!(time(&stats["until"]), minute, "the hour is over");
    assert_eq!(time(&stats["closed_until"]), closed);
    assert_eq!(
        stats["totals"]["completed"], 8,
        "the closed 7 and the open one"
    );
    assert_eq!(stats["slots"][59]["completed"], 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn job_stats_api_without_closed_minute_closes_none(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ids = common::insert_enqueued(&pool, 3).await;
    common::run_enqueued(&state).await;
    // no scheduler has run: one finished now, one 3 minutes ago, one before the live minutes
    sqlx::query(
        "UPDATE processed AS p SET at = now() - v.ago, started_at = now() - v.ago
        FROM (VALUES ($1::bigint, interval '3 minutes'), ($2, interval '10 minutes')) AS v(id, ago)
        WHERE p.id = v.id",
    )
    .bind(ids[0])
    .bind(ids[1])
    .execute(&pool)
    .await?;
    let (status, stats) = get(&state, addr, "stats/jobs?period=1h").await;
    assert_eq!(status, StatusCode::OK, "{stats}");
    assert_eq!(stats["closed_until"], stats["since"], "nothing is closed");
    assert_eq!(stats["totals"]["completed"], 2, "the live minutes");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn times_of_one_slot_share_cached_read(pool: PgPool) -> anyhow::Result<()> {
    use irisqo::{db::stats::TopBy, features::stats::Period};
    let state = common::state(pool.clone());
    let start: DateTime<Utc> = "2026-12-14T05:00:00Z".parse()?;
    let inside = start + chrono::Duration::seconds(1234);
    // a read each, of a cache of 15 s: the others cut the same way
    let read = async |since| {
        let top = state
            .stats
            .top_jobs(&pool, TopBy::Duration, Period::Day, since);
        top.await
    };
    let (first, second) = (read(start).await?, read(inside).await?);
    assert!(std::sync::Arc::ptr_eq(&first, &second), "read once");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn schedule_page_opens_right_after_its_404(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool);
    let addr = common::spawn_app(&state).await;
    let page = format!("http://{addr}/ui/schedules/new");
    let response = common::request(&state, Method::GET, &page).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let uri = format!("http://{addr}/api/v1/schedules/new");
    let body = r#"{"url": "noop://x", "interval": 3600}"#;
    let (status, answer) = common::send_json(&state, Method::PUT, &uri, body).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let response = common::request(&state, Method::GET, &page).await;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn top_jobs_api_ranks_runs_by_duration_or_attempt(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ids = common::insert_enqueued(&pool, 2).await;
    sqlx::query(
        "INSERT INTO stats_top (bucket, id, duration, attempt, status)
        SELECT date_trunc('minute', now()) - interval '1 hour', id, duration, attempt, status
        FROM (VALUES ($1::bigint, 1.5::float8, 0, 'completed'), ($2, 0.5, 2, 'failed'), (999, 9, 0, 'cancelled'))
            AS v(id, duration, attempt, status)",
    )
    .bind(ids[0])
    .bind(ids[1])
    .execute(&pool)
    .await?;
    let ranked = |top: &serde_json::Value| -> Vec<i64> {
        let rows = top["data"].as_array().expect("data");
        rows.iter().filter_map(|row| row["id"].as_i64()).collect()
    };
    let (status, top) = get(&state, addr, "stats/top-jobs").await;
    assert_eq!(status, StatusCode::OK, "{top}");
    assert_eq!(top["period"], "24h");
    assert_eq!(ranked(&top), [999, ids[0], ids[1]]);
    assert!(top["data"][0].get("meta").is_none(), "the job is deleted");
    assert_eq!(top["data"][1]["status"], "completed");
    assert_eq!(top["data"][1]["duration_seconds"], 1.5);
    assert!(top["data"][1]["meta"].is_object());
    let (_, top) = get(&state, addr, "stats/top-jobs?by=attempt&period=6h").await;
    assert_eq!(ranked(&top), [ids[1]], "only a job that was tried again");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn schedule_stats_api_counts_runs_and_lists_failing(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ids = common::insert_enqueued(&pool, 3).await;
    common::run_enqueued(&state).await;
    // two runs of the rule, the last one failed, and before them a run now
    sqlx::query(
        "WITH s AS (INSERT INTO schedules (schedule_id, rule, meta) VALUES ('nightly', '60', '{}')),
        r AS (INSERT INTO schedule_runs (schedule_id, next_at) VALUES ('nightly', now() + interval '1 hour')),
        j AS (UPDATE jobs SET schedule_id = 'nightly', scheduled_at = CASE WHEN id > $1 THEN now() END)
        UPDATE processed SET status = 'failed', attempt = 1 WHERE id = $2",
    )
    .bind(ids[0])
    .bind(ids[2])
    .execute(&pool)
    .await?;
    let (status, stats) = get(&state, addr, "schedules/nightly/stats?period=7d").await;
    assert_eq!(status, StatusCode::OK, "{stats}");
    assert_eq!(stats["slots"].as_array().map(Vec::len), Some(28));
    for counts in [&stats["totals"], &stats["slots"][27]] {
        for (field, count) in [
            ("completed", 1),
            ("failed", 1),
            ("cancelled", 0),
            ("manual", 1),
            ("retried", 1),
        ] {
            assert_eq!(counts[field], count, "{field}: {counts}");
        }
    }
    let (status, _) = get(&state, addr, "schedules/none/stats").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, failing) = get(&state, addr, "stats/failing-schedules").await;
    assert_eq!(status, StatusCode::OK, "{failing}");
    assert_eq!(failing["data"].as_array().map(Vec::len), Some(1));
    assert_eq!(failing["data"][0]["schedule_id"], "nightly");
    assert_eq!(failing["data"][0]["job_id"], ids[2]);
    assert!(failing["data"][0]["failed_at"].is_string());
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn stats_api_refuses_wrong_period(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool);
    let addr = common::spawn_app(&state).await;
    let ago = |days| {
        (Utc::now() - chrono::Duration::days(days))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    for (path, parameter) in [
        ("stats/jobs?period=2h".to_owned(), "period"),
        ("stats/top-jobs?period=7d".to_owned(), "period"),
        ("schedules/x/stats?period=30d".to_owned(), "period"),
        ("stats/top-jobs?by=url".to_owned(), "by"),
        ("stats/jobs?since=yesterday".to_owned(), "since"),
        (format!("stats/jobs?since={}", ago(-1)), "since"),
        (format!("stats/jobs?since={}", ago(31)), "since"),
        (format!("stats/top-jobs?since={}", ago(2)), "since"),
    ] {
        let (status, problem) = get(&state, addr, &path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            problem["errors"].as_array().map(Vec::len),
            Some(1),
            "{path}"
        );
        assert_eq!(problem["errors"][0]["parameter"], parameter, "{path}");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn failed_stats_read_is_503_with_retry_after(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    sqlx::query("DROP TABLE stats_top").execute(&pool).await?;
    let uri = format!("http://{addr}/api/v1/stats/top-jobs");
    let response = common::request(&state, Method::GET, &uri).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "1");
    Ok(())
}
