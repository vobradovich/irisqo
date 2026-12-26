use std::time::Duration;

use hyper::{Method, StatusCode};
use irisqo::db::jobview::{self, JobQuery, JobStatus, SourceFilter, StatusFilter};
use sqlx::PgPool;

use crate::common::{self, job_id};

/// A request without a body.
async fn send(
    state: &irisqo::AppState,
    method: Method,
    uri: &str,
    htmx: bool,
) -> (StatusCode, hyper::HeaderMap, String) {
    crate::ui::send(state, method, uri, htmx, "").await
}

fn query(status: StatusFilter) -> JobQuery {
    JobQuery {
        status,
        limit: 50,
        ..JobQuery::default()
    }
}

/// A page of the list: these tests never reach its deadline.
async fn page(pool: &PgPool, q: &JobQuery) -> jobview::JobRows {
    match jobview::list(pool, q).await.expect("list") {
        jobview::JobList::Page(page) => page,
        jobview::JobList::PastDeadline => panic!("past the deadline"),
    }
}

async fn statuses(pool: &PgPool, q: &JobQuery) -> Vec<(i64, JobStatus)> {
    page(pool, q)
        .await
        .jobs
        .into_iter()
        .map(|j| (j.id, j.status))
        .collect()
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn list_shows_every_state(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let completed = job_id(&state, addr, &format!("{echo}?_key=order-7731")).await;
    let failed = job_id(&state, addr, &format!("{echo}?status=404")).await;
    let retrying = job_id(
        &state,
        addr,
        &format!("{echo}?status=503&_retry=3|fixed|60"),
    )
    .await;
    common::run_enqueued(&state).await;
    let scheduled = job_id(&state, addr, &format!("{echo}?_delay=600")).await;
    let processing = job_id(&state, addr, &format!("{echo}?n=1")).await;
    assert_eq!(common::fetch(&state, 10).await.len(), 1);
    let enqueued = job_id(&state, addr, &format!("{echo}?n=2")).await;
    // the flow's one place is taken by the first: the second waits for it
    let promoted = job_id(&state, addr, &format!("{echo}?n=3&_flow_key=q")).await;
    common::promote_sweep(&state).await;
    let waiting = job_id(&state, addr, &format!("{echo}?n=4&_flow_key=q")).await;

    let all = statuses(&pool, &query(StatusFilter::All)).await;
    let expected = [
        (waiting, JobStatus::Waiting),
        (promoted, JobStatus::Enqueued),
        (enqueued, JobStatus::Enqueued),
        (processing, JobStatus::Processing),
        (scheduled, JobStatus::Scheduled),
        (retrying, JobStatus::Retrying),
        (failed, JobStatus::Failed),
        (completed, JobStatus::Completed),
    ];
    assert_eq!(all, expected, "newest first, one state each");
    let active: Vec<i64> = statuses(&pool, &query(StatusFilter::Active))
        .await
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        active,
        [waiting, promoted, enqueued, processing, scheduled, retrying]
    );
    assert_eq!(
        statuses(&pool, &query(StatusFilter::Only(JobStatus::Waiting))).await,
        [(waiting, JobStatus::Waiting)]
    );
    assert_eq!(
        statuses(&pool, &query(StatusFilter::Only(JobStatus::Enqueued))).await,
        [
            (promoted, JobStatus::Enqueued),
            (enqueued, JobStatus::Enqueued)
        ]
    );
    assert_eq!(
        statuses(&pool, &query(StatusFilter::Only(JobStatus::Failed))).await,
        [(failed, JobStatus::Failed)]
    );

    // search: key, id, a part of the URL
    for (search, expected) in [
        ("order-7731", vec![completed]),
        (&*failed.to_string(), vec![failed]),
        ("status=503", vec![retrying]),
    ] {
        let q = JobQuery {
            search: Some(search.to_owned()),
            ..query(StatusFilter::All)
        };
        let found: Vec<i64> = statuses(&pool, &q)
            .await
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(found, expected, "{search}");
    }
    // keyset paging and the schedule filter
    let q = JobQuery {
        before: Some(scheduled),
        limit: 2,
        ..query(StatusFilter::All)
    };
    assert_eq!(statuses(&pool, &q).await.len(), 2);
    let q = JobQuery {
        source: SourceFilter::Schedule,
        ..query(StatusFilter::All)
    };
    assert!(statuses(&pool, &q).await.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_search_by_url_reads_a_window_of_ids_and_links_the_next(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let old = job_id(&state, addr, &format!("{echo}?rare=partner")).await;
    // a window and a half of ids later
    sqlx::query("SELECT setval(pg_get_serial_sequence('jobs', 'id'), $1)")
        .bind(old + jobview::SEARCH_WINDOW * 3 / 2)
        .execute(&pool)
        .await?;
    let new = job_id(&state, addr, &format!("{echo}?n=1")).await;

    let search = |text: &str, before| JobQuery {
        search: Some(text.to_owned()),
        before,
        ..query(StatusFilter::All)
    };
    let first = page(&pool, &search("rare=partner", None)).await;
    assert!(first.jobs.is_empty(), "the old job is past the window");
    let from = first.searched_from.expect("a window");
    assert_eq!(from, new + 1 - jobview::SEARCH_WINDOW);
    let next = page(&pool, &search("rare=partner", Some(from))).await;
    assert_eq!(next.jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [old]);
    assert_eq!(
        next.searched_from, None,
        "the next window reaches the oldest job"
    );
    // the pending jobs are few: a search of them reads them all, with no window
    let pending = JobQuery {
        status: StatusFilter::Active,
        ..search("rare=partner", None)
    };
    let pending = page(&pool, &pending).await;
    assert_eq!(pending.jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [old]);
    assert_eq!(pending.searched_from, None);
    // nor for the runs of a schedule
    sqlx::query("WITH s AS (INSERT INTO schedules(schedule_id, rule, meta) VALUES ('nightly', '60', '{}')) UPDATE jobs SET schedule_id = 'nightly' WHERE id = $1")
        .bind(old)
        .execute(&pool)
        .await?;
    let runs = JobQuery {
        schedule_id: Some("nightly".to_owned()),
        ..search("rare=partner", None)
    };
    let runs = page(&pool, &runs).await;
    assert_eq!(runs.jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [old]);
    assert_eq!(runs.searched_from, None);

    // two characters are no search yet: the whole list
    let (_, _, short) = send(
        &state,
        Method::GET,
        &format!("http://{addr}/ui/jobs?status=all&q=ra"),
        false,
    )
    .await;
    assert!(
        short.contains(&format!(r#"href="/ui/jobs/{new}""#)),
        "{short}"
    );
    let (_, _, html) = send(
        &state,
        Method::GET,
        &format!("http://{addr}/ui/jobs?status=all&q=rare%3Dpartner"),
        false,
    )
    .await;
    assert!(
        html.contains(&format!("No match among the jobs from #{from} on.")),
        "{html}"
    );
    assert!(
        html.contains(r#"hx-trigger="every 5s""#),
        "a search by URL refreshes slower"
    );
    assert!(
        html.contains(&format!(r#"href="/ui/jobs?status=all&#38;q=rare%3Dpartner&#38;cursor={from}" role="button" class="secondary">Search older jobs"#)),
        "{html}"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn cancel_and_retry_through_the_api(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let api = |id: i64, action: &str| format!("http://{addr}/api/v1/jobs/{id}/{action}");
    let pending = job_id(&state, addr, &format!("http://{addr}/echo?_delay=600")).await;

    assert_eq!(
        send(&state, Method::POST, &api(pending, "retry"), false)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(&state, Method::POST, &api(pending, "cancel"), false)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        common::processed_status(&pool, pending).await.as_deref(),
        Some("cancelled")
    );
    // the result of a cancelled job is still there
    assert_eq!(
        send(&state, Method::GET, &api(pending, "result"), false)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        common::history(&pool, pending)
            .await
            .pop()
            .map(|h| h.0)
            .as_deref(),
        Some("cancelled")
    );
    assert_eq!(
        send(&state, Method::POST, &api(pending, "cancel"), false)
            .await
            .0,
        StatusCode::CONFLICT
    );

    // a processed job runs again, with the next retry number
    assert_eq!(
        send(&state, Method::POST, &api(pending, "retry"), false)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM enqueued WHERE id = $1")
        .bind(pending)
        .fetch_one(&pool)
        .await?;
    assert_eq!(attempt, 1);
    assert_eq!(common::run_enqueued(&state).await, 1);
    assert_eq!(
        common::processed_status(&pool, pending).await.as_deref(),
        Some("completed")
    );

    assert_eq!(
        send(&state, Method::POST, &api(999_999, "cancel"), false)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn schedule_pause_resume_and_one_chain(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let response = common::create(&state, addr, &format!("http://{addr}/echo?_interval=60")).await;
    let schedule_id = common::header(&response, "irisqo-schedule-id").expect("schedule-id");
    let api = |action: &str| format!("http://{addr}/api/v1/schedules/{schedule_id}/{action}");

    // pause: paused, the pending run is cancelled
    assert_eq!(
        send(&state, Method::POST, &api("pause"), false).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        0
    );
    assert_eq!(
        common::count(
            &pool,
            "SELECT count(*) FROM processed WHERE status = 'cancelled'"
        )
        .await,
        1
    );
    // resume: the next run is scheduled
    assert_eq!(
        send(&state, Method::POST, &api("resume"), false).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM schedule_runs WHERE paused").await,
        0
    );
    // resuming again does not add a run
    send(&state, Method::POST, &api("resume"), false).await;
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );

    // run it: the next run is cloned; then retrying the old run does not clone again
    common::enqueue_all_scheduled(&state).await;
    common::run_enqueued(&state).await;
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1
    );
    let old: i64 = sqlx::query_scalar("SELECT id FROM processed WHERE status = 'completed'")
        .fetch_one(&pool)
        .await?;
    let retry = format!("http://{addr}/api/v1/jobs/{old}/retry");
    assert_eq!(
        send(&state, Method::POST, &retry, false).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(common::run_enqueued(&state).await, 1);
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM scheduled").await,
        1,
        "one chain only"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn ui_pages_and_actions(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ui = |path: &str| format!("http://{addr}{path}");
    let pending = job_id(&state, addr, &format!("http://{addr}/echo?_delay=600")).await;
    let response = common::create(&state, addr, &format!("http://{addr}/echo?_interval=60")).await;
    let schedule_id = common::header(&response, "irisqo-schedule-id").expect("schedule-id");

    let (status, _, html) = send(&state, Method::GET, &ui("/ui/jobs"), false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&format!("id=\"job-{pending}\"")));
    assert!(html.contains("hx-trigger=\"every 2s\"") && html.contains("hx-swap=\"outerMorph\""));
    let (_, _, html) = send(&state, Method::GET, &ui("/ui/jobs?live=0"), false).await;
    assert!(!html.contains("hx-trigger=\"every 2s\""), "paused");
    let (_, _, html) = send(&state, Method::GET, &ui("/ui/jobs?status=scheduled"), true).await;
    // the list polls its own page and selects itself
    assert!(
        html.contains("hx-get=\"/ui/jobs?status=scheduled\" hx-select=\"#jobs-live\""),
        "{html}"
    );

    let (status, _, html) = send(
        &state,
        Method::GET,
        &ui(&format!("/ui/jobs/{pending}")),
        false,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Cancel") && !html.contains("Retry now"));
    assert_eq!(
        send(&state, Method::GET, &ui("/ui/jobs/999999"), false)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, _, html) = send(
        &state,
        Method::GET,
        &ui(&format!("/ui/jobs/{pending}/history")),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("status scheduled"));

    // htmx gets the page partial with a notice, a plain form a redirect
    let (status, _, html) = send(
        &state,
        Method::POST,
        &ui(&format!("/ui/jobs/{pending}/cancel")),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.starts_with("<div id=\"job\"")
            && html.contains("Cancelled.")
            && html.contains("Retry now")
    );
    // never started, no duration; then the one of the last attempt
    let duration = |html: &str| -> String {
        let (_, dd) = html.split_once("<dt>Duration</dt><dd").expect("a duration");
        let (value, _) = dd.split_once("</dd>").expect("its end");
        value.rsplit('>').next().unwrap_or_default().to_owned()
    };
    assert_eq!(duration(&html), "-");
    sqlx::query("UPDATE processed SET started_at = at - interval '2500 ms' WHERE id = $1")
        .bind(pending)
        .execute(&pool)
        .await?;
    let job_page = ui(&format!("/ui/jobs/{pending}"));
    let (_, _, html) = send(&state, Method::GET, &job_page, false).await;
    assert_eq!(duration(&html), "2.5 s");
    let (status, headers, _) = send(
        &state,
        Method::POST,
        &ui(&format!("/ui/jobs/{pending}/retry")),
        false,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get("location").map(|v| v.as_bytes()),
        Some(format!("/ui/jobs/{pending}").as_bytes())
    );
    let (status, _, html) = send(
        &state,
        Method::POST,
        &ui(&format!("/ui/jobs/{pending}/retry")),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "already enqueued again");
    assert!(html.contains("Not possible any more"));
    let (status, headers, _) = send(
        &state,
        Method::DELETE,
        &ui(&format!("/ui/jobs/{pending}")),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get("hx-redirect").map(|v| v.as_bytes()),
        Some(&b"/ui/jobs"[..])
    );
    assert_eq!(
        common::count(
            &pool,
            "SELECT count(*) FROM jobs WHERE id IN (SELECT id FROM enqueued)"
        )
        .await,
        0
    );

    let (_, _, html) = send(&state, Method::GET, &ui("/ui/schedules"), false).await;
    assert!(html.contains(&schedule_id) && html.contains("every 1 min"));
    let (status, _, html) = send(
        &state,
        Method::POST,
        &ui(&format!("/ui/schedules/{schedule_id}/pause")),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
    let (_, _, html) = send(&state, Method::GET, &ui("/ui/schedules"), false).await;
    assert!(html.contains("Resume"));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn instances_page_shows_heartbeats_and_work(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    irisqo::features::instances::live(&pool, &state.instance_id, &["ui", "worker"]).await?;
    sqlx::query(
        "INSERT INTO instances(instance_id, roles, version, seen_at, stopped_at) VALUES
            ('quiet-host:01jc0000000000000000000000', '{worker}', '1', now() - interval '1 minute', NULL),
            ('old-host:01jb0000000000000000000000', '{worker}', '1', now() - interval '2 hours', now() - interval '2 hours')",
    )
    .execute(&pool)
    .await?;
    let ids = common::insert_enqueued(&pool, 2).await;
    sqlx::query("WITH a AS (DELETE FROM enqueued WHERE id = ANY($2) RETURNING id, attempt) INSERT INTO claimed(id, attempt, instance_id, until) SELECT id, attempt, $1, now() + interval '30 seconds' FROM a")
        .bind(&state.instance_id)
        .bind(&ids)
        .execute(&pool)
        .await?;

    // this one: 3 completed and a failed; the quiet one: a completed, and another before the 24 hours
    let ids = common::insert_enqueued(&pool, 6).await;
    let (this, quiet) = (
        state.instance_id.as_str(),
        "quiet-host:01jc0000000000000000000000",
    );
    sqlx::query(
        "WITH v AS (
            SELECT * FROM unnest($1::bigint[], $2::text[], $3::text[], $4::int[]) AS v(id, instance_id, status, hours)
        ), d AS (DELETE FROM enqueued WHERE id = ANY($1))
        INSERT INTO processed (id, attempt, instance_id, status, at)
        SELECT id, 0, instance_id, status, now() - hours * interval '1 hour' FROM v",
    )
    .bind(&ids)
    .bind([this, this, this, this, quiet, quiet])
    .bind(["completed", "completed", "completed", "failed", "completed", "completed"])
    .bind([0, 1, 23, 1, 1, 25])
    .execute(&pool)
    .await?;

    let (status, _, html) = send(
        &state,
        Method::GET,
        &format!("http://{addr}/ui/instances"),
        false,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<a href=\"/ui/instances\" aria-current=\"page\">"));
    let (host, _) = state.instance_id.rsplit_once(':').expect("host:ulid");
    assert!(html.contains(host) && html.contains("quiet-host"));
    assert!(!html.contains("old-host"), "Live hides the stopped ones");
    assert!(html.contains("this server"));
    assert!(html.contains(&format!(
        "<td class=\"mono\">{}</td>",
        env!("CARGO_PKG_VERSION")
    )));
    assert!(html.contains("<small class=\"tag\">worker</small>"));
    assert!(html.contains("<span class=\"status running\"><span>Live</span>"));
    assert!(html.contains("<span class=\"status stale\"><span>No heartbeat</span>"));
    assert!(!html.contains("<span class=\"status stopped\">"));
    assert!(
        html.contains("<td class=\"num mono\">2</td>"),
        "jobs it holds"
    );
    let results = |host: &str| -> String {
        let row = html.split("<tr>").find(|row| row.contains(host));
        let cell = row.and_then(|row| row.rsplit("<td class=\"num mono\">").next());
        cell.and_then(|cell| cell.split("</td>").next())
            .expect("the last cell of its row")
            .to_owned()
    };
    assert_eq!(
        results(this),
        "3 <span class=\"failed-count\">· 1 failed</span>"
    );
    assert_eq!(results(quiet), "1", "of 24 hours only");

    let (status, _, html) = send(
        &state,
        Method::GET,
        &format!("http://{addr}/ui/instances"),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("hx-select=\"#instances\" hx-trigger=\"every 5s\""),
        "{html}"
    );

    let (_, _, html) = send(
        &state,
        Method::GET,
        &format!("http://{addr}/ui/instances?show=all"),
        false,
    )
    .await;
    assert!(html.contains("old-host"));
    assert!(html.contains("<span class=\"status stopped\"><span>Stopped</span>"));

    // not counted: the list is still there
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    sqlx::query("ALTER TABLE processed RENAME TO gone")
        .execute(&pool)
        .await?;
    let uri = format!("http://{addr}/ui/instances");
    let (status, _, html) = send(&state, Method::GET, &uri, false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("quiet-host") && html.contains("Not counted in time"));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn a_list_links_a_page_that_has_rows_and_says_when_there_are_no_more(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let get = async |path: &str| {
        let uri = format!("http://{addr}{path}");
        let (status, _, html) = send(&state, Method::GET, &uri, false).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        html
    };
    let ids = common::insert_enqueued(&pool, 50).await;
    sqlx::query(
        "INSERT INTO instances(instance_id, roles, version, started_at)
         SELECT 'host-' || n, '{worker}', '1', now() - n * interval '1 minute'
         FROM generate_series(1, 50) AS n",
    )
    .execute(&pool)
    .await?;
    for path in ["/ui/jobs", "/ui/instances"] {
        let html = get(path).await;
        assert!(!html.contains(">Older<"), "50 rows, one page: {html}");
    }
    let oldest = ids.iter().min().expect("a job");
    let jobs = format!("/ui/jobs?cursor={oldest}");
    for (path, text) in [
        (jobs.as_str(), "No older jobs."),
        ("/ui/instances?cursor=0,host-50", "No older instances."),
        ("/ui/flows?cursor=q", "No more flows."),
    ] {
        let html = get(path).await;
        assert!(html.contains(text), "{path}: {html}");
    }
    common::insert_enqueued(&pool, 1).await;
    sqlx::query(
        "INSERT INTO instances(instance_id, roles, version) VALUES ('new', '{worker}', '1')",
    )
    .execute(&pool)
    .await?;
    for (path, row) in [
        ("/ui/jobs", "<details id=\"job-"),
        ("/ui/instances", "<strong>"),
    ] {
        let html = get(path).await;
        assert!(html.contains(">Older<"), "51 rows: {html}");
        assert_eq!(html.matches(row).count(), 50, "{path}");
    }

    // a NUL, which a text of Postgres cannot hold, is dropped
    for path in [
        "/ui/jobs?q=abc%00",
        "/ui/schedules?q=a%00&cursor=s%00",
        "/ui/flows?cursor=q%00",
        "/ui/instances?cursor=1,host-1%00",
    ] {
        get(path).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn instances_are_listed_page_by_page(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    sqlx::query(
        "INSERT INTO instances(instance_id, roles, version, started_at)
         SELECT 'host-' || lpad(n::text, 3, '0') || ':01jc0000000000000000000000', '{worker}', '1',
                now() - n * interval '1 minute'
         FROM generate_series(1, 120) AS n",
    )
    .execute(&pool)
    .await?;

    let get = |path: String| {
        let state = state.clone();
        async move {
            send(&state, Method::GET, &format!("http://{addr}{path}"), false)
                .await
                .2
        }
    };
    let first = get("/ui/instances?show=live".into()).await;
    assert_eq!(first.matches("<td title=\"host-").count(), 50);
    assert!(
        first.contains("host-001:") && !first.contains("host-051:"),
        "newest first"
    );
    assert!(!first.contains(">Newest</a>"));
    // the link to the next page carries the last instance of this one
    let older = first
        .split("<a href=\"")
        .map(|part| part.split('"').next().unwrap_or_default())
        .find(|href| href.contains("cursor="))
        .expect("older link")
        .replace("&amp;", "&")
        .replace("&#38;", "&");

    let second = get(older).await;
    assert_eq!(second.matches("<td title=\"host-").count(), 50);
    assert!(second.contains("host-051:") && second.contains("host-100:"));
    assert!(second.contains(">Newest</a>"));
    assert!(second.contains("hx-get=\"/ui/instances?show=live&#38;cursor="));

    let all = get("/ui/instances?show=all".into()).await;
    assert!(all.contains("aria-current=\"page\">All</a>"));
    Ok(())
}

/// The live switch sits in the header of every page that refreshes itself; `?live=0` pauses
/// the polling and the header offers to resume it.
#[sqlx::test(migrations = "./sql/migrations")]
async fn every_page_has_a_live_switch_in_the_header(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ui = |path: &str| format!("http://{addr}{path}");
    let job = job_id(&state, addr, &format!("http://{addr}/echo?_delay=600")).await;
    let job_path = format!("/ui/jobs/{job}");

    // page and the poll it carries (then paused)
    let pages: [(&str, &str); 4] = [
        ("/ui/jobs", "every 2s"),
        ("/ui/schedules", "every 2s"),
        ("/ui/flows", "every 2s"),
        ("/ui/instances", "every 5s"),
    ];
    for (path, every) in pages {
        let (status, _, html) = send(&state, Method::GET, &ui(path), false).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(html.contains("<span class=\"live\">"), "{path}: live badge");
        assert!(html.contains("aria-label=\"Pause updates\""), "{path}");
        assert!(html.contains(&format!("hx-trigger=\"{every}\"")), "{path}");

        let (_, _, html) = send(&state, Method::GET, &ui(&format!("{path}?live=0")), false).await;
        assert!(
            html.contains("<span class=\"live paused\">"),
            "{path}: paused"
        );
        assert!(html.contains("aria-label=\"Resume updates\""), "{path}");
        assert!(!html.contains("hx-trigger=\"every"), "{path}: no polling");
    }

    // the filters and the pager of the jobs swap the page in place (htmx boost), and the badge
    // of the header comes along, as its links carry the filters
    let (_, _, html) = send(&state, Method::GET, &ui("/ui/jobs"), false).await;
    assert!(html.contains("<li id=\"header-live\">"));
    assert_eq!(
        html.matches("hx-boost:inherited=\"true\"").count(),
        3,
        "Select, the filters and the pager"
    );
    assert!(html.contains("hx-select-oob:inherited=\"#header-live\""));

    // the same for the filters of the flows and of the instances
    for path in ["/ui/flows", "/ui/instances"] {
        let (_, _, html) = send(&state, Method::GET, &ui(path), false).await;
        assert!(html.contains("<li id=\"header-live\">"), "{path}");
        assert!(html.contains("hx-boost:inherited=\"true\""), "{path}");
        assert!(
            html.contains("hx-select-oob:inherited=\"#header-live\""),
            "{path}"
        );
    }

    // the table of the schedules polls its own page
    let (status, _, html) = send(&state, Method::GET, &ui("/ui/schedules"), true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("hx-get=\"/ui/schedules\" hx-trigger=\"every 2s\"")
            && html.contains("hx-select:inherited=\"#schedules\"")
    );

    // a job page does not refresh itself: a button does
    let (_, _, html) = send(&state, Method::GET, &ui(&job_path), false).await;
    assert!(!html.contains("class=\"live") && !html.contains("hx-trigger=\"every"));
    let live = format!("hx-get=\"{job_path}/live\"");
    assert!(html.contains(&live), "the Refresh button");
    let (status, _, html) = send(&state, Method::GET, &ui(&format!("{job_path}/live")), true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.starts_with("<div id=\"job\"") && html.contains(&live));

    // the forms have no switch; the settings page exists
    for path in ["/ui/jobs/new", "/ui/flows/new", "/ui/settings"] {
        let (status, _, html) = send(&state, Method::GET, &ui(path), false).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!html.contains("class=\"live"), "{path}: no live switch");
    }
    let (_, _, html) = send(&state, Method::GET, &ui("/ui/settings"), false).await;
    assert!(html.contains("<h1>Settings</h1>"));
    // the options, read-only, and the database without its credentials
    assert!(html.contains("<strong>8102</strong>") && html.contains("readonly"));
    assert!(
        html.contains("unused / unused"),
        "the host and the name of the database"
    );
    assert!(!html.contains("postgres://"), "the URL itself is not shown");

    // a deleted job: its Refresh opens the whole Not found page
    send(&state, Method::DELETE, &ui(&job_path), true).await;
    let (_, headers, _) = send(&state, Method::GET, &ui(&format!("{job_path}/live")), true).await;
    assert_eq!(
        headers.get("hx-redirect").and_then(|v| v.to_str().ok()),
        Some(job_path.as_str())
    );
    Ok(())
}

/// Where an htmx post from the page at `current` goes back to, as a row button sends it.
async fn post_from(state: &irisqo::AppState, uri: &str, current: &str) -> String {
    let headers = [("hx-request", "true"), ("hx-current-url", current)];
    let response = common::send(state, Method::POST, uri, &headers, "").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{uri}");
    common::header(&response, "location").expect("location")
}

/// A row action goes back to its page as that page was: paused, filtered, paged; never off the UI.
#[sqlx::test(migrations = "./sql/migrations")]
async fn row_actions_go_back_to_the_page_as_it_was(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ui = |path: &str| format!("http://{addr}{path}");
    let response = common::create(&state, addr, &format!("http://{addr}/echo?_interval=60")).await;
    let schedule = common::header(&response, "irisqo-schedule-id").expect("schedule-id");
    let pause = ui(&format!("/ui/schedules/{schedule}/pause"));
    let resume = ui(&format!("/ui/schedules/{schedule}/resume"));

    let back = post_from(&state, &pause, &ui("/ui/schedules?live=0")).await;
    assert_eq!(back, "/ui/schedules?live=0");
    let back = post_from(&state, &resume, &ui("/ui/schedules")).await;
    assert_eq!(back, "/ui/schedules");
    let back = post_from(&state, &pause, "http://evil.example//evil.example/ui/").await;
    assert_eq!(back, "/ui/schedules", "a path of another host");
    let back = post_from(&state, &resume, "http://evil.example/login").await;
    assert_eq!(back, "/ui/schedules", "a page outside the UI");

    let (status, _, _) = crate::ui::send(
        &state,
        Method::POST,
        &ui("/ui/flows"),
        false,
        "flow_key=reports&concurrency=4",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let back = post_from(
        &state,
        &ui("/ui/flows/reports/pause"),
        &ui("/ui/flows?show=paused&live=0"),
    )
    .await;
    assert_eq!(back, "/ui/flows?show=paused&live=0");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn the_ui_clones_a_job_with_its_callback_and_its_hidden_values_only_for_their_origin_never_showing_them(
    pool: PgPool,
) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ui = |path: &str| format!("http://{addr}{path}");
    let get = async |path: &str| {
        let response = common::request(&state, Method::GET, &ui(path)).await;
        (response.status(), common::text(response).await)
    };
    let post = async |form: String| {
        let response = common::send(&state, Method::POST, &ui("/ui/jobs"), &[], &form).await;
        (response.status(), common::text(response).await)
    };
    let json = format!(
        r#"{{"method":"PUT","url":"http://{addr}/echo","headers":{{"authorization":"Bearer s"}},
            "body":"hello","callback":{{"url":"http://{addr}/echo"}},"delay":3600}}"#
    );
    let response = common::send(
        &state,
        Method::POST,
        &ui("/api/v1/jobs"),
        &[("content-type", "application/json")],
        &json,
    )
    .await;
    let source: i64 = common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("job id");

    let (status, page) = get(&format!("/ui/jobs/{source}/clone")).await;
    assert_eq!(status, StatusCode::OK);
    for text in [
        format!("Clone job {source}"),
        format!(r#"name="clone_of" value="{source}""#),
        "••••".to_owned(),
        "\nhello</textarea>".to_owned(),
    ] {
        assert!(page.contains(&text), "{text}: {page}");
    }
    assert!(!page.contains("Bearer s"), "{page}");
    let (_, page) = get(&format!("/ui/jobs/{source}")).await;
    assert!(
        page.contains(&format!("href=\"/ui/jobs/{source}/clone\"")),
        "{page}"
    );

    let form = |url: &str, when: &str| {
        format!(
            "method=PUT&url={url}&content_type=&body=hello&{when}&repeat=once&retry=none&clone_of={source}&header_name=authorization&header_value=%E2%80%A2%E2%80%A2%E2%80%A2%E2%80%A2"
        )
    };
    let here = format!("http%3A%2F%2F{addr}%2Fecho");
    let (status, html) = post(form(&here, "when=delay&delay=x")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        html.contains("••••") && !html.contains("Bearer s"),
        "a rejected form shows the value hidden: {html}"
    );
    let (status, html) = post(form("http%3A%2F%2Fexample.com%2Fecho", "when=now")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("enter them again"), "{html}");

    let (_, html) = post(form(&here, "when=now")).await;
    assert!(html.contains("queued"), "{html}");
    let (clone, parent, same): (i64, Option<i64>, bool) = sqlx::query_as(
        "SELECT c.id, c.parent_id, c.headers = s.headers AND c.meta->'callback' = s.meta->'callback'
        FROM jobs c, jobs s WHERE s.id = $1 AND c.id <> s.id",
    )
    .bind(source)
    .fetch_one(&pool)
    .await?;
    assert_eq!(parent, None, "a clone is a new job, not a child");
    assert!(same, "the hidden value and the callback are kept");
    let (_, page) = get(&format!("/ui/jobs/{clone}")).await;
    assert!(!page.contains("<dt>Callback of</dt>"), "{page}");

    let (status, _) = get("/ui/jobs/999999/clone").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

/// A page of `GET /api/v1/jobs`: its jobs and the `before` of the next one.
async fn api_page(
    state: &irisqo::AppState,
    addr: std::net::SocketAddr,
    query: &str,
) -> (Vec<serde_json::Value>, Option<i64>) {
    let uri = format!("http://{addr}/api/v1/jobs?{query}");
    let (status, _, text) = send(state, Method::GET, &uri, false).await;
    assert_eq!(status, StatusCode::OK, "{query}: {text}");
    let page: serde_json::Value = serde_json::from_str(&text).expect("json");
    let jobs = page["data"].as_array().expect("data").clone();
    (jobs, page["next_cursor"].as_i64())
}

fn ids(jobs: &[serde_json::Value]) -> Vec<i64> {
    jobs.iter().map(|j| j["id"].as_i64().expect("id")).collect()
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn api_list_gives_same_jobs_as_ui(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    job_id(&state, addr, &format!("{echo}?_key=order-7731")).await;
    job_id(
        &state,
        addr,
        &format!("{echo}?status=404&_callback_url={echo}"),
    )
    .await;
    job_id(
        &state,
        addr,
        &format!("{echo}?status=503&_retry=3|fixed|60"),
    )
    .await;
    common::run_enqueued(&state).await;
    job_id(&state, addr, &format!("{echo}?_delay=600")).await;
    job_id(&state, addr, &format!("{echo}?_interval=600&_key=nightly")).await;

    let mut found = 0;
    for status in StatusFilter::ALL {
        for source in SourceFilter::ALL {
            for (q, search) in [
                ("", ""),
                ("order-7731", "&key=order-7731"),
                ("status%3D", "&url=status%3D"),
            ] {
                let filter = format!("status={}&source={}", status.as_str(), source.as_str());
                let (jobs, next) = api_page(&state, addr, &format!("{filter}{search}")).await;
                assert_eq!(next, None);
                let uri = format!("http://{addr}/ui/jobs?{filter}&q={q}");
                let (_, _, html) = send(&state, Method::GET, &uri, false).await;
                // not the link of a callback to its job
                let html = html.replace("Callback of </span><a href=\"/ui/jobs/", "");
                let mut shown: Vec<i64> = html
                    .split("href=\"/ui/jobs/")
                    .skip(1)
                    .filter_map(|rest| rest.split('"').next()?.parse().ok())
                    .collect();
                shown.dedup();
                assert_eq!(ids(&jobs), shown, "{filter} {search}");
                found += shown.len();
            }
        }
    }
    assert!(found > 0);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn api_list_shows_state_and_next_page(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let done = job_id(&state, addr, &format!("{echo}?rare=partner")).await;
    common::run_enqueued(&state).await;
    let scheduled = job_id(&state, addr, &format!("{echo}?_delay=600")).await;
    let enqueued = job_id(&state, addr, &format!("{echo}?n=1")).await;

    sqlx::query("UPDATE jobs SET body = 'hi'")
        .execute(&pool)
        .await?;

    let (first, next) = api_page(&state, addr, "limit=2").await;
    assert_eq!(ids(&first), [enqueued, scheduled]);
    assert_eq!(next, Some(scheduled));
    let (last, next) = api_page(&state, addr, &format!("limit=2&cursor={scheduled}")).await;
    assert_eq!(ids(&last), [done]);
    assert_eq!(next, None);

    for (job, status) in [
        (&first[0], "enqueued"),
        (&first[1], "scheduled"),
        (&last[0], "completed"),
    ] {
        assert_eq!(job["status"], status);
        assert_eq!(job["attempt"], 0);
        assert!(job["status_at"].is_string(), "{job}");
        assert!(job.get("body").is_none(), "{job}");
        // the job itself is the same, and has its body
        let uri = format!("http://{addr}/api/v1/jobs/{}", job["id"]);
        let (_, _, text) = send(&state, Method::GET, &uri, false).await;
        let mut one: serde_json::Value = serde_json::from_str(&text)?;
        assert!(one.as_object_mut().expect("job").remove("body").is_some());
        assert_eq!(&one, job);
    }

    // a search with nothing in its window is not the last page
    sqlx::query("SELECT setval(pg_get_serial_sequence('jobs', 'id'), $1)")
        .bind(done + jobview::SEARCH_WINDOW * 3 / 2)
        .execute(&pool)
        .await?;
    job_id(&state, addr, &format!("{echo}?n=2")).await;
    let (none, next) = api_page(&state, addr, "url=rare%3Dpartner").await;
    assert!(none.is_empty());
    let before = next.expect("a next page");
    let (found, next) =
        api_page(&state, addr, &format!("url=rare%3Dpartner&cursor={before}")).await;
    assert_eq!(ids(&found), [done]);
    assert_eq!(next, None);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn search_by_key_finds_job_older_than_window(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let old = job_id(&state, addr, &format!("{echo}?_key=order-7731")).await;
    common::run_enqueued(&state).await;
    sqlx::query("SELECT setval(pg_get_serial_sequence('jobs', 'id'), $1)")
        .bind(old + jobview::SEARCH_WINDOW * 3 / 2)
        .execute(&pool)
        .await?;
    job_id(&state, addr, &format!("{echo}?about=order-7731")).await;

    for filter in ["", "&status=completed"] {
        let (jobs, next) = api_page(&state, addr, &format!("key=order-7731{filter}")).await;
        assert_eq!((ids(&jobs), next), (vec![old], None), "{filter}");
    }
    // the filters apply to the job of the key: no search by URL instead
    let (jobs, _) = api_page(&state, addr, "key=order-7731&status=active").await;
    assert!(jobs.is_empty(), "{jobs:?}");
    // both filters apply
    for (url, expected) in [("echo", vec![old]), ("about", vec![])] {
        let (jobs, next) = api_page(&state, addr, &format!("key=order-7731&url={url}")).await;
        assert_eq!((ids(&jobs), next), (expected, None), "{url}");
    }
    let (jobs, _) = api_page(&state, addr, "key=order").await;
    assert!(jobs.is_empty(), "a part of a key: {jobs:?}");
    // the one field of the UI finds it too
    let q = JobQuery {
        search: Some("order-7731".to_owned()),
        ..query(StatusFilter::All)
    };
    assert_eq!(statuses(&pool, &q).await, [(old, JobStatus::Completed)]);
    Ok(())
}

/// Postgres keeps one plan for all the values of a statement that is repeated.
#[sqlx::test(migrations = "./sql/migrations")]
async fn search_by_key_id_or_schedule_reads_index_under_generic_plan(
    pool: PgPool,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"WITH s AS (INSERT INTO schedules(schedule_id, rule, meta) VALUES ('nightly', '60', '{}'))
           INSERT INTO jobs(meta, key, schedule_id)
           SELECT '{"sink":"noop"}'::jsonb, 'k' || n, CASE WHEN n = 7 THEN 'nightly' END
           FROM generate_series(1, 5000) AS n"#,
    )
    .execute(&pool)
    .await?;
    sqlx::query("ANALYZE jobs").execute(&pool).await?;
    let search = |text: &str| JobQuery {
        search: Some(text.to_owned()),
        ..query(StatusFilter::All)
    };
    let runs = JobQuery {
        schedule_id: Some("nightly".to_owned()),
        ..query(StatusFilter::All)
    };
    for (q, index_cond) in [
        (search("k7"), "(id = ANY ("),
        (search("7"), "(id = ANY ("),
        (runs, "(ROW(schedule_id, id) < ROW("),
    ] {
        // one connection: it holds the statement to explain
        let options = pool.connect_options().as_ref().clone();
        let one = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.options([("plan_cache_mode", "force_generic_plan")]))
            .await?;
        assert_eq!(page(&one, &q).await.jobs.len(), 1, "{q:?}");
        let name: String = sqlx::query_scalar(
            "SELECT name FROM pg_prepared_statements WHERE statement LIKE '%SELECT j.id, %ORDER BY j.%id DESC%' AND statement NOT LIKE '%prepared%'",
        )
        .fetch_one(&one)
        .await?;
        let explain = format!("EXPLAIN EXECUTE {name}(null, null, null, null, null, null, null)");
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(explain))
            .persistent(false)
            .fetch_all(&one)
            .await?;
        one.close().await;
        let is_looked_up = plan
            .iter()
            .any(|line| line.contains("Index Cond: ") && line.contains(index_cond));
        assert!(is_looked_up, "{q:?}: {}", plan.join("\n"));
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn api_lists_refuse_wrong_values(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let paged = [
        "jobs/1/history",
        "schedules",
        "flows",
        "undeclared-flows",
        "instances",
    ];
    let mut wrong: Vec<(String, &str)> = vec![
        ("jobs?status=broken".into(), "status"),
        ("jobs?source=broken".into(), "source"),
        ("jobs?url=a%00b".into(), "url"),
        ("jobs?url=".into(), "url"),
        ("jobs?key=a%20b".into(), "key"),
        ("jobs?parent_id=0".into(), "parent_id"),
        ("jobs?schedule_id=".into(), "schedule_id"),
        ("jobs?cursor=x".into(), "cursor"),
        ("jobs?cursor=-9223372036854775808".into(), "cursor"),
        ("jobs?url=none&cursor=0".into(), "cursor"),
        ("jobs?x=1&x=2&limit=1&limit=2".into(), "limit"),
        ("batches?cursor=0".into(), "cursor"),
        ("batches/1/jobs?cursor=0".into(), "cursor"),
        ("jobs?parent_id=x".into(), "parent_id"),
        ("jobs?limit=1001".into(), "limit"),
        ("jobs/x".into(), "id"),
        ("batches?state=broken".into(), "state"),
        ("batches?key=a%00b".into(), "key"),
        ("batches?limit=101".into(), "limit"),
        ("batches/1/jobs?status=broken".into(), "status"),
        ("batches/1/jobs?limit=0".into(), "limit"),
    ];
    for list in paged {
        wrong.push((format!("{list}?limit=-1"), "limit"));
        wrong.push((format!("{list}?limit=1001"), "limit"));
        wrong.push((format!("{list}?cursor="), "cursor"));
    }
    for (path, parameter) in wrong {
        let uri = format!("http://{addr}/api/v1/{path}");
        let (status, headers, text) = send(&state, Method::GET, &uri, false).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {text}");
        assert_eq!(
            headers["content-type"], "application/problem+json",
            "{path}"
        );
        let problem: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(
            problem["errors"][0]["parameter"], parameter,
            "{path}: {text}"
        );
    }
    // every wrong one is named at once
    let uri = format!("http://{addr}/api/v1/jobs?status=broken&limit=0&cursor=x");
    let (_, _, text) = send(&state, Method::GET, &uri, false).await;
    let problem: serde_json::Value = serde_json::from_str(&text)?;
    let named: Vec<_> = problem["errors"]
        .as_array()
        .expect("errors")
        .iter()
        .map(|error| error["parameter"].as_str().expect("parameter"))
        .collect();
    assert_eq!(named, ["status", "cursor", "limit"], "{text}");
    // a parameter that is not known is ignored
    for list in ["jobs", "batches"].into_iter().chain(paged) {
        let uri = format!("http://{addr}/api/v1/{list}?stauts=failed");
        let (status, _, text) = send(&state, Method::GET, &uri, false).await;
        assert_eq!(status, StatusCode::OK, "{list}: {text}");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn list_past_deadline_asks_to_narrow_it(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let mut lock = pool.begin().await?;
    sqlx::query("LOCK TABLE jobs").execute(&mut *lock).await?;
    let get = |path: &str| {
        let (state, uri) = (&state, format!("http://{addr}{path}"));
        async move { send(state, Method::GET, &uri, false).await }
    };
    let (url, source, schedule) = tokio::join!(
        get("/api/v1/jobs?url=partner"),
        get("/api/v1/jobs?source=direct&status=completed"),
        get("/api/v1/jobs?schedule_id=nightly"),
    );
    for (answer, parameter) in [(url, "url"), (source, "source"), (schedule, "schedule_id")] {
        let (status, _, text) = answer;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{parameter}: {text}");
        let problem: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(problem["errors"][0]["parameter"], parameter, "{text}");
    }
    let uri = format!("http://{addr}/ui/jobs?status=all&q=none&cursor=-9223372036854775808");
    drop(lock);
    let (status, _, _) = send(&state, Method::GET, &uri, false).await;
    assert_eq!(status, StatusCode::OK, "a cursor before every job");
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn api_lists_page_by_cursor(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let api = |method: Method, path: String, body: &'static str| {
        let (state, uri) = (&state, format!("http://{addr}/api/v1/{path}"));
        async move { crate::ui::send(state, method, &uri, false, body).await }
    };
    // first: the run would take the jobs of the flows too
    let job = job_id(&state, addr, &format!("http://{addr}/echo")).await;
    common::run_enqueued(&state).await;
    for name in ["a", "b", "c"] {
        let body = r#"{"url":"noop://x","interval":600}"#;
        api(Method::PUT, format!("schedules/{name}"), body).await;
        api(Method::PUT, format!("flows/{name}"), "").await;
        common::insert_in_flow(&pool, &format!("u{name}"), 1).await;
    }
    sqlx::query(
        "INSERT INTO instances(instance_id, roles, version) SELECT 'i' || n, '{api}', '1' FROM generate_series(1, 3) AS n",
    )
    .execute(&pool)
    .await?;

    for (list, key) in [
        ("schedules".to_owned(), "schedule_id"),
        ("flows".to_owned(), "flow_id"),
        ("undeclared-flows".to_owned(), "flow_id"),
        ("instances".to_owned(), "instance_id"),
        (format!("jobs/{job}/history"), "kind"),
    ] {
        let get = |query: String| {
            let path = format!("{list}?{query}");
            let api = &api;
            async move {
                let (status, _, text) = api(Method::GET, path.clone(), "").await;
                assert_eq!(status, StatusCode::OK, "{path}: {text}");
                serde_json::from_str::<serde_json::Value>(&text).expect("json")
            }
        };
        let all = get(String::new()).await;
        assert!(
            all["data"].as_array().is_some_and(|rows| rows.len() >= 3),
            "{list}: {all}"
        );
        assert_eq!(all["next_cursor"], serde_json::Value::Null, "{list}");
        let (mut walked, mut cursor) = (Vec::new(), None);
        loop {
            let query = cursor
                .as_ref()
                .map_or_else(String::new, |c: &serde_json::Value| {
                    format!(
                        "&cursor={}",
                        c.as_str().map_or_else(|| c.to_string(), str::to_owned)
                    )
                });
            let page = get(format!("limit=1{query}")).await;
            assert_eq!(page["cursor"], cursor.clone().unwrap_or_default(), "{list}");
            walked.extend(
                page["data"]
                    .as_array()
                    .expect("data")
                    .iter()
                    .map(|row| row[key].clone()),
            );
            match page["next_cursor"].clone() {
                serde_json::Value::Null => break,
                next => cursor = Some(next),
            }
        }
        let every: Vec<_> = all["data"]
            .as_array()
            .expect("data")
            .iter()
            .map(|row| row[key].clone())
            .collect();
        assert_eq!(walked, every, "{list}");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn api_actions_explain_refusal(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let done = job_id(&state, addr, &format!("http://{addr}/echo")).await;
    common::run_enqueued(&state).await;
    let pending = job_id(&state, addr, &format!("http://{addr}/echo?_delay=600")).await;
    for (method, path, expected, detail) in [
        (
            Method::POST,
            format!("jobs/{done}/cancel"),
            StatusCode::CONFLICT,
            "already processed",
        ),
        (
            Method::POST,
            format!("jobs/{pending}/retry"),
            StatusCode::CONFLICT,
            "still pending",
        ),
        (
            Method::POST,
            "jobs/999/cancel".into(),
            StatusCode::NOT_FOUND,
            "Job 999",
        ),
        (
            Method::POST,
            "flows/none/pause".into(),
            StatusCode::NOT_FOUND,
            "Flow none",
        ),
        (
            Method::POST,
            "schedules/none/resume".into(),
            StatusCode::NOT_FOUND,
            "Schedule none",
        ),
    ] {
        let uri = format!("http://{addr}/api/v1/{path}");
        let (status, headers, text) = send(&state, method, &uri, false).await;
        assert_eq!(status, expected, "{path}: {text}");
        assert_eq!(
            headers["content-type"], "application/problem+json",
            "{path}"
        );
        assert!(text.contains(detail), "{path}: {text}");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn api_delete_of_missing_answers_no_content(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    for path in ["jobs/999", "flows/none", "schedules/none"] {
        let uri = format!("http://{addr}/api/v1/{path}");
        let (status, _, text) = send(&state, Method::DELETE, &uri, false).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{path}: {text}");
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn api_lists_echo_cursor(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let batch: i64 =
        sqlx::query_scalar("INSERT INTO batches(meta, total) VALUES ('{}', 3) RETURNING id")
            .fetch_one(&pool)
            .await?;
    let oldest: Vec<i64> = sqlx::query_scalar(
        r#"INSERT INTO jobs(meta, batch_id)
           SELECT '{"sink":"noop"}'::jsonb, $1 FROM generate_series(1, 3) RETURNING id"#,
    )
    .bind(batch)
    .fetch_all(&pool)
    .await?;
    let newest: Vec<i64> = oldest.iter().rev().copied().collect();
    for (path, jobs) in [
        ("jobs".to_owned(), newest),
        (format!("batches/{batch}/jobs"), oldest),
    ] {
        for (query, cursor, next, shown) in [
            ("".to_owned(), None, Some(jobs[1]), &jobs[..2]),
            (
                format!("&cursor={}", jobs[1]),
                Some(jobs[1]),
                None,
                &jobs[2..],
            ),
        ] {
            let uri = format!("http://{addr}/api/v1/{path}?limit=2{query}");
            let (status, _, text) = send(&state, Method::GET, &uri, false).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {text}");
            let page: serde_json::Value = serde_json::from_str(&text)?;
            assert_eq!(page["limit"], 2);
            assert_eq!(page["cursor"], serde_json::json!(cursor), "{uri}");
            assert_eq!(page["next_cursor"], serde_json::json!(next), "{uri}");
            assert_eq!(ids(page["data"].as_array().expect("data")), shown, "{uri}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn job_page_offers_run_now_until_queued(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let id = job_id(&state, addr, &format!("http://{addr}/echo?_delay=600")).await;
    let page = format!("http://{addr}/ui/jobs/{id}");
    let action = format!("hx-post=\"/ui/jobs/{id}/run\"");

    let (_, _, html) = send(&state, Method::GET, &page, false).await;
    assert!(html.contains(&format!("{action}>")), "no confirm: {html}");
    let (status, _, html) = send(&state, Method::POST, &format!("{page}/run"), true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Queued to run now.") && !html.contains(&action));
    let (status, _, _) = send(&state, Method::POST, &format!("{page}/run"), true).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // a run of a schedule takes its slot: asked first
    let run = job_id(&state, addr, &format!("http://{addr}/echo?_interval=60")).await;
    let page = format!("http://{addr}/ui/jobs/{run}");
    let (_, _, html) = send(&state, Method::GET, &page, false).await;
    assert!(html.contains(&format!("hx-confirm=\"Run job {run} now")));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn api_list_by_schedule_shows_its_runs(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let jobs = common::insert_enqueued(&pool, 6).await;
    // jobs of no schedule, of `night` and `nightly2` beside the runs of `nightly`
    sqlx::query(
        "WITH s AS (INSERT INTO schedules (schedule_id, rule, meta)
            VALUES ('night', '60', '{}'), ('nightly', '60', '{}'), ('nightly2', '60', '{}'))
        UPDATE jobs AS j SET schedule_id = v.schedule_id
        FROM unnest($1::bigint[], $2::text[]) AS v(id, schedule_id) WHERE j.id = v.id",
    )
    .bind(&jobs)
    .bind([
        None,
        Some("nightly"),
        Some("night"),
        Some("nightly"),
        Some("nightly2"),
        Some("nightly"),
    ])
    .execute(&pool)
    .await?;
    sqlx::query("WITH d AS (DELETE FROM enqueued WHERE id = $1) INSERT INTO processed (id, attempt, instance_id, status) VALUES ($1, 0, 'i', 'failed')")
        .bind(jobs[3])
        .execute(&pool)
        .await?;
    let get = async |query: &str| {
        let (page, next) = api_page(&state, addr, query).await;
        (ids(&page), next)
    };
    let (first, second, last) = (jobs[1], jobs[3], jobs[5]);
    assert_eq!(
        get("schedule_id=nightly").await,
        (vec![last, second, first], None)
    );
    let page = get("schedule_id=nightly&limit=2").await;
    assert_eq!(page, (vec![last, second], Some(second)));
    let page = get(&format!("schedule_id=nightly&limit=2&cursor={second}")).await;
    assert_eq!(page, (vec![first], None));
    assert_eq!(get("schedule_id=nightly&status=failed").await.0, [second]);
    assert_eq!(
        get("schedule_id=nightly&status=active").await.0,
        [last, first]
    );
    assert!(get("schedule_id=nightly&source=direct").await.0.is_empty());
    assert!(get("schedule_id=none").await.0.is_empty());

    // the runs of a deleted schedule stay, as jobs of none
    let uri = format!("http://{addr}/api/v1/schedules/nightly");
    let (status, _) = common::send_json(&state, Method::DELETE, &uri, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(get("schedule_id=nightly").await.0.is_empty());
    let direct = get("source=direct").await.0;
    assert_eq!(direct, [last, second, first, jobs[0]]);
    Ok(())
}

/// Posts an action on the selected `ids` from the page `query`; the answer is where it goes back to.
async fn post_bulk(state: &irisqo::AppState, uri: &str, query: &str, ids: &[i64]) -> String {
    let mut body = url::form_urlencoded::Serializer::new(String::new());
    body.append_pair("page", query);
    for id in ids {
        body.append_pair("id", &id.to_string());
    }
    let response = common::send(state, Method::POST, uri, &[], &body.finish()).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{uri}");
    common::header(&response, "location").expect("location")
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_action_skips_jobs_in_other_states(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let completed = job_id(&state, addr, &echo).await;
    let failed = job_id(&state, addr, &format!("{echo}?status=404")).await;
    common::run_enqueued(&state).await;
    let processing = job_id(&state, addr, &format!("{echo}?n=1")).await;
    assert_eq!(common::fetch(&state, 10).await.len(), 1);
    let scheduled = job_id(&state, addr, &format!("{echo}?_delay=600")).await;
    let all = [completed, failed, processing, scheduled];
    let bulk = |action: &str| format!("http://{addr}/ui/bulk/{action}");
    let list = "status=all&q=echo&select=1";
    let current =
        async || -> Vec<(i64, JobStatus)> { statuses(&pool, &query(StatusFilter::All)).await };

    // back to the page as it was, with what was done
    let back = post_bulk(&state, &bulk("cancel"), list, &all).await;
    assert_eq!(back, format!("/ui/jobs?{list}&did=cancel&done=1&skipped=3"));
    assert_eq!(
        current().await,
        [
            (scheduled, JobStatus::Cancelled),
            (processing, JobStatus::Processing),
            (failed, JobStatus::Failed),
            (completed, JobStatus::Completed)
        ]
    );
    let (_, _, html) = send(&state, Method::GET, &format!("http://{addr}{back}"), false).await;
    assert!(html.contains("1 job cancelled. 3 skipped.<"), "{html}");
    assert!(!html.contains("&#38;did=") && !html.contains("&amp;did="));

    // a completed job is never sent again
    let back = post_bulk(&state, &bulk("retry"), list, &all).await;
    assert!(back.ends_with("&did=retry&done=2&skipped=2"), "{back}");
    assert_eq!(
        current().await,
        [
            (scheduled, JobStatus::Enqueued),
            (processing, JobStatus::Processing),
            (failed, JobStatus::Enqueued),
            (completed, JobStatus::Completed)
        ]
    );
    let last = common::history(&pool, failed).await.pop();
    assert_eq!(
        last,
        Some(("enqueued".into(), Some("retried by a user".into())))
    );

    // nothing picked, nothing done; no such action; more than a page
    let back = post_bulk(&state, &bulk("retry"), list, &[]).await;
    assert_eq!(back, format!("/ui/jobs?{list}"));
    let (status, _, _) = send(&state, Method::POST, &bulk("delete"), false).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let ids: String = (1..=51).map(|id| format!("id={id}&")).collect();
    let response = common::send(&state, Method::POST, &bulk("retry"), &[], &ids).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_run_queues_retrying_and_scheduled_jobs(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let echo = format!("http://{addr}/echo");
    let retrying = job_id(
        &state,
        addr,
        &format!("{echo}?status=503&_retry=3|fixed|60"),
    )
    .await;
    let failed = job_id(&state, addr, &format!("{echo}?status=404")).await;
    common::run_enqueued(&state).await;
    let scheduled = job_id(&state, addr, &format!("{echo}?_delay=600")).await;
    let in_flow = job_id(&state, addr, &format!("{echo}?_delay=600&_flow_key=q")).await;

    let uri = format!("http://{addr}/ui/bulk/run");
    let ids = [retrying, failed, scheduled, in_flow];
    let back = post_bulk(&state, &uri, "status=retrying&select=1", &ids).await;
    assert!(back.ends_with("&did=run&done=3&skipped=1"), "{back}");
    assert_eq!(
        statuses(&pool, &query(StatusFilter::All)).await,
        [
            (in_flow, JobStatus::Waiting),
            (scheduled, JobStatus::Enqueued),
            (failed, JobStatus::Failed),
            (retrying, JobStatus::Enqueued)
        ]
    );
    // the same attempt goes on, so the retry policy does
    let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM enqueued WHERE id = $1")
        .bind(retrying)
        .fetch_one(&pool)
        .await?;
    assert_eq!(attempt, 1);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_action_skips_locked_job(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let failed = job_id(&state, addr, &format!("http://{addr}/echo?status=404")).await;
    common::run_enqueued(&state).await;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM processed WHERE id = $1 FOR UPDATE")
        .bind(failed)
        .execute(&mut *tx)
        .await?;
    let uri = format!("http://{addr}/ui/bulk/retry");
    let back = post_bulk(&state, &uri, "status=failed", &[failed]).await;
    assert!(back.ends_with("&done=0&skipped=1"), "{back}");
    tx.rollback().await?;
    assert_eq!(
        common::processed_status(&pool, failed).await.as_deref(),
        Some("failed")
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn select_stops_refresh_and_offers_actions_of_status(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool);
    let addr = common::spawn_app(&state).await;
    let failed = job_id(&state, addr, &format!("http://{addr}/echo?status=404")).await;
    common::run_enqueued(&state).await;
    let get = async |query: &str| -> String {
        let uri = format!("http://{addr}/ui/jobs?{query}");
        send(&state, Method::GET, &uri, false).await.2
    };
    let polls = |html: &str| html.contains("hx-trigger=\"every");
    let checkbox = format!("name=\"id\" value=\"{failed}\"");

    let html = get("status=failed").await;
    assert!(polls(&html) && !html.contains(&checkbox));
    assert!(html.contains("select=1") && html.contains(">Select</a>"));

    let html = get("status=failed&select=1").await;
    assert!(!polls(&html) && html.contains(&checkbox));
    assert!(html.contains("/ui/bulk/retry"));
    assert!(!html.contains("/ui/bulk/cancel"));
    // Select alone does not pause the list one goes back to
    assert!(html.contains(">Done</a>") && !html.contains("name=\"live\""));
    // what opens another list waits for the action, not stops it
    assert_eq!(
        html.matches("=\"#jobs-live:queue last\"").count(),
        4,
        "Done, the filters, the search and the pager"
    );
    let html = get("status=failed&select=1&live=0").await;
    assert!(html.contains("name=\"live\""));

    // no action applies to a running job or a completed one
    assert!(!get("status=processing").await.contains(">Select</a>"));
    assert!(!get("status=completed").await.contains(">Select</a>"));
    let html = get("status=processing&select=1").await;
    assert!(html.contains(">Done</a>") && !html.contains("/ui/bulk/"));
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn bulk_cancel_reports_jobs_cancelled_before_error(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let delayed = format!("http://{addr}/echo?_delay=600");
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(job_id(&state, addr, &delayed).await);
    }
    let broken = ids[1];
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE processed ADD CONSTRAINT broken CHECK (id <> {broken})"
    )))
    .execute(&pool)
    .await?;
    let bulk = format!("http://{addr}/ui/bulk/cancel");

    let back = post_bulk(&state, &bulk, "status=all", &ids).await;
    assert!(back.ends_with("&did=cancel&done=1&skipped=2"), "{back}");
    assert_eq!(
        statuses(&pool, &query(StatusFilter::All)).await,
        [
            (ids[2], JobStatus::Scheduled),
            (broken, JobStatus::Scheduled),
            (ids[0], JobStatus::Cancelled)
        ]
    );

    // nothing cancelled: an error
    let response = common::send(&state, Method::POST, &bulk, &[], &format!("id={broken}")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn search_updates_status_links(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool);
    let addr = common::spawn_app(&state).await;
    let uri = format!("http://{addr}/ui/jobs?status=all&q=shop");
    let (_, _, html) = send(&state, Method::GET, &uri, true).await;
    assert!(html.contains("#select-link,#status-links\""), "{html}");
    let (_, links) = html.split_once("<div id=\"status-links\">").expect("links");
    let (links, _) = links.split_once("</div>").expect("links");
    assert!(
        links.contains("status=failed") && links.contains("q=shop"),
        "{links}"
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn cancel_of_locked_job_ends_with_error(pool: PgPool) -> anyhow::Result<()> {
    let state = common::state(pool.clone());
    let addr = common::spawn_app(&state).await;
    let ids = common::insert_enqueued(&pool, 3).await;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM enqueued WHERE id = $1 FOR UPDATE")
        .bind(ids[1])
        .execute(&mut *tx)
        .await?;

    let bulk = format!("http://{addr}/ui/bulk/cancel");
    let one = format!("http://{addr}/api/v1/jobs/{}/cancel", ids[1]);
    let (back, refused) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            post_bulk(&state, &bulk, "status=all", &ids),
            common::send(&state, Method::POST, &one, &[], ""),
        )
    })
    .await?;
    assert!(back.ends_with("&did=cancel&done=1&skipped=2"), "{back}");
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    tx.rollback().await?;
    assert_eq!(
        common::processed_status(&pool, ids[0]).await.as_deref(),
        Some("cancelled")
    );
    assert_eq!(common::processed_status(&pool, ids[1]).await, None);
    Ok(())
}
