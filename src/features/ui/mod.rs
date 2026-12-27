//! Server-rendered UI: Askama templates, htmx for the partial updates, Pico for the
//! base styles. Every live region is a partial with a stable id, so the same templates
//! and endpoints would serve another hypermedia library (Datastar) as well.

mod assets;
mod batches;
mod bulk;
mod csrf;
mod flows;
pub mod form;
mod instances;
mod jobs;
mod login;
mod schedules;
mod settings;
mod stats;
pub mod views;

use crate::{
    db, features,
    handlers::http::create_job,
    models::{AppState, Error, NewJob},
};
use askama::Template;
use askama_web::WebTemplate;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::Utc;
use form::{Created, FormSource, JobForm, Source};
use std::{borrow::Cow, collections::BTreeMap, sync::Arc};
use tracing::error;
use url::form_urlencoded;
use views::filters;

/// No inline scripts or styles anywhere in the UI: everything comes from `/ui/assets`.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
    connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// The live switch of a page, shown in the header: the page refreshes itself every `every`
/// seconds, or the updates are paused and `resume_href` starts them again.
#[derive(Debug, Clone)]
pub struct Live {
    pub on: bool,
    pub every: u32,
    pub pause_href: String,
    pub resume_href: String,
}

impl Live {
    pub fn new(on: bool, every: u32, pause_href: &str, resume_href: &str) -> Self {
        Live {
            on,
            every,
            pause_href: pause_href.to_owned(),
            resume_href: resume_href.to_owned(),
        }
    }
}

/// The header of a page: the current section, the version with the link to the repository, the
/// live switch of the pages that refresh themselves, and the logout when the UI asks for a token.
#[derive(Debug, Clone)]
pub struct Nav {
    pub current: &'static str,
    pub logout: bool,
    pub live: Option<Live>,
    pub version: &'static str,
    pub repository: &'static str,
}

impl Nav {
    pub fn new(state: &AppState, current: &'static str) -> Self {
        Nav {
            current,
            logout: state.options.api_tokens.is_some(),
            live: None,
            version: env!("CARGO_PKG_VERSION"),
            repository: env!("CARGO_PKG_REPOSITORY"),
        }
    }

    /// A page that refreshes itself shows its switch in the header.
    pub fn with_live(mut self, live: Live) -> Self {
        self.live = Some(live);
        self
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/new_job.html")]
struct NewJobPage {
    nav: Nav,
    form: JobForm,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/partials/job_form.html")]
struct JobFormPartial {
    form: JobForm,
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/partials/job_preview.html")]
struct JobPreviewPartial {
    form: JobForm,
}

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/ui", get(|| async { Redirect::to("/ui/jobs") }))
        .route(
            "/ui/jobs",
            get(jobs::jobs_page)
                .post(create_job_from_form)
                .layer(DefaultBodyLimit::max(state.options.max_body_size)),
        )
        .route("/ui/bulk/{action}", post(jobs::jobs_bulk))
        .route("/ui/bulk/ids", get(bulk::ids))
        .route("/ui/bulk/{action}/ids", post(bulk::portion))
        .route("/ui/jobs/new", get(new_job_page))
        .route("/ui/jobs/new/form", post(new_job_form))
        .route("/ui/jobs/new/preview", post(new_job_preview))
        .route(
            "/ui/jobs/{id}",
            get(jobs::job_page).delete(jobs::job_delete),
        )
        .route("/ui/jobs/{id}/history", get(jobs::job_history))
        .route("/ui/jobs/{id}/live", get(jobs::job_live))
        .route("/ui/jobs/{id}/retry", post(jobs::job_retry))
        .route("/ui/jobs/{id}/run", post(jobs::job_run))
        .route("/ui/jobs/{id}/cancel", post(jobs::job_cancel))
        .route("/ui/jobs/{id}/delete", post(jobs::job_delete))
        .route("/ui/jobs/{id}/clone", get(job_clone))
        .route("/ui/batches", get(batches::batches_page))
        .route("/ui/batches/{id}", get(batches::batch_page))
        .route("/ui/batches/{id}/cancel", post(batches::batch_cancel))
        .route("/ui/schedules", get(schedules::schedules_page))
        .route("/ui/settings", get(settings::settings_page))
        .route("/ui/stats", get(stats::stats_page))
        .route("/ui/flows", get(flows::flows_page).post(flows::flow_create))
        .route("/ui/flows/new", get(flows::flow_new))
        .route(
            "/ui/flows/{id}/edit",
            get(flows::flow_edit).post(flows::flow_update),
        )
        .route("/ui/flows/{id}/pause", post(flows::flow_pause))
        .route("/ui/flows/{id}/resume", post(flows::flow_resume))
        .route("/ui/flows/{id}/delete", post(flows::flow_delete))
        .route("/ui/instances", get(instances::instances_page))
        .route("/ui/schedules/{id}", get(schedules::schedule_page))
        .route("/ui/schedules/{id}/pause", post(schedules::schedule_pause))
        .route("/ui/schedules/{id}/run", post(schedules::schedule_run))
        .route("/ui/schedules/{id}/edit", get(schedule_edit))
        .route(
            "/ui/schedules/{id}/resume",
            post(schedules::schedule_resume),
        )
        .route(
            "/ui/schedules/{id}/delete",
            post(schedules::schedule_delete),
        )
        .route(
            "/ui/login",
            get(login::login_page).post(login::login_submit),
        )
        .route("/ui/logout", post(login::logout))
        .route("/ui/assets/{name}", get(assets::asset))
        .route("/favicon.ico", get(assets::favicon))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            login::require_login,
        ))
        // outermost: a cross-site post is refused before anything else
        .route_layer(middleware::from_fn(csrf::same_origin))
        .layer(middleware::map_response(security_headers))
        .with_state(state)
}

async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
}

/// htmx asks for a partial, a plain browser request for a page or a redirect.
fn is_htmx(headers: &HeaderMap) -> bool {
    headers.contains_key("hx-request")
}

/// Goes to `location`: the whole page for htmx (`HX-Redirect`), a redirect for a plain form.
fn redirect(headers: &HeaderMap, location: &str) -> Response {
    if is_htmx(headers) {
        // 200, not 204: htmx skips 204 responses
        [("hx-redirect", location)].into_response()
    } else {
        Redirect::to(location).into_response()
    }
}

/// A choice of a filter or of a period.
pub struct FilterLink {
    pub label: &'static str,
    pub href: String,
    pub current: bool,
}

/// Rows per page of a list.
const PAGE_SIZE: u8 = 50;

/// The parameters of the query of a list. Without NUL, which a text of Postgres cannot hold.
fn query_pairs(query: Option<&str>) -> impl Iterator<Item = (Cow<'_, str>, String)> {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .map(|(key, value)| (key, value.replace('\0', "")))
}

/// The path and query of the UI page an htmx request comes from (`HX-Current-URL`).
fn current_page(headers: &HeaderMap) -> Option<String> {
    let url = url::Url::parse(headers.get("hx-current-url")?.to_str().ok()?).ok()?;
    let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
    // only a page of the UI, never `//host`
    path.starts_with("/ui/").then(|| path.to_owned())
}

/// After an action, back to the page it came from, as that page was; htmx takes its part
/// of it with `hx-select`. A plain form goes to `list`.
fn back(headers: &HeaderMap, list: &str) -> Response {
    Redirect::to(current_page(headers).as_deref().unwrap_or(list)).into_response()
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/not_found.html")]
pub struct NotFoundPage {
    nav: Nav,
    what: String,
}

fn not_found(state: &AppState, what: String) -> Response {
    let nav = Nav::new(state, "");
    (StatusCode::NOT_FOUND, NotFoundPage { nav, what }).into_response()
}

/// The details go to the log, not to the browser.
fn server_error(err: &Error) -> Response {
    error!("ui error {:?}", err);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong, see the logs.",
    )
        .into_response()
}

/// A request that cannot be done, with why.
fn refused(text: impl Into<String>) -> Response {
    (StatusCode::UNPROCESSABLE_ENTITY, text.into()).into_response()
}

fn page(state: &AppState, form: JobForm) -> NewJobPage {
    NewJobPage {
        nav: Nav::new(state, "new"),
        form,
    }
}

async fn new_job_page(State(state): State<Arc<AppState>>) -> NewJobPage {
    page(
        &state,
        JobForm::default().with_limits(&state.options.worker),
    )
}

/// The form of a new job with the request of the job `id`.
async fn job_clone(State(state): State<Arc<AppState>>, Path(id): Path<i64>) -> Response {
    let job = match db::jobqueue::get_by_id(&state.pool, id).await {
        Ok(Some(job)) => job,
        Ok(None) => return not_found(&state, format!("Job {id}")),
        Err(Error::DbError(sqlx::Error::ColumnDecode { .. })) => {
            let error = format!("job {id} has a request that cannot be read.");
            let form = JobForm {
                errors: BTreeMap::from([("form", error)]),
                ..JobForm::default()
            };
            return filled(&state, Ok(form), "");
        }
        Err(err) => return server_error(&err),
    };
    let body = job.body.as_deref().unwrap_or_default();
    let form = JobForm::of_request(&job.meta, job.headers.as_ref(), body).map(|form| JobForm {
        source: FormSource::Clone(id),
        ..form
    });
    filled(&state, form, &format!("job {id}"))
}

/// The form of the schedule `id` with its declaration.
async fn schedule_edit(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let declaration = match features::schedules::db::get_declaration(&state.pool, &id).await {
        Ok(Some(declared)) => declared,
        Ok(None) => return not_found(&state, format!("Schedule {id}")),
        Err(err) => return server_error(&err),
    };
    let form = JobForm::of_schedule(&declaration);
    filled(&state, form, &format!("schedule {id}"))
}

/// The page of a filled form, or of what the form cannot show of the request.
fn filled(state: &AppState, form: Result<JobForm, &str>, what: &str) -> Response {
    let form = form.unwrap_or_else(|cannot| JobForm {
        errors: BTreeMap::from([("form", format!("{what} has {cannot}; the API takes it."))]),
        ..JobForm::default()
    });
    page(state, form.with_limits(&state.options.worker)).into_response()
}

/// The whole form again, with a header row added or removed. A POST, as the preview: the form
/// holds secrets, which a query would leave in the logs on the way.
async fn new_job_form(State(state): State<Arc<AppState>>, body: Bytes) -> JobFormPartial {
    let form = JobForm::from_pairs(&body);
    JobFormPartial {
        form: form.with_limits(&state.options.worker),
    }
}

async fn new_job_preview(State(state): State<Arc<AppState>>, body: Bytes) -> JobPreviewPartial {
    let form = JobForm::from_pairs(&body);
    JobPreviewPartial {
        form: form.with_limits(&state.options.worker),
    }
}

/// The source the form names as it is stored now; `None` for a new job. A source the form
/// cannot use is refused as its `form` error.
async fn source_of(state: &AppState, form: &JobForm) -> Result<Option<Source>, Error> {
    let gone = || Error::invalid("form", "its source is gone.");
    match &form.source {
        FormSource::New => Ok(None),
        FormSource::Invalid => Err(Error::invalid(
            "form",
            "it names no job or schedule it can start from.",
        )),
        FormSource::Clone(id) => {
            let job = db::jobqueue::get_by_id(&state.pool, *id)
                .await?
                .ok_or_else(gone)?;
            Ok(Some(Source::new(
                job.meta,
                job.headers,
                job.body.as_deref(),
            )))
        }
        // its version is checked where it is written: the declaration read here may be newer
        FormSource::Edit {
            id,
            zone: _,
            version: _,
        } => {
            let declared = features::schedules::db::get_declaration(&state.pool, id)
                .await?
                .ok_or_else(gone)?;
            Ok(Some(Source::new(
                declared.meta,
                declared.headers,
                declared.body.as_deref(),
            )))
        }
    }
}

/// htmx gets the form partial, a plain form post the whole page; 422 when rejected
/// (htmx 4 swaps error responses too).
async fn create_job_from_form(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = JobForm::from_pairs(&body).with_limits(&state.options.worker);
    let prepared = match source_of(&state, &form).await {
        Ok(source) => {
            // the values of the source fill a copy: the form sent back shows them hidden again
            let filled = match &source {
                Some(source) => Cow::Owned(form.with_source(source)),
                None => Cow::Borrowed(&form),
            };
            if filled.hides_a_value() {
                Err(BTreeMap::from([(
                    "headers",
                    "values shown as •••• are kept only for the origin of the URL they were sent to: enter them again.".to_owned(),
                )]))
            } else {
                filled
                    .prepare(&state.options.worker, &state.targets, Utc::now())
                    .map(|job| Source::apply(source, job))
            }
        }
        Err(Error::InvalidParams(param_errors)) => {
            let mut errors = BTreeMap::new();
            form::add_field_errors(&mut errors, param_errors);
            Err(errors)
        }
        Err(err) => return server_error(&err),
    };
    let outcome = match prepared {
        Err(errors) => Err(errors),
        Ok(job) => {
            let declared = matches!(job, NewJob::Schedule(_));
            let created = create_job(&state, job).await;
            created
                .map(|(row, stored)| (row, stored, declared))
                .map_err(|err| match err {
                    // what only the store can check: a schedule with no run by its `until`
                    Error::InvalidParams(param_errors) => {
                        let mut errors = BTreeMap::new();
                        form::add_field_errors(&mut errors, param_errors);
                        errors
                    }
                    err => {
                        error!("ui create_job error {:?}", err);
                        BTreeMap::from([("form", "it could not be stored, try again.".to_owned())])
                    }
                })
        }
    };
    let (status, form, trigger) = match outcome {
        Ok((row, stored, declared)) => {
            let mut fresh = JobForm::default().with_limits(&state.options.worker);
            fresh.created = Some(Created {
                id: row.id,
                // the key of a run is absent only when its job is gone
                exists: stored.queued || row.key.is_some(),
                // a job sent with the key of a run is not a declaration of its schedule
                schedule_id: row.schedule_id.filter(|_| declared),
                queued: stored.queued,
            });
            // the jobs list has nothing new to show when no job was made
            let trigger = stored.queued.then_some([("hx-trigger", "job-created")]);
            (StatusCode::OK, fresh, trigger)
        }
        Err(errors) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            JobForm { errors, ..form },
            None,
        ),
    };
    if is_htmx(&headers) {
        (status, trigger, JobFormPartial { form }).into_response()
    } else {
        (status, trigger, page(&state, form)).into_response()
    }
}
