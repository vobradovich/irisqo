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
use url::{Position, form_urlencoded};

use super::views::method_url;
use crate::{
    features::schedules::{JobSchedule, ScheduleRule},
    handlers::{http::prepare_job, job_request::JobRequest},
    models::{
        HttpMeta, JobCallback, JobMeta, JobRetry, JobSink, KafkaMeta, NewJob, ParamError,
        ScheduleCreate, TargetPolicy, WorkerOptions,
        headers::{HIDDEN, is_reserved_header, shown_value},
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

/// What a form of a stored request keeps from it: the form shows neither the values of hidden
/// headers nor the callback.
pub struct Source {
    /// The URL of the request: hidden values go only to its origin.
    url: String,
    headers: HashMap<String, String>,
    /// `None` for a body that is not text: the form cannot show it, so it never keeps it.
    body: Option<String>,
    callback: Option<JobCallback>,
}

impl Source {
    pub fn new(
        meta: JobMeta,
        headers: Option<HashMap<String, String>>,
        body: Option<&[u8]>,
    ) -> Self {
        Source {
            url: method_url(&meta.sink).1,
            headers: headers.unwrap_or_default(),
            body: String::from_utf8(body.unwrap_or_default().to_vec()).ok(),
            callback: meta.callback,
        }
    }

    /// The job of the form with the callback of its source, which the form has no fields for.
    pub fn apply(source: Option<Self>, mut job: NewJob) -> NewJob {
        let Some(Source {
            url: _,
            headers: _,
            body: _,
            callback,
        }) = source
        else {
            return job;
        };
        match &mut job {
            NewJob::Job(job) => job.meta.callback = callback,
            NewJob::Schedule(schedule) => schedule.meta.callback = callback,
        }
        job
    }
}

/// What a form starts from (its hidden fields `clone_of`, `schedule_of`, `zone`, `version`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormSource {
    New,
    /// The job cloned: its hidden header values and its callback are kept.
    Clone(i64),
    /// The schedule changed: its times are in its `zone`, and a declaration other than `version`
    /// (one changed since the form was opened) is not overwritten.
    Edit {
        id: String,
        zone: String,
        version: String,
    },
    /// Fields that name no source: a `clone_of` that is not an id, or both kinds.
    Invalid,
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
    pub source: FormSource,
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
            interval: "60".into(),
            cron: "*/15 * * * * *".into(),
            until: String::new(),
            tz: String::new(),
            retry: "exponential".into(),
            retry_count: "5".into(),
            retry_delay: "1".into(),
            retry_max_delay: String::new(),
            timeout: String::new(),
            key: String::new(),
            flow_key: String::new(),
            priority: String::new(),
            source: FormSource::New,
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
        let (mut clone_of, mut schedule_of, mut zone, mut version) =
            (String::new(), String::new(), String::new(), String::new());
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
                "clone_of" => clone_of = value,
                "schedule_of" => schedule_of = value,
                "zone" => zone = value,
                "version" => version = value,
                "op" => op = value,
                "index" => index = value,
                _ => {}
            }
        }
        form.method = one_of(form.method.to_uppercase(), &METHODS);
        form.when = one_of(form.when, &["now", "delay", "at"]);
        form.repeat = one_of(form.repeat, &["once", "interval", "cron"]);
        form.retry = one_of(form.retry, &["none", "fixed", "fibonacci", "exponential"]);
        form.source = match (clone_of.is_empty(), schedule_of.is_empty()) {
            (true, true) => FormSource::New,
            (false, true) => clone_of
                .parse()
                .map_or(FormSource::Invalid, FormSource::Clone),
            // the key of a schedule changed is its id: the version checked is of this one
            (true, false) => {
                form.key.clone_from(&schedule_of);
                FormSource::Edit {
                    id: schedule_of,
                    zone,
                    version,
                }
            }
            (false, false) => FormSource::Invalid,
        };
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
        let zone = JobSchedule::zone(self.zone().trim());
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
            "cron" => params.push(("_cron", self.cron.trim().to_owned())),
            _ => {}
        }
        // a changed schedule keeps its zone, an interval one too
        let zoned = self.repeat == "cron"
            || (self.repeat == "interval" && matches!(self.source, FormSource::Edit { .. }));
        if zoned && zone != TimeZone::UTC {
            params.push(("_tz", JobSchedule::zone_name(&zone).to_owned()));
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
        // as typed: a key with a space is refused, not changed
        if !self.key.is_empty() {
            params.push(("_key", self.key.clone()));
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
            Ok(NewJob::Schedule(mut schedule)) if errors.is_empty() => {
                // the upsert checks it: a schedule changed since is not overwritten
                if let FormSource::Edit { version, .. } = &self.source {
                    schedule.expected_version = Some(version.clone());
                }
                Ok(NewJob::Schedule(schedule))
            }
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

    /// The zone the times of the form are in: the schedule's when one is changed, the browser's
    /// otherwise.
    fn zone(&self) -> &str {
        match &self.source {
            FormSource::Edit { zone, .. } => zone,
            FormSource::New | FormSource::Clone(_) | FormSource::Invalid => &self.tz,
        }
    }

    /// The title of the page: what the form does.
    pub fn title(&self) -> String {
        match &self.source {
            FormSource::Clone(id) => format!("Clone job {id}"),
            FormSource::Edit { id, .. } => format!("Change schedule {id}"),
            FormSource::New | FormSource::Invalid => "New job".into(),
        }
    }

    /// The form filled with a stored request, a hidden header value shown hidden
    /// ([`JobForm::with_source`]); what the form cannot show of it otherwise.
    pub fn of_request(
        meta: &JobMeta,
        headers: Option<&HashMap<String, String>>,
        body: &[u8],
    ) -> Result<Self, &'static str> {
        // every field is named: a new one is either in the form or left out here on purpose
        let JobMeta {
            sink,
            retry,
            timeout,
            flow_key,
            priority,
            // a new request, a new trace
            traceparent: _,
            tracestate: _,
            // no fields in the form: the source keeps it (`Source::apply`)
            callback: _,
            // a clone of a callback is a job of its own
            callback_as: _,
            callback_batch_id: _,
        } = meta;
        let mut form = JobForm {
            body: String::from_utf8(body.to_vec())
                .ok()
                // a browser sends NUL as U+FFFD
                .filter(|body| !body.contains('\0'))
                .ok_or("a body that is not text")?,
            ..JobForm::default()
        };
        match sink {
            JobSink::Noop => form.url = "noop://clone".into(),
            JobSink::Http(HttpMeta { method, url }) => {
                form.method = METHODS
                    .iter()
                    .find(|m| **m == method.as_str())
                    .ok_or("a method the form has not")?
                    .to_string();
                form.url = url.to_string();
            }
            // a cleared field is an empty body: the clone would be another message
            JobSink::Kafka(KafkaMeta {
                url: _,
                tombstone: true,
            }) => return Err("a tombstone"),
            JobSink::Kafka(KafkaMeta {
                url,
                tombstone: false,
            }) => form.url = url.to_string(),
        }
        // none is none, not the default of a new form
        form.content_type = String::new();
        let mut rows = Vec::new();
        for (name, value) in headers.into_iter().flatten() {
            let lower = name.to_ascii_lowercase();
            if lower == "content-type" {
                form.content_type.clone_from(value);
            } else if !is_reserved_header(&lower) {
                // the ones of a callback (`irisqo-*`) are not the request of a job
                rows.push(HeaderRow {
                    name: name.clone(),
                    value: shown_value(&lower, value).to_owned(),
                });
            }
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        form.headers = rows;
        // no retry keeps the defaults of the fields: they show when a policy is picked
        let (retry_name, count_delay, max_delay) = match *retry {
            None => ("none", None, None),
            Some(JobRetry::Fixed { count, delay }) => ("fixed", Some((count, delay)), None),
            Some(JobRetry::Fibonacci {
                count,
                delay,
                max_delay,
            }) => ("fibonacci", Some((count, delay)), max_delay),
            Some(JobRetry::Exponential {
                count,
                delay,
                max_delay,
            }) => ("exponential", Some((count, delay)), max_delay),
        };
        form.retry = retry_name.into();
        if let Some((count, delay)) = count_delay {
            form.retry_count = count.to_string();
            form.retry_delay = delay.to_string();
        }
        form.retry_max_delay = max_delay.map(|s| s.to_string()).unwrap_or_default();
        form.timeout = timeout.map(|ms| ms.to_string()).unwrap_or_default();
        form.flow_key = flow_key
            .as_ref()
            .map(|key| key.as_str().to_owned())
            .unwrap_or_default();
        form.priority = priority.map(|p| p.to_string()).unwrap_or_default();
        Ok(form)
    }

    /// The declaration of a schedule in its form, at the version it was read at: the same values
    /// declare it unchanged.
    pub fn of_schedule(declaration: &ScheduleCreate) -> Result<Self, &'static str> {
        let ScheduleCreate {
            key,
            schedule: JobSchedule { rule, tz, until },
            start_at,
            delay,
            meta,
            headers,
            body,
            expected_version,
        } = declaration;
        let mut form =
            Self::of_request(meta, headers.as_ref(), body.as_deref().unwrap_or_default())?;
        let local = |at: DateTime<Utc>| {
            jiff::Timestamp::from_second(at.timestamp())
                .map(|t| tz.to_datetime(t).strftime(DATETIME_FORMATS[1]).to_string())
                .unwrap_or_else(|_| at.to_rfc3339())
        };
        form.key = key.clone().map(String::from).unwrap_or_default();
        form.source = FormSource::Edit {
            id: form.key.clone(),
            zone: JobSchedule::zone_name(tz).to_owned(),
            version: expected_version.clone().unwrap_or_default(),
        };
        match rule {
            ScheduleRule::Interval(secs) => {
                form.repeat = "interval".into();
                form.interval = secs.to_string();
            }
            ScheduleRule::Cron(cron) => {
                form.repeat = "cron".into();
                form.cron.clone_from(cron);
            }
        }
        form.until = until.map(local).unwrap_or_default();
        (form.when, form.at, form.delay) = match (start_at, delay) {
            (Some(at), _) => ("at".into(), local(*at), String::new()),
            (None, Some(delay)) => ("delay".into(), String::new(), delay.secs().to_string()),
            (None, None) => ("now".into(), String::new(), String::new()),
        };
        Ok(form)
    }

    /// The form with its source's values: `••••` of a header, only for the origin of the source's
    /// URL (a secret goes nowhere else), and the body when only the browser's CRLF differ.
    pub fn with_source(&self, source: &Source) -> Self {
        let mut form = self.clone();
        // an URL of its own scheme (`kafka`) has no origin that equals another: all before the query is compared
        let same_origin = matches!(
            (url::Url::parse(form.url.trim()), url::Url::parse(&source.url)),
            (Ok(a), Ok(b)) if a.origin() == b.origin()
                || !a.origin().is_tuple() && a[..Position::AfterPath] == b[..Position::AfterPath]
        );
        for row in &mut form.headers {
            if same_origin
                && row.value.trim() == HIDDEN
                && let Some(value) = source
                    .headers
                    .iter()
                    .find_map(|(n, v)| n.eq_ignore_ascii_case(row.name.trim()).then_some(v))
            {
                row.value.clone_from(value);
            }
        }
        if let Some(body) = &source.body
            && form.body.replace("\r\n", "\n") == body.replace("\r\n", "\n")
        {
            form.body.clone_from(body);
        }
        form
    }

    /// A header value still shown hidden: one that no source gives.
    pub fn hides_a_value(&self) -> bool {
        self.headers.iter().any(|row| row.value.trim() == HIDDEN)
    }

    /// The hidden fields of the source, as `from_pairs` reads them back.
    pub fn source_fields(&self) -> Vec<(&'static str, String)> {
        match &self.source {
            FormSource::New | FormSource::Invalid => Vec::new(),
            FormSource::Clone(id) => vec![("clone_of", id.to_string())],
            FormSource::Edit { id, zone, version } => vec![
                ("schedule_of", id.clone()),
                ("zone", zone.clone()),
                ("version", version.clone()),
            ],
        }
    }

    /// The hint of a time field: the zone it is read in.
    pub fn zone_hint(&self) -> String {
        match &self.source {
            FormSource::Edit { zone, .. } => format!("In the time zone of the schedule, {zone}."),
            FormSource::New | FormSource::Clone(_) | FormSource::Invalid => {
                "In the time zone of your browser, UTC when it is not known.".into()
            }
        }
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
        // the version of a schedule changed is no field of its own
        "form" | "version" => "form",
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
                format!("method=GET&url=https%3A%2F%2Fexample.com&retry=none{extra}").as_bytes(),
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

    fn prepared(form: &JobForm) -> NewJob {
        form.prepare(
            &options(),
            &TargetPolicy::allow_all(),
            DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        )
        .expect("valid")
    }

    #[test]
    fn a_form_of_a_job_makes_the_same_job_and_keeps_its_hidden_values_only_for_its_origin() {
        let job = prepared(&JobForm::from_pairs(
            b"method=PUT&url=https%3A%2F%2Fexample.com%2Fhook&body=a%0Ab&header_name=Authorization&header_value=Bearer+x&header_name=x-trace&header_value=1&retry=exponential&retry_count=3&retry_delay=2&retry_max_delay=60&timeout=2000&flow_key=orders&priority=5",
        ))
        .into_job()
        .expect("a job");
        let source = Source::new(job.meta.clone(), job.headers.clone(), Some(&job.body));
        let shown =
            JobForm::of_request(&job.meta, job.headers.as_ref(), &job.body).expect("a text body");
        assert!(
            !shown.headers.iter().any(|h| h.value.contains("Bearer")),
            "{shown:?}"
        );
        // the browser sends the line ends of a textarea as CRLF
        let sent = JobForm {
            body: shown.body.replace('\n', "\r\n"),
            ..shown.clone()
        };
        let again = prepared(&sent.with_source(&source))
            .into_job()
            .expect("a job");
        assert_eq!(again.meta, job.meta);
        assert_eq!(again.headers, job.headers);
        assert_eq!(again.body, job.body);
        let elsewhere = JobForm {
            url: "https://example.org/hook".into(),
            ..shown
        };
        assert!(elsewhere.with_source(&source).hides_a_value());
    }

    #[test]
    fn a_form_names_no_source_a_job_a_schedule_or_an_invalid_one_by_its_hidden_fields() {
        let source = |query: &str| JobForm::from_pairs(query.as_bytes()).source;
        assert_eq!(source(""), FormSource::New);
        assert_eq!(source("clone_of=7"), FormSource::Clone(7));
        assert_eq!(
            source("schedule_of=daily&zone=Europe%2FBerlin&version=v"),
            FormSource::Edit {
                id: "daily".into(),
                zone: "Europe/Berlin".into(),
                version: "v".into(),
            }
        );
        for query in ["clone_of=abc", "clone_of=7&schedule_of=daily"] {
            assert_eq!(source(query), FormSource::Invalid, "{query}");
        }
    }

    #[test]
    fn a_form_of_a_job_takes_neither_a_body_that_is_not_text_nor_a_method_it_has_not() {
        let job = prepared(&JobForm::from_pairs(b"url=https%3A%2F%2Fexample.com"))
            .into_job()
            .expect("a job");
        for body in [&[0xff, 0xfe][..], b"a\0b"] {
            assert_eq!(
                JobForm::of_request(&job.meta, None, body).err(),
                Some("a body that is not text")
            );
        }
        let mut meta = job.meta.clone();
        if let JobSink::Http(http) = &mut meta.sink {
            http.method = Method::HEAD;
        }
        assert_eq!(
            JobForm::of_request(&meta, None, b"").err(),
            Some("a method the form has not")
        );
    }

    #[test]
    fn a_form_of_a_schedule_declares_it_unchanged_in_its_zone() {
        let declare = |query: &str| {
            prepared(&JobForm::from_pairs(query.as_bytes()))
                .into_schedule()
                .expect("a schedule")
        };
        for query in [
            "url=https%3A%2F%2Fexample.com&key=daily&repeat=cron&cron=0+9+*+*+*&tz=Europe%2FBerlin&when=at&at=2030-01-02T03%3A04&until=2031-01-02T03%3A04%3A05&header_name=authorization&header_value=x",
            "url=https%3A%2F%2Fexample.com&key=often&repeat=interval&interval=60&when=delay&delay=30&body=hi&content_type=&retry=none",
        ] {
            let schedule = ScheduleCreate {
                expected_version: Some("v".into()),
                ..declare(query)
            };
            // another browser, in another zone
            let form = JobForm {
                tz: "Asia/Tokyo".into(),
                ..JobForm::of_schedule(&schedule).expect("a form")
            }
            .with_source(&Source::new(
                schedule.meta.clone(),
                schedule.headers.clone(),
                schedule.body.as_deref(),
            ));
            let sent = form_query(&form);
            assert_eq!(JobForm::from_pairs(&sent).source, form.source, "{query}");
            assert_eq!(
                declare(&String::from_utf8_lossy(&sent)),
                schedule,
                "{query}"
            );
        }
    }

    /// The fields of the form as the browser sends them.
    fn form_query(form: &JobForm) -> Vec<u8> {
        let mut query = form_urlencoded::Serializer::new(String::new());
        for (name, value) in [
            ("method", &form.method),
            ("url", &form.url),
            ("content_type", &form.content_type),
            ("body", &form.body),
            ("when", &form.when),
            ("delay", &form.delay),
            ("at", &form.at),
            ("repeat", &form.repeat),
            ("interval", &form.interval),
            ("cron", &form.cron),
            ("until", &form.until),
            ("tz", &form.tz),
            ("retry", &form.retry),
            ("retry_count", &form.retry_count),
            ("retry_delay", &form.retry_delay),
            ("retry_max_delay", &form.retry_max_delay),
            ("timeout", &form.timeout),
            ("key", &form.key),
            ("flow_key", &form.flow_key),
            ("priority", &form.priority),
        ] {
            query.append_pair(name, value);
        }
        for (name, value) in form.source_fields() {
            query.append_pair(name, &value);
        }
        for row in &form.headers {
            query.append_pair("header_name", &row.name);
            query.append_pair("header_value", &row.value);
        }
        query.finish().into_bytes()
    }
}
