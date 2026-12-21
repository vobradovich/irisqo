//! Instances: the irisqo processes sharing the queue, with their heartbeat and work.

use std::sync::Arc;

use askama::Template;
use askama_web::WebTemplate;
use axum::{
    extract::{RawQuery, State},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use url::form_urlencoded;

use super::{
    FilterLink, Live, Nav, PAGE_SIZE, query_pairs, server_error,
    views::{filters, relative},
};
use crate::models::cut_page;
use crate::{
    db::stats::InstanceResults,
    features::instances::{self, InstanceCursor, InstanceFilter, InstanceRow, InstanceStatus},
    models::{AppState, Error},
    models::{HEARTBEAT_INTERVAL, INSTANCE_EXPIRE},
};

pub struct InstanceRowView {
    pub id: String,
    pub host: String,
    pub ulid: String,
    pub version: String,
    /// What the process runs: `http`, `worker`, `scheduler`...
    pub roles: Vec<String>,
    /// `running`, `stale` (live without a recent heartbeat) or `stopped`.
    pub state: &'static str,
    pub state_label: &'static str,
    pub seen: String,
    pub seen_at: DateTime<Utc>,
    pub started: String,
    pub started_at: DateTime<Utc>,
    pub processing: i64,
    /// Of the last 24 hours; none when they were not counted in time.
    pub results: Option<InstanceResults>,
    pub this: bool,
}

impl InstanceRowView {
    fn new(
        view: &InstanceRow,
        results: Option<InstanceResults>,
        now: DateTime<Utc>,
        this_id: &str,
    ) -> Self {
        let (host, ulid) = view
            .instance_id
            .rsplit_once(':')
            .unwrap_or(("", view.instance_id.as_str()));
        let state_label = match view.status {
            InstanceStatus::Running => "Live",
            InstanceStatus::Stale => "No heartbeat",
            InstanceStatus::Stopped => "Stopped",
        };
        let ago = |at: DateTime<Utc>| relative((at - now).num_seconds());
        InstanceRowView {
            id: view.instance_id.clone(),
            host: host.to_owned(),
            ulid: ulid.to_owned(),
            version: view.version.clone(),
            roles: view.roles.clone(),
            state: view.status.as_str(),
            state_label,
            seen: ago(view.seen_at),
            seen_at: view.seen_at,
            started: ago(view.started_at),
            started_at: view.started_at,
            processing: view.processing,
            results,
            this: view.instance_id == this_id,
        }
    }
}

/// What the request asks for: Live | All, the page (`before`: the last instance of the previous
/// one) and whether the page refreshes itself (`live=0` pauses it).
#[derive(Debug)]
struct ListParams {
    filter: InstanceFilter,
    before: Option<InstanceCursor>,
    live: bool,
}

impl Default for ListParams {
    fn default() -> Self {
        ListParams {
            filter: InstanceFilter::default(),
            before: None,
            live: true,
        }
    }
}

impl ListParams {
    fn parse(query: Option<&str>) -> Self {
        let mut params = ListParams::default();
        for (key, value) in query_pairs(query) {
            match key.as_ref() {
                "show" => params.filter = InstanceFilter::parse(&value),
                "cursor" => params.before = InstanceCursor::parse(&value),
                "live" => params.live = value != "0",
                _ => {}
            }
        }
        params
    }

    fn query(filter: InstanceFilter, before: Option<&InstanceCursor>, live: bool) -> String {
        let mut out = form_urlencoded::Serializer::new(String::new());
        out.append_pair("show", filter.as_str());
        if let Some(before) = before {
            out.append_pair("cursor", &before.to_string());
        }
        if !live {
            out.append_pair("live", "0");
        }
        out.finish()
    }
}

/// The table with its pager: refreshed every 5 s by the page (the same page of the list).
pub struct InstancesList {
    rows: Vec<InstanceRowView>,
    live: bool,
    pause_href: String,
    resume_href: String,
    empty: &'static str,
    newest_href: Option<String>,
    older_href: Option<String>,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/instances.html")]
pub struct InstancesPage {
    nav: Nav,
    heartbeat_secs: u64,
    expire_secs: u64,
    filters: Vec<FilterLink>,
    list: InstancesList,
}

async fn load(state: &AppState, params: &ListParams) -> Result<InstancesList, Error> {
    let now = Utc::now();
    let (mut views, results) = tokio::try_join!(
        instances::list(
            &state.pool,
            params.filter,
            params.before.as_ref(),
            i32::from(PAGE_SIZE) + 1,
        ),
        // the list is shown without them too: they read the jobs of a day
        async { Ok(state.stats.instance_results(&state.pool).await.ok()) },
    )?;
    let more = cut_page(&mut views, PAGE_SIZE.into());
    let rows: Vec<InstanceRowView> = views
        .iter()
        .map(|view| {
            let results = results
                .as_ref()
                .map(|results| results.get(&view.instance_id).copied().unwrap_or_default());
            InstanceRowView::new(view, results, now, &state.instance_id)
        })
        .collect();
    let href = |path: &str, before: Option<&InstanceCursor>, live: bool| {
        format!("{path}?{}", ListParams::query(params.filter, before, live))
    };
    let older_href = views
        .last()
        .filter(|_| more)
        .map(InstanceCursor::after)
        .map(|last| href("/ui/instances", Some(&last), params.live));
    Ok(InstancesList {
        live: params.live,
        pause_href: href("/ui/instances", params.before.as_ref(), false),
        resume_href: href("/ui/instances", params.before.as_ref(), true),
        empty: match params.filter {
            _ if params.before.is_some() => "No older instances.",
            InstanceFilter::Live => "No live instances.",
            InstanceFilter::All | InstanceFilter::Only(_) => "No instances yet.",
        },
        newest_href: params
            .before
            .as_ref()
            .map(|_| href("/ui/instances", None, params.live)),
        older_href,
        rows,
    })
}

pub async fn instances_page(
    State(state): State<Arc<AppState>>,
    RawQuery(query): RawQuery,
) -> Response {
    let params = ListParams::parse(query.as_deref());
    match load(&state, &params).await {
        Ok(list) => InstancesPage {
            nav: Nav::new(&state, "instances").with_live(Live::new(
                list.live,
                5,
                &list.pause_href,
                &list.resume_href,
            )),
            heartbeat_secs: HEARTBEAT_INTERVAL.as_secs(),
            expire_secs: INSTANCE_EXPIRE.as_secs(),
            filters: InstanceFilter::TABS
                .into_iter()
                .map(|filter| FilterLink {
                    label: if filter == InstanceFilter::All {
                        "All"
                    } else {
                        "Live"
                    },
                    href: format!(
                        "/ui/instances?{}",
                        ListParams::query(filter, None, params.live)
                    ),
                    current: filter == params.filter,
                })
                .collect(),
            list,
        }
        .into_response(),
        Err(err) => server_error(&err),
    }
}
