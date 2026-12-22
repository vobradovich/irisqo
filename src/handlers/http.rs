use crate::models::Problem;
use crate::{
    db, features,
    handlers::job_request::JobRequest,
    models::{
        AppState, Error, JobCallback, JobCreate, JobCreateRow, NewJob, ParamError, Stored,
        TargetPolicy, WorkerOptions,
        headers::{callback_headers, forwarded_headers},
        job::parse_target,
    },
    otel::metrics::metrics,
};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, OriginalUri, Path, RawQuery, State},
    http::{HeaderMap, HeaderValue},
    response::IntoResponse,
    routing::get,
};
use chrono::{DateTime, Utc};
use hyper::{Method, Uri};
use opentelemetry::KeyValue;

use std::{collections::HashMap, sync::Arc};
use tracing::debug;
use url::form_urlencoded;

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/to/{*url}",
            get(job_create)
                .post(job_create)
                .put(job_create)
                .delete(job_create)
                .patch(job_create)
                .layer(DefaultBodyLimit::max(state.options.max_body_size)),
        )
        .with_state(state)
}

async fn job_create(
    State(state): State<Arc<AppState>>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(decoded): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, Problem> {
    // the target still percent-encoded; a fully encoded one (no own scheme) is used decoded
    let raw = uri.path().strip_prefix("/to/").unwrap_or_default();
    let target = if has_scheme(raw) { raw } else { &decoded };
    let request = JobRequest::http(&method, forwarded_headers(&headers), body);
    let job = prepare_job(
        &state.options.worker,
        &state.targets,
        target,
        request,
        query.as_deref().unwrap_or_default(),
        callback_headers(&headers),
        Utc::now(),
    )
    .map_err(Error::InvalidParams)?;
    let (job, stored) = create_job(&state, job).await?;
    Ok((stored.status(), job_headers(&job)))
}

/// `true` when `s` starts with a scheme and its `:` (`https:`), as RFC 3986 writes one.
fn has_scheme(s: &str) -> bool {
    s.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// The `Location` and `Irisqo-*` headers of a created job.
pub fn job_headers(job: &JobCreateRow) -> HeaderMap {
    let mut headers = HeaderMap::new();
    // schedule-id and key (user-provided) may not be valid header values
    let mut put = |name: &'static str, value: Option<&str>| {
        if let Some(value) = value
            && let Ok(value) = HeaderValue::from_str(value)
        {
            headers.insert(name, value);
        }
    };
    put("location", Some(&format!("/api/v1/jobs/{}", job.id)));
    put("irisqo-job-id", Some(&job.id.to_string()));
    put("irisqo-schedule-id", job.schedule_id.as_deref());
    put("irisqo-job-key", job.key.as_deref());
    headers
}

/// Builds a job from `/to/{target}?{query}`, or from the UI form as its `/to/` call. The query is as it came:
/// what is not a `_*` parameter stays on the target. Every error is reported, named as the field of JSON.
pub fn prepare_job(
    options: &WorkerOptions,
    targets: &TargetPolicy,
    target: &str,
    input: JobRequest,
    query: &str,
    callback_headers: HashMap<String, String>,
    now: DateTime<Utc>,
) -> Result<NewJob, Vec<ParamError>> {
    let mut url = parse_target(target);
    let (mut job, mut callback) = (HashMap::new(), HashMap::new());
    let (mut own, mut errors) = (Vec::new(), Vec::new());
    for pair in query.split('&') {
        let (name, value) = form_urlencoded::parse(pair.as_bytes())
            .next()
            .unwrap_or_default();
        let field =
            name.strip_prefix('_')
                .and_then(|param| match param.strip_prefix("callback_") {
                    Some(field) if JobCallback::PARAMS.contains(&field) => {
                        Some((&mut callback, field))
                    }
                    _ if JobRequest::PARAMS.contains(&param) => Some((&mut job, param)),
                    _ => None,
                });
        match field {
            Some((params, field)) => {
                let repeated = params
                    .insert(field.to_owned(), value.into_owned())
                    .is_some();
                // of the others the last one counts: this one may delete a key by mistake
                if repeated && field == "tombstone" {
                    errors.push(ParamError::new("tombstone", "is given twice"));
                }
            }
            None => own.push(pair),
        }
    }
    // as they came: encoded anew they are not what the client signed, nor the key of a Kafka message
    let own = own.join("&");
    if let Some(url) = &mut url
        && !own.is_empty()
    {
        let query = match url.query() {
            Some(query) if !query.is_empty() => format!("{query}&{own}"),
            _ => own,
        };
        url.set_query(Some(&query));
    }

    let (mut input, found) = input.with_params(&job);
    errors.extend(found);
    input.callback =
        JobCallback::from_params(&callback, callback_headers).unwrap_or_else(|found| {
            errors.extend(found);
            None
        });
    // without one the request keeps an empty URL, which `validate` refuses
    if let Some(url) = url.and_then(|url| Uri::try_from(url.as_str()).ok()) {
        input.url = url;
    }
    let job = input
        .validate(options, targets, now)
        .map_err(|found| errors.extend(found))
        .ok();
    job.filter(|_| errors.is_empty()).ok_or(errors)
}

/// Stores a prepared job (or returns the existing one with the same key), or declares a schedule.
pub async fn create_job(state: &AppState, job: NewJob) -> Result<(JobCreateRow, Stored), Error> {
    let (pool, instance_id) = (&state.pool, state.instance_id.as_str());
    let (created, res) = match job {
        NewJob::Schedule(schedule) => {
            debug!(sink = ?schedule.meta.sink, "declare schedule");
            let res = features::schedules::db::upsert(pool, schedule, instance_id).await;
            (Created::Schedule, res)
        }
        NewJob::Job(job) => {
            debug!(sink = ?job.meta.sink, "create job");
            let created = Created::of(&job);
            let res = db::jobqueue::create(pool, job, instance_id).await;
            (created, res)
        }
    };
    res.inspect(|&(_, stored)| {
        if stored.queued {
            created.notify(state);
        }
    })
}

/// A job just queued: it is counted, and an immediate one wakes what takes it.
pub enum Created {
    /// In the queue now; one of a flow waits there for a place.
    Immediate { flow_key: Option<String> },
    /// Taken to the queue by the scheduler at its time.
    Delayed,
    /// The first run of a schedule, taken to the queue by the scheduler.
    Schedule,
}

impl Created {
    /// What storing `job` queues.
    pub fn of(job: &JobCreate) -> Self {
        match job.at {
            Some(_) => Created::Delayed,
            None => Created::Immediate {
                flow_key: job.meta.flow_key.as_ref().map(|k| k.as_str().to_owned()),
            },
        }
    }

    pub fn notify(&self, state: &AppState) {
        let job_type = match self {
            Created::Immediate { .. } => "immediate",
            Created::Delayed => "delayed",
            Created::Schedule => "scheduled",
        };
        metrics()
            .jobs_created
            .add(1, &[KeyValue::new("job.type", job_type)]);
        if let Created::Immediate { flow_key } = self {
            // a job of a flow waits for a place: the promoter gives it one and wakes the workers
            match flow_key {
                Some(key) => state.wake_promoter([key.as_str()]),
                None => state.wake_workers(),
            }
        }
    }
}

/// What is wrong with a time that [`JobSchedule::parse_time`] refuses.
pub(crate) const TIME_RULE: &str = "must be an RFC 3339 time or unix seconds";

/// What is wrong with a time zone name (`_tz`, `tz`).
pub(crate) const TZ_RULE: &str = "must be an IANA time zone name, e.g. Europe/Berlin";

/// A JSON request body; one that is not valid is a 400 with the reason.
pub(crate) fn parse_body<T: serde::de::DeserializeOwned>(
    body: &[u8],
    what: &str,
) -> Result<T, Error> {
    serde_json::from_slice(body)
        .map_err(|err| Error::invalid("body", format!("is not a valid {what}: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::schedules::JobSchedule;
    use crate::models::{CallbackType, FlowKey, JobRetry};

    /// A `GET` of `target` with the `query`, as `/to/` prepares it.
    fn prepare(target: &str, query: &str) -> Result<NewJob, Vec<ParamError>> {
        prepare_job(
            &WorkerOptions::for_tests(),
            &TargetPolicy::allow_all(),
            target,
            JobRequest::http(&Method::GET, HashMap::new(), Bytes::new()),
            query,
            HashMap::new(),
            Utc::now(),
        )
    }

    fn prepare_query(query: &str) -> Result<NewJob, Vec<ParamError>> {
        prepare("https://example.com", query)
    }

    #[test]
    fn until_belongs_to_a_schedule() {
        let until = JobSchedule::parse_time("2100-01-01T00:00:00Z");
        for query in ["_interval=60", "_cron=0+9+*+*+*"] {
            let job =
                prepare_query(&format!("{query}&_until=2100-01-01T00:00:00Z")).expect("valid");
            assert_eq!(
                job.into_schedule().and_then(|s| s.schedule.until),
                until,
                "{query}"
            );
        }
        // an end without a schedule is not a job that ends
        let errors = prepare_query("_until=2100-01-01T00:00:00Z").expect_err("no schedule");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].parameter, "until");
    }

    #[test]
    fn flow_and_priority_are_the_jobs() {
        let meta = |query| prepare_query(query).expect("valid").into_meta();
        let m = meta("_flow_key=order-42");
        assert_eq!(
            (m.flow_key.as_ref().map(FlowKey::as_str), m.priority),
            (Some("order-42"), None)
        );
        let m = meta("_priority=5");
        assert_eq!((m.flow_key, m.priority), (None, Some(5)));
        assert_eq!(meta("_flow_key=").flow_key, None);
        for (query, parameter) in [
            ("_flow_key=Bad+Name", "flow_key"),
            ("_priority=high", "priority"),
        ] {
            let errors = prepare_query(query).expect_err(query);
            assert_eq!(errors.len(), 1, "{query}");
            assert_eq!(errors[0].parameter, parameter, "{query}");
        }
    }

    #[test]
    fn callback_parameters_make_the_callback() {
        let callback = prepare_query(
            "_callback_url=https%3A%2F%2Fme.example%2Fcb&_callback_method=put&_callback_retry=none&_callback_priority=3&_callback_types=irisqo.job.failed&_callback_timeout=500",
        )
        .expect("valid")
        .into_meta()
        .callback
        .expect("callback");
        assert_eq!(callback.url.to_string(), "https://me.example/cb");
        assert_eq!(callback.method, Some(Method::PUT));
        assert_eq!(callback.retry, Some(JobRetry::NONE));
        assert_eq!(callback.priority, Some(3));
        assert_eq!(callback.types, Some(vec![CallbackType::Failed]));
        assert_eq!(callback.timeout.map(std::num::NonZeroU32::get), Some(500));
        // none of them: no callback, and the callback parameters are not the target's
        for query in ["", "_callback_url="] {
            let meta = prepare_query(query).expect("valid").into_meta();
            assert!(meta.callback.is_none(), "{query}");
        }
        // the headers go to the callback, and need its url
        let prepare = |query: &str| {
            let request = JobRequest::http(&Method::GET, HashMap::new(), Bytes::new());
            let headers = HashMap::from([("x-own".to_owned(), "1".to_owned())]);
            prepare_job(
                &WorkerOptions::for_tests(),
                &TargetPolicy::allow_all(),
                "https://example.com",
                request,
                query,
                headers,
                Utc::now(),
            )
        };
        let meta = prepare("_callback_url=https%3A%2F%2Fme.example")
            .expect("valid")
            .into_meta();
        assert_eq!(
            meta.callback.and_then(|c| c.headers).map(|h| h.len()),
            Some(1)
        );
        assert_eq!(
            prepare("").expect_err("no url")[0].parameter,
            "callback.url"
        );
        let url = "_callback_url=https%3A%2F%2Fme.example";
        for (query, parameter) in [
            ("_callback_mode=relay".to_owned(), "callback.url"),
            (format!("{url}&_callback_mode=final"), "callback.mode"),
            (format!("{url}&_callback_method=GET"), "callback.method"),
            (format!("{url}&_callback_types=completed"), "callback.types"),
            (
                format!("{url}&_callback_retry=3|fibonacci"),
                "callback.retry",
            ),
            (format!("{url}&_callback_timeout=0"), "callback.timeout"),
            (format!("{url}&_callback_flow_key=Bad"), "callback.flow_key"),
            (
                "_callback_url=ftp%3A%2F%2Fme.example".to_owned(),
                "callback.url",
            ),
        ] {
            let errors = prepare_query(&query).expect_err(&query);
            assert_eq!(errors[0].parameter, parameter, "{query}");
        }
    }

    #[test]
    fn every_listed_parameter_is_parsed() {
        // a name routed to a parser that does not read it would be an error of its own
        let all = |names: &[&str], prefix: &str| {
            names
                .iter()
                .map(|name| format!("_{prefix}{name}=x"))
                .collect::<Vec<_>>()
                .join("&")
        };
        let query = format!(
            "{}&{}",
            all(&JobRequest::PARAMS, ""),
            all(&JobCallback::PARAMS, "callback_")
        );
        let errors = prepare_query(&query).expect_err("values that do not parse");
        assert!(
            errors.iter().all(|e| e.detail != "is not a parameter"),
            "{errors:?}"
        );
    }

    /// The URL that a worker calls for `/to/{target}?{query}`.
    fn worker_url(target: &str, query: &str) -> String {
        let meta = prepare(target, query).expect(target).into_meta();
        // through the JSON of the database, as the worker reads it
        let stored = serde_json::to_value(meta).expect("json");
        let read: crate::models::JobMeta = serde_json::from_value(stored).expect("meta");
        let crate::models::JobSink::Http(http) = read.sink else {
            panic!("not an http job: {target}");
        };
        http.url.to_string()
    }

    #[test]
    fn query_of_target_stays_as_it_came() {
        for (own, query, expected) in [
            ("", "a=x%20y&b=1+2", "?a=x%20y&b=1+2"),
            ("", "a=&b&c==", "?a=&b&c=="),
            ("", "q=%FF%2f~%7E", "?q=%FF%2f~%7E"),
            ("", "a=1&&b=2&", "?a=1&&b=2&"),
            // the parameters of the job are cut out, however they are encoded
            ("", "_delay=5&a=%20&%5Fpriority=1&_x=%20", "?a=%20&_x=%20"),
            ("", "_delay=5", ""),
            // the one character that the parser of URLs encodes, in JSON too
            ("", "a=O'R|{}", "?a=O%27R|{}"),
            ("?z=%20", "_delay=5&a=1", "?z=%20&a=1"),
            ("?z=%20", "_delay=5", "?z=%20"),
        ] {
            let url = worker_url(&format!("https://e.com/f{own}"), query);
            assert_eq!(url, format!("https://e.com/f{expected}"), "{query}");
        }
    }

    #[test]
    fn noop_is_a_target_scheme() {
        let job = prepare("noop://bench", "").expect("valid").into_meta();
        assert_eq!(job.sink, crate::models::JobSink::Noop);
        assert!(prepare("none://bench", "").is_err(), "an unknown scheme");
    }

    #[test]
    fn a_target_is_an_http_url() {
        assert!(prepare("https://example.com/hook", "").is_ok());
        for url in [
            "ftp://example.com",
            "mailto:a@example.com",
            "not a url",
            "https%3A%2F%2Fexample.com",
        ] {
            let errors = prepare(url, "").expect_err(url);
            assert_eq!(errors.len(), 1, "{url}");
            assert_eq!(errors[0].parameter, "url", "{url}");
        }
    }

    #[test]
    fn a_target_is_encoded_as_a_browser_does() {
        let url = |target| worker_url(target, "");
        // an international domain, as it comes in a request line and as it is typed
        for target in [
            "http://%D1%81%D0%B0%D0%B9%D1%82.%D1%80%D1%84/path",
            "http://сайт.рф/path",
        ] {
            assert_eq!(url(target), "http://xn--80aswg.xn--p1ai/path", "{target}");
        }
        // what is encoded stays so, what is not is encoded
        assert_eq!(
            url("https://example.com/a%20b%3Fc%2Fd?x=1"),
            "https://example.com/a%20b%3Fc%2Fd?x=1"
        );
        assert_eq!(
            url("https://example.com/a b/ü"),
            "https://example.com/a%20b/%C3%BC"
        );
    }

    #[test]
    fn a_scheme_is_as_rfc_3986_writes_it() {
        for s in ["http://x", "https:", "noop://bench", "a+b-c.d:x"] {
            assert!(has_scheme(s), "{s}");
        }
        for s in ["https%3A%2F%2Fx", "", "1http://x", "/http://x", "ht tp://x"] {
            assert!(!has_scheme(s), "{s}");
        }
    }

    #[test]
    fn tz_is_the_zone_of_cron() {
        let zone = |query| {
            prepare_query(query)
                .expect("valid")
                .into_schedule()
                .map(|s| s.schedule.tz)
        };
        assert_eq!(
            zone("_cron=0+9+*+*+*&_tz=Europe/Berlin"),
            Some(jiff::tz::TimeZone::get("Europe/Berlin").unwrap())
        );
        assert_eq!(zone("_cron=0+9+*+*+*"), Some(jiff::tz::TimeZone::UTC));
        let errors = prepare_query("_cron=0+9+*+*+*&_tz=Mars/Base").expect_err("no such zone");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].parameter, "tz");
    }
}
