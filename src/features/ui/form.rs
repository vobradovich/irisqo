//! The "New job" form: its state, and the `/to/` request it stands for.
//!
//! The form never builds a job by itself: it composes the same `_*` parameters a `/to/`
//! call would carry and goes through [`prepare_job`], so the API and the UI
//! accept exactly the same jobs, and the preview shows exactly what irisqo parses.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use axum::body::Bytes;
use chrono::{DateTime, SecondsFormat, Utc};
use hyper::Method;
use jiff::civil;
use jiff::tz::{AmbiguousOffset, TimeZone};
use url::form_urlencoded;

use crate::{
    features::schedules::JobSchedule,
    handlers::{http::prepare_job, job_request::JobRequest},
    models::{
        NewJob, ParamError, TargetPolicy, WorkerOptions,
        headers::{is_reserved_header, shown_value},
    },
};

pub(super) const METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];

/// `datetime-local` values: the local time of the browser, read in its zone (the `tz` field), UTC
/// when it is not known. A time with its own zone (RFC 3339) is taken as it is.
const DATETIME_FORMATS: [&str; 2] = ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S"];

/// A time of the form: RFC 3339 as it is, a `datetime-local` value in the zone of the browser.
fn local_time(zone: &TimeZone, value: &str) -> Result<DateTime<Utc>, &'static str> {
    if let Some(at) = JobSchedule::parse_time(value) {
        return Ok(at);
    }
    let local = DATETIME_FORMATS
        .iter()
        .find_map(|f| civil::DateTime::strptime(f, value).ok())
        .ok_or("must be a date and time")?;
    let at = zone.to_ambiguous_timestamp(local);
    if let AmbiguousOffset::Gap { .. } = at.offset() {
        return Err("does not exist in your time zone: clocks go forward");
    }
    // a time that exists twice is the first one
    at.earlier()
        .ok()
        .and_then(|at| DateTime::from_timestamp(at.as_second(), 0))
        .ok_or("must be a date and time")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderRow {
    pub name: String,
    pub value: String,
}

/// A job just created from the form, the existing job of its key, or the last run of a schedule
/// declared with no new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub id: i64,
    pub schedule_id: Option<String>,
    pub queued: bool,
    /// The job is still there: retention may have deleted the last run of a schedule.
    pub exists: bool,
}

/// The form as submitted: raw strings, so a rejected value is shown back as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobForm {
    pub method: String,
    pub url: String,
    pub content_type: String,
    pub body: String,
    pub headers: Vec<HeaderRow>,
    /// `now` | `delay` | `at`
    pub when: String,
    pub delay: String,
    pub at: String,
    /// `once` | `interval` | `cron`
    pub repeat: String,
    pub interval: String,
    pub cron: String,
    pub until: String,
    /// The time zone of the browser (IANA name), filled by `tz.js`; UTC when it is not known.
    pub tz: String,
    /// `none` | `fixed` | `fibonacci` | `exponential`
    pub retry: String,
    pub retry_count: String,
    pub retry_delay: String,
    pub retry_max_delay: String,
    pub timeout: String,
    pub key: String,
    pub flow_key: String,
    pub priority: String,
    /// Field id -> message; `form` for errors of the whole form.
    pub errors: BTreeMap<&'static str, String>,
    pub created: Option<Created>,
    /// Shown as hints: `--timeout` and `--max-timeout`, ms.
    pub default_timeout: u32,
    pub max_timeout: u32,
}

impl Default for JobForm {
    fn default() -> Self {
        Self {
            method: "POST".into(),
            url: String::new(),
            content_type: "application/json".into(),
            body: String::new(),
            headers: Vec::new(),
            when: "now".into(),
            delay: String::new(),
            at: String::new(),
            repeat: "once".into(),
            interval: String::new(),
            cron: String::new(),
            until: String::new(),
            tz: String::new(),
            retry: "none".into(),
            retry_count: String::new(),
            retry_delay: String::new(),
            retry_max_delay: String::new(),
            timeout: String::new(),
            key: String::new(),
            flow_key: String::new(),
            priority: String::new(),
            errors: BTreeMap::new(),
            created: None,
            default_timeout: 3000,
            max_timeout: 300_000,
        }
    }
}

/// `value` if it is one of `allowed`, the first allowed value otherwise.
fn one_of(value: String, allowed: &[&str]) -> String {
    if allowed.contains(&value.as_str()) {
        value
    } else {
        allowed.first().copied().unwrap_or_default().to_owned()
    }
}

impl JobForm {
    /// From `application/x-www-form-urlencoded` pairs (a POST body or a GET query).
    /// `op=add_header` / `op=remove_header&index=N` edit the header rows.
    pub fn from_pairs(pairs: &[u8]) -> Self {
        let mut form = JobForm::default();
        let mut op = String::new();
        let mut index = String::new();
        for (key, value) in form_urlencoded::parse(pairs) {
            let value = value.into_owned();
            match key.as_ref() {
                "method" => form.method = value,
                "url" => form.url = value,
                "content_type" => form.content_type = value,
                "body" => form.body = value,
                "header_name" => form.headers.push(HeaderRow {
                    name: value,
                    value: String::new(),
                }),
                "header_value" => {
                    if let Some(row) = form.headers.last_mut() {
                        row.value = value;
                    }
                }
                "when" => form.when = value,
                "delay" => form.delay = value,
                "at" => form.at = value,
                "repeat" => form.repeat = value,
                "interval" => form.interval = value,
                "cron" => form.cron = value,
                "until" => form.until = value,
                "tz" => form.tz = value,
                "retry" => form.retry = value,
                "retry_count" => form.retry_count = value,
                "retry_delay" => form.retry_delay = value,
                "retry_max_delay" => form.retry_max_delay = value,
                "timeout" => form.timeout = value,
                "key" => form.key = value,
                "flow_key" => form.flow_key = value,
                "priority" => form.priority = value,
                "op" => op = value,
                "index" => index = value,
                _ => {}
            }
        }
        form.method = one_of(form.method.to_uppercase(), &METHODS);
        form.when = one_of(form.when, &["now", "delay", "at"]);
        form.repeat = one_of(form.repeat, &["once", "interval", "cron"]);
        form.retry = one_of(form.retry, &["none", "fixed", "fibonacci", "exponential"]);
        // after the loop: `index` may come after `op`
        let index = index
            .parse::<usize>()
            .ok()
            .filter(|&i| i < form.headers.len());
        match (op.as_str(), index) {
            ("add_header", _) => form.headers.push(HeaderRow::default()),
            ("remove_header", Some(i)) => _ = form.headers.remove(i),
            _ => {}
        }
        form
    }

    /// The `_*` query parameters of the equivalent `/to/` request, by form field.
    /// Values that cannot even be converted (a date) are reported as field errors.
    fn job_params(&self) -> (Vec<(&'static str, String)>, BTreeMap<&'static str, String>) {
        let mut params = Vec::new();
        let mut errors = BTreeMap::new();
        let zone = JobSchedule::zone(self.tz.trim());
        let mut time = |field: &'static str, value: &str| {
            local_time(&zone, value.trim())
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true))
                .map_err(|detail| errors.insert(field, detail.into()))
                .ok()
        };
        let filled = |value: &str| (!value.trim().is_empty()).then(|| value.trim().to_owned());
        match self.when.as_str() {
            "delay" => params.push(("_delay", self.delay.trim().to_owned())),
            "at" => {
                if let Some(t) = time("at", &self.at) {
                    params.push(("_at", t));
                }
            }
            _ => {}
        }
        match self.repeat.as_str() {
            "interval" => params.push(("_interval", self.interval.trim().to_owned())),
            "cron" => {
                params.push(("_cron", self.cron.trim().to_owned()));
                if zone != TimeZone::UTC {
                    params.push(("_tz", JobSchedule::zone_name(&zone).to_owned()));
                }
            }
            _ => {}
        }
        if self.repeat != "once"
            && let Some(t) = filled(&self.until).and_then(|until| time("until", &until))
        {
            params.push(("_until", t));
        }
        // `retry` is one of the policies or `none`
        if self.retry != "none" {
            let kind = self.retry.as_str();
            let mut retry = format!("{}|{kind}", self.retry_count.trim());
            // `fixed` without a delay retries at once, a backoff needs one
            if kind != "fixed" || filled(&self.retry_delay).is_some() {
                let _ = write!(retry, "|{}", self.retry_delay.trim());
            }
            if kind != "fixed"
                && let Some(max) = filled(&self.retry_max_delay)
            {
                let _ = write!(retry, "|{max}");
            }
            params.push(("_retry", retry));
        }
        if let Some(timeout) = filled(&self.timeout) {
            params.push(("_timeout", timeout));
        }
        if let Some(id) = filled(&self.key) {
            params.push(("_key", id));
        }
        if let Some(flow) = filled(&self.flow_key) {
            params.push(("_flow_key", flow));
        }
        if let Some(priority) = filled(&self.priority) {
            params.push(("_priority", priority));
        }
        (params, errors)
    }

    /// The headers for the target: content type and the header rows.
    fn target_headers(&self) -> (HashMap<String, String>, Option<String>) {
        let mut headers = HashMap::new();
        let mut error = None;
        let ct = self.content_type.trim();
        if !ct.is_empty() {
            headers.insert("content-type".to_owned(), ct.to_owned());
        }
        for row in &self.headers {
            let name = row.name.trim().to_ascii_lowercase();
            if name.is_empty() && row.value.trim().is_empty() {
                continue;
            }
            let valid = hyper::header::HeaderName::from_bytes(name.as_bytes()).is_ok()
                && hyper::header::HeaderValue::from_str(row.value.trim()).is_ok();
            if !valid || is_reserved_header(&name) {
                error = Some(format!("{name:?} cannot be sent"));
                continue;
            }
            headers.insert(name, row.value.trim().to_owned());
        }
        (headers, error)
    }

    /// Validates the form the way `/to/` validates a request and builds the job;
    /// the errors are keyed by form field.
    pub fn prepare(
        &self,
        options: &WorkerOptions,
        targets: &TargetPolicy,
        now: DateTime<Utc>,
    ) -> Result<NewJob, BTreeMap<&'static str, String>> {
        let (params, mut errors) = self.job_params();
        let (headers, header_error) = self.target_headers();
        if let Some(message) = header_error {
            errors.insert("headers", message);
        }
        if self.url.trim().is_empty() {
            errors.insert("url", "is required".into());
        }
        let method = Method::from_bytes(self.method.as_bytes()).unwrap_or(Method::POST);
        let request = JobRequest::http(&method, headers, Bytes::from(self.body.clone()));
        let params = params
            .iter()
            .map(|(name, value)| (Cow::Borrowed(*name), Cow::Borrowed(value.as_str())));
        match prepare_job(
            options,
            targets,
            self.url.trim(),
            request,
            params,
            HashMap::new(),
            now,
        ) {
            Ok(job) if errors.is_empty() => Ok(job),
            Ok(_) => Err(errors),
            Err(param_errors) => {
                add_field_errors(&mut errors, param_errors);
                Err(errors)
            }
        }
    }

    /// The equivalent API call, one parameter per line.
    pub fn preview(&self) -> String {
        let (params, _) = self.job_params();
        let url = if self.url.trim().is_empty() {
            "https://example.com/hook"
        } else {
            self.url.trim()
        };
        let mut out = format!("{} /to/{url}", self.method);
        for (i, (key, value)) in params.iter().enumerate() {
            out.push_str(if i == 0 { "\n  ?" } else { "\n  &" });
            out.push_str(&format!("{key}={value}"));
        }
        let (headers, _) = self.target_headers();
        let mut sent: Vec<_> = headers.iter().collect();
        sent.sort();
        for (name, value) in sent {
            let header = if name == "content-type" {
                "Content-Type".to_owned()
            } else {
                format!("Irisqo-Forward-{name}")
            };
            out.push_str(&format!("\n{header}: {}", shown_value(name, value)));
        }
        if !self.body.is_empty() {
            out.push_str("\n\n");
            out.push_str(&self.body);
        }
        out
    }

    /// The timeout hints from the worker options.
    #[must_use]
    pub fn with_limits(mut self, options: &WorkerOptions) -> Self {
        self.default_timeout = options.timeout;
        self.max_timeout = options.max_timeout;
        self
    }

    pub fn error(&self, field: &str) -> Option<&str> {
        self.errors.get(field).map(String::as_str)
    }
}

/// The fields of the form that show an error of their own.
const FIELDS: [&str; 11] = [
    "url", "headers", "key", "delay", "at", "interval", "cron", "until", "timeout", "flow_key",
    "priority",
];

/// The errors of job fields by form field, the first one of each.
pub fn add_field_errors(
    errors: &mut BTreeMap<&'static str, String>,
    param_errors: Vec<ParamError>,
) {
    for ParamError { parameter, detail } in param_errors {
        errors.entry(field_of(&parameter)).or_insert(detail);
    }
}

/// The form field of a job field: the field itself, but for the ones that the form splits or
/// moves; `url` for one that the form has no place for (`method`, `body`).
fn field_of(field: &str) -> &'static str {
    match field {
        "retry" => "retry_count",
        "tz" => "cron",
        field => FIELDS.into_iter().find(|f| *f == field).unwrap_or("url"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::FlowKey;

    fn options() -> WorkerOptions {
        WorkerOptions::for_tests()
    }

    #[test]
    fn header_rows_are_edited() {
        let form = JobForm::from_pairs(
            b"header_name=a&header_value=1&header_name=b&header_value=2&op=remove_header&index=0",
        );
        assert_eq!(
            form.headers,
            [HeaderRow {
                name: "b".into(),
                value: "2".into()
            }]
        );
        let form = JobForm::from_pairs(b"op=add_header");
        assert_eq!(form.headers.len(), 1);
    }

    #[test]
    fn unknown_choices_fall_back() {
        let form = JobForm::from_pairs(b"method=brew&when=later&retry=forever");
        assert_eq!(
            (
                form.method.as_str(),
                form.when.as_str(),
                form.retry.as_str()
            ),
            ("GET", "now", "none")
        );
    }

    #[test]
    fn errors_are_reported_by_field() {
        let form = JobForm::from_pairs(
            b"url=&when=delay&delay=soon&repeat=cron&cron=*/15+*+*+*&retry=fixed&retry_count=3&retry_delay=x&timeout=0&header_name=host&header_value=evil",
        );
        let errors = form
            .prepare(
                &options(),
                &TargetPolicy::allow_all(),
                DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            )
            .expect_err("invalid");
        let fields: Vec<_> = errors.keys().copied().collect();
        assert_eq!(
            fields,
            ["cron", "delay", "headers", "retry_count", "timeout", "url"]
        );
        assert!(errors["cron"].contains("got 4"));
    }

    #[test]
    fn valid_form_builds_the_job() {
        let form = JobForm::from_pairs(
            b"method=PUT&url=https%3A%2F%2Fexample.com%2Fhook%3Fa%3D1&when=at&at=2030-01-02T03%3A04&repeat=interval&interval=60&retry=fibonacci&retry_count=3&retry_delay=5&timeout=2000&key=order-1&header_name=Authorization&header_value=Bearer+x",
        );
        let job = form
            .prepare(
                &options(),
                &TargetPolicy::allow_all(),
                DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            )
            .expect("valid")
            .into_schedule()
            .expect("a schedule");
        assert_eq!(job.start_at, DateTime::from_timestamp(1_893_553_440, 0));
        assert_eq!(job.meta.timeout, Some(2000));
        assert_eq!(job.key.as_deref(), Some("order-1"));
        let headers = job.headers.expect("headers");
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer x")
        );
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert!(
            form.preview()
                .contains("Irisqo-Forward-authorization: ••••")
        );
        assert!(form.preview().contains("?_at=2030-01-02T03:04:00Z"));
    }

    #[test]
    fn a_url_with_a_space_or_unicode_is_encoded() {
        let form = JobForm::from_pairs(
            "method=GET&url=https%3A%2F%2Fexample.com%2Fa+b%2F%C3%BC%3Fq%3D%C3%BC".as_bytes(),
        );
        let job = form
            .prepare(
                &options(),
                &TargetPolicy::allow_all(),
                DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            )
            .expect("valid")
            .into_meta();
        let crate::models::JobSink::Http(http) = &job.sink else {
            panic!("an http job");
        };
        assert_eq!(
            http.url.to_string(),
            "https://example.com/a%20b/%C3%BC?q=%C3%BC"
        );
    }

    #[test]
    fn flow_and_priority_go_to_the_job() {
        let form = |extra: &str| {
            JobForm::from_pairs(
                format!("method=GET&url=https%3A%2F%2Fexample.com{extra}").as_bytes(),
            )
        };
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let job = form("&flow_key=order-42")
            .prepare(&options(), &TargetPolicy::allow_all(), now)
            .expect("valid")
            .into_meta();
        assert_eq!(job.flow_key.as_ref().map(FlowKey::as_str), Some("order-42"));
        assert!(
            form("&flow_key=order-42")
                .preview()
                .contains("?_flow_key=order-42")
        );
        let job = form("&priority=7")
            .prepare(&options(), &TargetPolicy::allow_all(), now)
            .expect("valid")
            .into_meta();
        assert_eq!(job.priority, Some(7));
        let errors = form("&flow_key=A&priority=x")
            .prepare(&options(), &TargetPolicy::allow_all(), now)
            .expect_err("invalid");
        assert_eq!(
            errors.keys().copied().collect::<Vec<_>>(),
            ["flow_key", "priority"]
        );
    }

    #[test]
    fn a_time_with_its_zone_is_taken_as_it_is() {
        let form = JobForm::from_pairs(
            b"method=GET&url=https%3A%2F%2Fexample.com&repeat=interval&interval=60&until=2030-01-02T03%3A04%3A00%2B03%3A00",
        );
        // 03:04 in +03:00 is 00:04 UTC
        assert!(form.preview().contains("&_until=2030-01-02T00:04:00Z"));
        let form = JobForm::from_pairs(
            b"method=GET&url=https%3A%2F%2Fexample.com&repeat=interval&interval=60&until=2030-01-02T03%3A04",
        );
        assert!(
            form.preview().contains("&_until=2030-01-02T03:04:00Z"),
            "no zone: UTC"
        );
    }

    #[test]
    fn a_local_time_is_read_in_the_zone_of_the_browser() {
        let preview = |query: &str| {
            let form = JobForm::from_pairs(
                format!(
                    "method=GET&url=https%3A%2F%2Fexample.com&when=at&at=2030-01-02T03%3A04{query}"
                )
                .as_bytes(),
            );
            form.preview()
        };
        // Berlin is UTC+1 in January
        assert!(preview("&tz=Europe%2FBerlin").contains("?_at=2030-01-02T02:04:00Z"));
        // no zone, or one that does not exist: UTC
        for query in ["", "&tz=", "&tz=Mars%2FBase"] {
            assert!(
                preview(query).contains("?_at=2030-01-02T03:04:00Z"),
                "{query}"
            );
        }
    }

    #[test]
    fn a_time_that_the_clocks_skip_is_a_field_error() {
        // 2030-03-31: 2:00 -> 3:00 in Berlin
        let form = JobForm::from_pairs(
            b"method=GET&url=https%3A%2F%2Fexample.com&when=at&at=2030-03-31T02%3A30&tz=Europe%2FBerlin",
        );
        let (_, errors) = form.job_params();
        assert!(errors["at"].contains("clocks go forward"), "{errors:?}");
    }

    #[test]
    fn cron_runs_in_the_zone_of_the_browser() {
        let preview = |tz: &str| {
            JobForm::from_pairs(
                format!(
                    "method=GET&url=https%3A%2F%2Fexample.com&repeat=cron&cron=0+9+*+*+*&tz={tz}"
                )
                .as_bytes(),
            )
            .preview()
        };
        assert!(preview("Europe%2FBerlin").contains("&_tz=Europe/Berlin"));
        assert!(!preview("").contains("_tz"), "UTC is the default");
    }
}
