//! Batches: the list, the page of a batch with its jobs, and its cancel.

use std::sync::Arc;

use askama::Template;
use askama_web::WebTemplate;
use axum::{
    extract::{Path, RawQuery, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use url::form_urlencoded;

use super::{
    FilterLink, Live, Nav, PAGE_SIZE, back, not_found, query_pairs, server_error,
    views::{CallbackView, JobRowView, filters, relative, utc},
};
use crate::models::cut_page;
use crate::{
    db::jobview::{self, JobStatus, is_number},
    features::batches::{
        self, BatchEventType,
        db::{Batch, BatchQuery, BatchState, Find},
    },
    models::{AppState, Error},
};

/// Seconds between the refreshes.
const EVERY: u32 = 2;

/// A batch in the list and on its page.
pub struct BatchView {
    pub id: i64,
    pub is_open: bool,
    /// The status class: an open one runs, a finished one succeeded or not.
    pub status: &'static str,
    /// `990 / 1000 · 7 failed`
    pub progress: String,
    pub created: String,
    pub created_title: String,
    pub finished: Option<(String, String)>,
    pub row: Batch,
}

impl BatchView {
    fn new(row: Batch, now: DateTime<Utc>) -> Self {
        let since = |at: DateTime<Utc>| (relative((at - now).num_seconds().min(0)), utc(at));
        let mut progress = format!("{} / {}", row.completed, row.total);
        for (count, what) in [
            (row.failed, "failed"),
            (row.cancelled, "cancelled"),
            (row.deleted, "deleted"),
        ] {
            if count > 0 {
                progress.push_str(&format!(" · {count} {what}"));
            }
        }
        let status = match row.succeeded {
            None => JobStatus::Processing,
            Some(true) => JobStatus::Completed,
            Some(false) => JobStatus::Failed,
        };
        let (created, created_title) = since(row.created_at);
        BatchView {
            id: row.id,
            is_open: row.finished_at.is_none(),
            status: status.as_str(),
            progress,
            created,
            created_title,
            finished: row.finished_at.map(since),
            row,
        }
    }
}

/// `?state=` filters, `?q=` searches the whole key or the id, `?cursor=<id>` pages the list,
/// `?live=0` pauses the updates.
#[derive(Debug, Clone)]
struct ListParams {
    state: Option<BatchState>,
    q: String,
    before: Option<i64>,
    live: bool,
}

impl ListParams {
    fn parse(query: Option<&str>) -> Self {
        let mut params = ListParams {
            state: None,
            q: String::new(),
            before: None,
            live: true,
        };
        for (key, value) in query_pairs(query) {
            match &*key {
                "state" => {
                    params.state = BatchState::ALL.into_iter().find(|s| s.as_str() == value);
                }
                "q" => params.q = value.trim().to_owned(),
                "cursor" => params.before = value.parse().ok(),
                "live" => params.live = value != "0",
                _ => {}
            }
        }
        params
    }

    fn href(&self) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        if let Some(state) = self.state {
            query.append_pair("state", state.as_str());
        }
        if !self.q.is_empty() {
            query.append_pair("q", &self.q);
        }
        if let Some(before) = self.before {
            query.append_pair("cursor", &before.to_string());
        }
        if !self.live {
            query.append_pair("live", "0");
        }
        match query.finish() {
            q if q.is_empty() => "/ui/batches".to_owned(),
            q => format!("/ui/batches?{q}"),
        }
    }

    fn page(&self, before: Option<i64>) -> String {
        ListParams {
            before,
            ..self.clone()
        }
        .href()
    }

    fn live_switch(&self) -> Live {
        let paused = ListParams {
            live: false,
            ..self.clone()
        };
        let live = ListParams {
            live: true,
            ..self.clone()
        };
        Live::new(self.live, EVERY, &paused.href(), &live.href())
    }
}

/// The list as the request asks for it, and the links to change it.
pub struct BatchesList {
    pub state: &'static str,
    pub q: String,
    pub live: bool,
    /// This page: what it refreshes from.
    pub page_href: String,
    pub first_href: Option<String>,
    pub next_href: Option<String>,
    pub filters: Vec<FilterLink>,
    pub rows: Vec<BatchView>,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/batches.html")]
pub struct BatchesPage {
    nav: Nav,
    list: BatchesList,
}

async fn load(state: &AppState, params: &ListParams) -> Result<BatchesList, Error> {
    let now = Utc::now();
    let q = params.q.as_str();
    // a number past an id is a key alone
    let id = Some(q)
        .filter(|q| is_number(q))
        .and_then(|q| q.parse().ok());
    let query = BatchQuery {
        state: params.state,
        find: (!q.is_empty()).then(|| id.map_or(Find::Key(q), |id| Find::KeyOrId(q, id))),
        before: params.before,
        limit: i32::from(PAGE_SIZE) + 1,
    };
    let mut batches = batches::db::list(&state.pool, &query).await?;
    let more = cut_page(&mut batches, PAGE_SIZE.into());
    let rows: Vec<_> = batches
        .into_iter()
        .map(|row| BatchView::new(row, now))
        .collect();
    let filters = [
        ("All", None),
        ("Open", Some(BatchState::Open)),
        ("Finished", Some(BatchState::Finished)),
    ]
    .into_iter()
    .map(|(label, state)| FilterLink {
        label,
        href: ListParams {
            state,
            before: None,
            ..params.clone()
        }
        .href(),
        current: state == params.state,
    })
    .collect();
    Ok(BatchesList {
        state: params.state.map_or("", BatchState::as_str),
        q: params.q.clone(),
        live: params.live,
        page_href: params.href(),
        first_href: params.before.is_some().then(|| params.page(None)),
        next_href: rows
            .last()
            .filter(|_| more)
            .map(|last| params.page(Some(last.id))),
        filters,
        rows,
    })
}

pub async fn batches_page(
    State(state): State<Arc<AppState>>,
    RawQuery(query): RawQuery,
) -> Response {
    let params = ListParams::parse(query.as_deref());
    match load(&state, &params).await {
        Ok(list) => BatchesPage {
            nav: Nav::new(&state, "batches").with_live(params.live_switch()),
            list,
        }
        .into_response(),
        Err(err) => server_error(&err),
    }
}

/// `?status=` filters the jobs, `?cursor=<job id>` pages them, `?live=0` pauses the updates.
#[derive(Debug, Clone, Copy)]
struct PageParams {
    status: Option<JobStatus>,
    after: Option<i64>,
    live: bool,
}

impl PageParams {
    fn parse(query: Option<&str>) -> Self {
        let mut params = PageParams {
            status: None,
            after: None,
            live: true,
        };
        for (key, value) in query_pairs(query) {
            match &*key {
                "status" => {
                    params.status = JobStatus::KNOWN
                        .iter()
                        .copied()
                        .find(|s| s.as_str() == value);
                }
                "cursor" => params.after = value.parse().ok(),
                "live" => params.live = value != "0",
                _ => {}
            }
        }
        params
    }

    fn href(self, id: i64) -> String {
        // every value is of safe characters
        let mut query = Vec::new();
        if let Some(status) = self.status {
            query.push(format!("status={status}"));
        }
        if let Some(after) = self.after {
            query.push(format!("cursor={after}"));
        }
        if !self.live {
            query.push("live=0".to_owned());
        }
        match query.join("&") {
            q if q.is_empty() => format!("/ui/batches/{id}"),
            q => format!("/ui/batches/{id}?{q}"),
        }
    }

    fn live_switch(self, id: i64) -> Live {
        let paused = PageParams {
            live: false,
            ..self
        };
        let live = PageParams { live: true, ..self };
        Live::new(self.live, EVERY, &paused.href(id), &live.href(id))
    }
}

/// The page of a batch: its counters, its callback and its jobs.
pub struct BatchDetailView {
    pub batch: BatchView,
    pub callback: Option<CallbackView>,
    pub filters: Vec<FilterLink>,
    pub jobs: Vec<JobRowView>,
    pub live: bool,
    /// This page: what it refreshes from.
    pub page_href: String,
    pub first_href: Option<String>,
    pub next_href: Option<String>,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/batch.html")]
pub struct BatchPage {
    nav: Nav,
    b: BatchDetailView,
}

async fn load_batch(
    state: &AppState,
    id: i64,
    params: PageParams,
) -> Result<Option<BatchDetailView>, Error> {
    let limit = i64::from(PAGE_SIZE) + 1;
    let (batch, mut jobs) = tokio::try_join!(
        batches::db::get(&state.pool, id),
        jobview::batch_jobs(&state.pool, id, params.status, params.after, limit),
    )?;
    let Some(batch) = batch else {
        return Ok(None);
    };
    let now = Utc::now();
    let delivery = match batch.callback_job_id {
        Some(id) => jobview::get(&state.pool, id).await?,
        None => None,
    };
    let more = cut_page(&mut jobs, PAGE_SIZE.into());
    let jobs: Vec<_> = jobs.iter().map(|job| JobRowView::new(job, now)).collect();
    let filters = std::iter::once(None)
        .chain(JobStatus::KNOWN.iter().copied().map(Some))
        .map(|status| FilterLink {
            label: status.map_or("All", JobStatus::label),
            href: PageParams {
                status,
                after: None,
                ..params
            }
            .href(id),
            current: status == params.status,
        })
        .collect();
    let page = |after| PageParams { after, ..params }.href(id);
    Ok(Some(BatchDetailView {
        callback: batch.callback.as_ref().map(|callback| {
            CallbackView::new(
                callback,
                BatchEventType::Finished.as_str().to_owned(),
                delivery.as_slice(),
                now,
            )
        }),
        filters,
        live: params.live,
        page_href: params.href(id),
        first_href: params.after.is_some().then(|| page(None)),
        next_href: jobs.last().filter(|_| more).map(|last| page(Some(last.id))),
        jobs,
        batch: BatchView::new(batch, now),
    }))
}

pub async fn batch_page(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    RawQuery(query): RawQuery,
) -> Response {
    let params = PageParams::parse(query.as_deref());
    match load_batch(&state, id, params).await {
        Ok(Some(b)) => BatchPage {
            nav: Nav::new(&state, "batches").with_live(params.live_switch(id)),
            b,
        }
        .into_response(),
        Ok(None) => not_found(&state, format!("Batch {id}")),
        Err(err) => server_error(&err),
    }
}

pub async fn batch_cancel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    match batches::cancel(&state, id).await {
        // finished meanwhile: its page says so
        Ok(_) | Err(Error::BatchFinished(_)) => back(&headers, &format!("/ui/batches/{id}")),
        Err(Error::BatchNotFound(_)) => not_found(&state, format!("Batch {id}")),
        Err(err) => server_error(&err),
    }
}
