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
    let tail = state.stats_tail.get(&pool).await?;
    assert!(
        tail.since > Utc::now() - chrono::Duration::minutes(6),
        "at most 5 minutes back"
    );
    assert_eq!(
        tail.rows.iter().map(|r| r.completed).sum::<i64>(),
        1,
        "only the job not closed"
    );
    // served again within a second, not counted again
    sqlx::query("DELETE FROM processed").execute(&pool).await?;
    let again = state.stats_tail.get(&pool).await?;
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
