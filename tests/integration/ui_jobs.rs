use hyper::{Method, StatusCode};
use irisqo::db::jobview::{self, JobQuery, JobStatus, SourceFilter, StatusFilter};
use sqlx::PgPool;

use crate::common;

/// A request without a body.
async fn send(
    state: &irisqo::AppState,
    method: Method,
    uri: &str,
    htmx: bool,
) -> (StatusCode, hyper::HeaderMap, String) {
    crate::ui::send(state, method, uri, htmx, "").await
}

async fn job_id(state: &irisqo::AppState, addr: std::net::SocketAddr, target: &str) -> i64 {
    let response = common::create(state, addr, target).await;
    assert_eq!(response.status(), StatusCode::CREATED, "{target}");
    common::header(&response, "irisqo-job-id")
        .and_then(|v| v.parse().ok())
        .expect("job-id")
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
        html.contains(&format!(r#"href="/ui/jobs?status=all&#38;q=rare%3Dpartner&#38;before={from}" role="button" class="secondary">Search older jobs"#)),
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
    let jobs = format!("/ui/jobs?before={oldest}");
    for (path, text) in [
        (jobs.as_str(), "No older jobs."),
        ("/ui/instances?before=host-50", "No older instances."),
        ("/ui/flows?after=q", "No more flows."),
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
        "/ui/schedules?q=a%00&after=s%00",
        "/ui/flows?after=q%00",
        "/ui/instances?before=host-1%00",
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
        .find(|href| href.contains("before="))
        .expect("older link")
        .replace("&amp;", "&")
        .replace("&#38;", "&");

    let second = get(older).await;
    assert_eq!(second.matches("<td title=\"host-").count(), 50);
    assert!(second.contains("host-051:") && second.contains("host-100:"));
    assert!(second.contains(">Newest</a>"));
    assert!(second.contains("hx-get=\"/ui/instances?show=live&#38;before="));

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
        2,
        "the filters and the pager"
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
