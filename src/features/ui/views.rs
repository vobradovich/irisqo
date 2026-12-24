//! What the templates show: values computed on the server; plain formatting of a
//! single field is left to the template filters in [`filters`].

use std::collections::HashMap;

use chrono::{DateTime, Utc};

use crate::{
    db::jobview::{JobStatus, JobView},
    features::{
        callbacks::{DEFAULT_RETRY, DEFAULT_TIMEOUT},
        history::JobHistoryRow,
        results::{JobResult, JobResultType, KafkaAck},
    },
    models::headers::{HIDDEN, shown_value},
    models::{CallbackMode, JobCallback, JobMeta, JobRetry, JobSink},
};

/// A header of the target's answer: the value is hidden when the name looks like a
/// credential (`set-cookie`, `x-auth-token`...). Our own forwarded headers go through
/// [`shown_value`] instead: only the open ones are shown.
pub fn mask<'a>(name: &str, value: &'a str) -> &'a str {
    let name = name.to_ascii_lowercase();
    let secret = ["auth", "token", "key", "secret", "cookie", "password"]
        .iter()
        .any(|s| name.contains(s));
    if secret && !value.is_empty() {
        HIDDEN
    } else {
        value
    }
}

/// `in 4 min`, `12 s ago`, `now`.
pub fn relative(delta_secs: i64) -> String {
    let abs = delta_secs.unsigned_abs();
    let unit = match abs {
        0 => return "now".into(),
        1..60 => format!("{abs} s"),
        60..3600 => format!("{} min", abs / 60),
        3600..86_400 => format!("{} h", abs / 3600),
        _ => format!("{} d", abs / 86_400),
    };
    if delta_secs > 0 {
        format!("in {unit}")
    } else {
        format!("{unit} ago")
    }
}

/// A duration short enough for a list: `340 ms`, `4.2 s`, `12 min`, `3.5 h`.
pub fn elapsed(secs: f64) -> String {
    match secs {
        s if s < 1.0 => format!("{:.0} ms", s * 1000.0),
        s if s < 10.0 => format!("{s:.1} s"),
        s if s < 60.0 => format!("{s:.0} s"),
        s if s < 3600.0 => format!("{:.0} min", s / 60.0),
        s => format!("{:.1} h", s / 3600.0),
    }
}

/// `+340 ms`: the time from the step before to the step at `index`, `-` for the first one.
/// The index is a reference: askama passes `loop.index0` as one.
pub fn since_previous(history: &[JobHistoryRow], index: &usize) -> String {
    index
        .checked_sub(1)
        .and_then(|previous| Some((history.get(previous)?, history.get(*index)?)))
        .map_or_else(
            || "-".to_owned(),
            // the clock may step back between two steps
            |(previous, step)| {
                let gap = (step.at - previous.at).as_seconds_f64().max(0.0);
                format!("+{}", elapsed(gap))
            },
        )
}

pub fn utc(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// `host·K7QX`: the host and the end of the instance ULID.
pub fn short_instance(instance_id: &str) -> String {
    instance_id
        .rsplit_once(':')
        .and_then(|(host, ulid)| Some((host, ulid.get(ulid.len().checked_sub(4)?..)?)))
        .map_or_else(
            || instance_id.to_owned(),
            |(host, end)| format!("{host}·{end}"),
        )
}

/// `01JC…K7Q` for a ULID.
pub fn short_id(id: &str) -> String {
    let count = id.chars().count();
    if count <= 8 {
        return id.to_owned();
    }
    let head: String = id.chars().take(4).collect();
    let tail: String = id.chars().skip(count - 3).collect();
    format!("{head}…{tail}")
}

/// Attempts a job may get: the first one and its retries.
pub fn max_attempts(retry: Option<JobRetry>) -> u32 {
    retry.map_or(1, |retry| u32::from(retry.count()) + 1)
}

pub fn retry_policy(retry: Option<JobRetry>) -> String {
    let up_to = |max: Option<u32>| max.map(|max| format!(" ≤ {max} s")).unwrap_or_default();
    match retry {
        None | Some(JobRetry::Fixed { count: 0, .. }) => "none".into(),
        Some(JobRetry::Fixed { count, delay }) => format!("fixed · {count} × {delay} s"),
        Some(JobRetry::Fibonacci {
            count,
            delay,
            max_delay,
        }) => format!("fibonacci · {count} × {delay} s{}", up_to(max_delay)),
        Some(JobRetry::Exponential {
            count,
            delay,
            max_delay,
        }) => format!("exponential · {count} × {delay} s{}", up_to(max_delay)),
    }
}

/// One of the six segments of the attempts bar of a job in a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    /// An attempt that failed and was retried.
    Retried,
    /// The attempt the job is at: drawn in the color of its status.
    Now,
    /// An attempt the retry policy still allows.
    Future,
    /// Past the last attempt the job may get: no segment.
    None,
}

impl Segment {
    pub const fn class(self) -> &'static str {
        match self {
            Self::Retried => "retried",
            Self::Now => "now",
            Self::Future => "future",
            Self::None => "none",
        }
    }
}

/// The attempt a job is at (`attempt` counts from 0) out of `max` (from [`max_attempts`]):
/// `2 / 4`, and its bar. Past `max` (retried by hand), or with `max` unknown (the job is gone),
/// the attempt alone, `5`, and no attempt to come.
pub fn attempts(attempt: i32, max: Option<u32>) -> (String, [Segment; 6]) {
    let attempt = u32::try_from(attempt).unwrap_or(0) + 1;
    match max {
        Some(max) if attempt <= max => (format!("{attempt} / {max}"), segments(attempt, max)),
        _ => (attempt.to_string(), segments(attempt, attempt)),
    }
}

/// Six segments, one per attempt: from the first, or past six the six up to the current one.
pub fn segments(attempt: u32, max: u32) -> [Segment; 6] {
    let first = attempt.saturating_sub(5).max(1);
    let last = attempt.max(max);
    std::array::from_fn(|i| {
        let n = first + u32::try_from(i).unwrap_or(0);
        if n > last {
            return Segment::None;
        }
        match n.cmp(&attempt) {
            std::cmp::Ordering::Less => Segment::Retried,
            std::cmp::Ordering::Equal => Segment::Now,
            std::cmp::Ordering::Greater => Segment::Future,
        }
    })
}

/// A job in a list.
#[derive(Debug, Clone)]
pub struct JobRowView {
    pub id: i64,
    pub status: JobStatus,
    pub method: String,
    pub url: String,
    /// `2 / 4`
    pub attempt: String,
    /// The bar of the attempts beside it.
    pub segments: [Segment; 6],
    /// `in 4 min`, `waiting 3 s`, `started 2 s ago`...
    pub due: String,
    pub due_title: String,
    /// How long the attempt that finished ran.
    pub took: Option<String>,
    pub instance_id: Option<String>,
    pub key: Option<String>,
    pub schedule_id: Option<String>,
    /// The job this one derives from; only callbacks have one today.
    pub parent_id: Option<i64>,
    /// The batch it is the callback of.
    pub callback_batch_id: Option<i64>,
    /// The batch it was created in.
    pub batch_id: Option<i64>,
}

impl JobRowView {
    pub fn new(job: &JobView, now: DateTime<Utc>) -> Self {
        let (method, url) = method_url(&job.meta.sink);
        let since = |at: DateTime<Utc>| relative((at - now).num_seconds());
        let (due, due_title) = match job.status {
            JobStatus::Scheduled | JobStatus::Retrying => job
                .scheduled_at
                .map_or_else(Default::default, |at| (since(at), utc(at))),
            JobStatus::Waiting | JobStatus::Enqueued => {
                job.enqueued_at.map_or_else(Default::default, |at| {
                    (
                        format!(
                            "waiting {}",
                            // a past `at` reads `30 s ago`; a clock a bit behind the database's is `now`
                            relative((at - now).num_seconds().min(0)).trim_end_matches(" ago")
                        ),
                        utc(at),
                    )
                })
            }
            JobStatus::Processing => job.claimed_at.map_or_else(Default::default, |at| {
                (format!("started {}", since(at)), utc(at))
            }),
            JobStatus::Completed
            | JobStatus::Failed
            | JobStatus::Cancelled
            | JobStatus::Unknown => job
                .processed_at
                .map_or_else(Default::default, |at| (since(at), utc(at))),
        };
        let (attempt, segments) = attempts(job.attempt, Some(max_attempts(job.meta.retry)));
        JobRowView {
            id: job.id,
            status: job.status,
            method,
            url,
            attempt,
            segments,
            due,
            due_title,
            took: job
                .processed_at
                .zip(job.started_at)
                .map(|(end, start)| elapsed((end - start).as_seconds_f64().max(0.0))),
            instance_id: job.instance_id.clone(),
            key: job.key.clone(),
            schedule_id: job.schedule_id.clone(),
            parent_id: job.parent_id,
            callback_batch_id: job.meta.callback_batch_id,
            batch_id: job.batch_id,
        }
    }
}

/// The bytes of a body that [`body_text`] shows.
pub const BODY_MAX: u16 = 16 * 1024;

/// Up to 16 KiB of a body, as text.
fn body_text(body: &[u8]) -> String {
    let max = usize::from(BODY_MAX);
    let shown = body.get(..max).unwrap_or(body);
    let mut text = String::from_utf8_lossy(shown).into_owned();
    if body.len() > max {
        text.push_str("\n…");
    }
    text
}

/// `shown`: the value as the page shows it.
fn sorted_headers(
    headers: Option<&HashMap<String, String>>,
    shown: for<'a> fn(&str, &'a str) -> &'a str,
) -> Vec<(String, String)> {
    let mut list: Vec<_> = headers
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), shown(k, v).to_owned()))
        .collect();
    list.sort();
    list
}

/// What a job, or each run of a schedule, sends to its target.
#[derive(Debug, Clone)]
pub struct RequestView {
    pub method: String,
    pub url: String,
    pub retry_policy: String,
    pub timeout: String,
    /// The flow the request names, if any.
    pub flow_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub body_size: usize,
    /// What is shown for a body of no bytes.
    pub no_body: &'static str,
}

impl RequestView {
    /// `body` may be only the start of a body of `body_size` bytes.
    pub fn new(
        meta: &JobMeta,
        headers: Option<&HashMap<String, String>>,
        body: &[u8],
        body_size: usize,
    ) -> Self {
        let (method, url) = method_url(&meta.sink);
        RequestView {
            method,
            url,
            retry_policy: retry_policy(meta.retry),
            timeout: match meta.timeout {
                _ if !meta.sink.takes_timeout() => "of the cluster".into(),
                Some(ms) => format!("{ms} ms"),
                None => "default".into(),
            },
            flow_key: meta.flow_key.as_ref().map(|k| k.as_str().to_owned()),
            // ours, for the target: only the open headers are shown, as in the API
            headers: sorted_headers(headers, shown_value),
            body: body_text(body),
            body_size,
            no_body: match &meta.sink {
                JobSink::Kafka(kafka) if kafka.tombstone => "null",
                JobSink::Kafka(_) | JobSink::Http(_) | JobSink::Noop => "empty",
            },
        }
    }
}

/// The method and the URL of a sink, `-` and `noop` for none.
pub fn method_url(sink: &JobSink) -> (String, String) {
    match sink {
        JobSink::Http(http) => (http.method.to_string(), http.url.to_string()),
        JobSink::Kafka(kafka) => ("-".to_owned(), kafka.url.to_string()),
        JobSink::Noop => ("-".to_owned(), "noop".to_owned()),
    }
}

#[derive(Debug, Clone)]
pub struct ResultView {
    /// `503 Service Unavailable`, `Timeout`, `Error`...
    pub title: String,
    /// The status chip: completed | failed | cancelled
    pub status: String,
    pub detail: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub body_size: usize,
    pub trace_id: Option<String>,
}

impl ResultView {
    pub fn new(result: &JobResult) -> Self {
        let (title, detail) = match &result.meta.result {
            JobResultType::Http(http) => (
                format!(
                    "{} {}",
                    http.status_code.as_u16(),
                    http.status_code.canonical_reason().unwrap_or_default()
                ),
                match &http.error {
                    Some(error) => format!("{:?} · {error}", http.version),
                    None => format!("{:?}", http.version),
                },
            ),
            JobResultType::Kafka(KafkaAck { partition, offset }) => (
                "Written".into(),
                match offset {
                    Some(offset) => format!("partition {partition} · offset {offset}"),
                    None => format!("partition {partition}"),
                },
            ),
            JobResultType::Timeout => ("Timeout".into(), String::new()),
            JobResultType::Cancelled => ("Cancelled".into(), String::new()),
            JobResultType::Error { error } => ("Error".into(), error.clone()),
            JobResultType::None => ("Done".into(), "no sink".into()),
        };
        ResultView {
            title,
            status: result.processed_status().to_owned(),
            detail,
            // the target's answer: only what looks like a credential is hidden
            headers: sorted_headers(result.headers.as_ref(), mask),
            body: body_text(&result.body),
            body_size: result.body.len(),
            trace_id: result.meta.trace_id.clone(),
        }
    }
}

/// The callback of a job: what it sends, and the jobs it made.
#[derive(Debug, Clone)]
pub struct CallbackView {
    pub url: String,
    pub method: String,
    pub mode: &'static str,
    pub types: String,
    pub retry_policy: String,
    pub timeout: String,
    pub headers: Vec<(String, String)>,
    pub jobs: Vec<JobRowView>,
}

impl CallbackView {
    /// `jobs` deliver it.
    pub fn new(
        callback: &JobCallback,
        types: String,
        jobs: &[JobView],
        now: DateTime<Utc>,
    ) -> Self {
        CallbackView {
            url: callback.url.to_string(),
            method: callback.method().to_string(),
            mode: callback.mode.as_str(),
            types,
            retry_policy: callback.retry.map_or_else(
                || format!("default ({})", retry_policy(Some(DEFAULT_RETRY))),
                |retry| retry_policy(Some(retry)),
            ),
            timeout: format!(
                "{} ms",
                callback
                    .timeout
                    .map_or(DEFAULT_TIMEOUT, std::num::NonZeroU32::get)
            ),
            headers: sorted_headers(callback.headers.as_ref(), shown_value),
            jobs: jobs.iter().map(|job| JobRowView::new(job, now)).collect(),
        }
    }
}

/// A job page.
#[derive(Debug, Clone)]
pub struct JobDetailView {
    pub row: JobRowView,
    /// The mode of the callback this job is.
    pub callback_of: Option<&'static str>,
    pub callback: Option<CallbackView>,
    pub created: String,
    pub key: String,
    pub request: RequestView,
    pub result: Option<ResultView>,
    /// The link to the trace of the last attempt, when `--trace-url` is set.
    pub trace_href: Option<String>,
    pub history: Vec<JobHistoryRow>,
    /// For a run of a schedule: the time of its rule and its full form ([`rule_time`]).
    pub rule_at: Option<(String, String)>,
    /// `(kind, text)`: `success` or `error`, after an action.
    pub notice: Option<(&'static str, String)>,
}

impl JobDetailView {
    pub fn new(
        job: &JobView,
        result: Option<&JobResult>,
        history: Vec<JobHistoryRow>,
        trace_url: Option<&str>,
        callbacks: &[JobView],
        now: DateTime<Utc>,
    ) -> Self {
        let result = result.map(ResultView::new);
        let callback = job.meta.callback.as_ref().map(|callback| {
            let types = callback.effective_types().iter().map(|t| t.as_str());
            CallbackView::new(
                callback,
                types.collect::<Vec<_>>().join(", "),
                callbacks,
                now,
            )
        });
        // a callback knows the mode it is sent in, also when its parent was deleted
        let callback_of = job.meta.callback_as.map(CallbackMode::as_str);
        let trace_href = result
            .as_ref()
            .and_then(|r| r.trace_id.as_deref())
            .zip(trace_url)
            .map(|(id, template)| template.replace("{trace_id}", id));
        let body = job.body.as_deref().unwrap_or_default();
        JobDetailView {
            row: JobRowView::new(job, now),
            callback_of,
            callback,
            created: utc(job.created_at),
            key: job.key.clone().unwrap_or_else(|| "-".into()),
            request: RequestView::new(&job.meta, job.headers.as_ref(), body, body.len()),
            result,
            trace_href,
            history,
            // the time of the rule outlives its schedule; "run now" needs the schedule to tell
            rule_at: (job.rule_at.is_some() || job.schedule_id.is_some())
                .then(|| rule_time(job.rule_at, now)),
            notice: None,
        }
    }
}

/// The time of the rule a schedule run is for, and its full form; "run now" for a run started
/// by hand.
pub fn rule_time(at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> (String, String) {
    match at {
        Some(at) => (relative((at - now).num_seconds()), utc(at)),
        None => ("run now".into(), "started by hand, not by the rule".into()),
    }
}

/// The page of the schedule `id`.
pub fn schedule_path(id: &str) -> String {
    format!(
        "/ui/schedules/{}",
        crate::features::schedules::path_segment(id)
    )
}

/// Template filters for one field: `{{ at|utc }}`, `{{ id|short_id }}`. An absent
/// value (`None`) is rendered empty, or `-` for a short instance id.
pub mod filters {
    use askama::{Result, Values};
    use chrono::{DateTime, Utc};

    /// A time, or none.
    pub trait Time {
        fn time(&self) -> Option<DateTime<Utc>>;
    }
    impl Time for DateTime<Utc> {
        fn time(&self) -> Option<DateTime<Utc>> {
            Some(*self)
        }
    }
    impl Time for Option<DateTime<Utc>> {
        fn time(&self) -> Option<DateTime<Utc>> {
            *self
        }
    }
    impl<T: Time + ?Sized> Time for &T {
        fn time(&self) -> Option<DateTime<Utc>> {
            (**self).time()
        }
    }

    /// A string, or none.
    pub trait Text {
        fn text(&self) -> Option<&str>;
    }
    impl Text for str {
        fn text(&self) -> Option<&str> {
            Some(self)
        }
    }
    impl Text for String {
        fn text(&self) -> Option<&str> {
            Some(self)
        }
    }
    impl Text for Option<String> {
        fn text(&self) -> Option<&str> {
            self.as_deref()
        }
    }
    impl<T: Text + ?Sized> Text for &T {
        fn text(&self) -> Option<&str> {
            (**self).text()
        }
    }

    /// `2026-11-04 10:46:46 UTC`
    #[askama::filter_fn]
    pub fn utc(at: impl Time, _: &dyn Values) -> Result<String> {
        Ok(at.time().map(super::utc).unwrap_or_default())
    }

    /// `host·K7QX`, `-` for none.
    #[askama::filter_fn]
    pub fn short_instance(id: impl Text, _: &dyn Values) -> Result<String> {
        Ok(id
            .text()
            .map_or_else(|| "-".to_owned(), super::short_instance))
    }

    /// `01JC…K7Q`.
    #[askama::filter_fn]
    pub fn short_id(id: impl Text, _: &dyn Values) -> Result<String> {
        Ok(super::short_id(id.text().unwrap_or_default()))
    }

    /// The page of the schedule with this id.
    #[askama::filter_fn]
    pub fn schedule_href(id: impl Text, _: &dyn Values) -> Result<String> {
        Ok(super::schedule_path(id.text().unwrap_or_default()))
    }

    /// The text, empty for none: for `title` attributes.
    #[askama::filter_fn]
    pub fn or_empty(value: impl Text, _: &dyn Values) -> Result<String> {
        Ok(value.text().unwrap_or_default().to_owned())
    }
}

#[test]
fn the_attempts_bar_shows_six_attempts_up_to_the_current_one() {
    use Segment::{Future, None, Now, Retried};
    assert_eq!(attempts(1, Some(4)).0, "2 / 4");
    // a job gone has no policy left: its attempt alone, nothing to come
    assert_eq!(
        attempts(1, Option::None),
        ("2".into(), [Retried, Now, None, None, None, None])
    );
    assert_eq!(segments(1, 1), [Now, None, None, None, None, None]);
    assert_eq!(
        segments(3, 6),
        [Retried, Retried, Now, Future, Future, Future]
    );
    assert_eq!(segments(4, 4), [Retried, Retried, Retried, Now, None, None]);
    assert_eq!(
        segments(37, 101),
        [Retried, Retried, Retried, Retried, Retried, Now]
    );
    // a manual retry goes past the policy
    assert_eq!(segments(3, 1), [Retried, Retried, Now, None, None, None]);
}

#[test]
fn elapsed_reads_in_the_unit_of_its_size() {
    assert_eq!(elapsed(0.34), "340 ms");
    assert_eq!(elapsed(4.24), "4.2 s");
    assert_eq!(elapsed(42.0), "42 s");
    assert_eq!(elapsed(720.0), "12 min");
    assert_eq!(elapsed(12_600.0), "3.5 h");
}

#[test]
fn since_previous_reads_the_gap_to_the_step_before() {
    use crate::features::history::HistoryKind;
    let step = |millis| JobHistoryRow {
        seq: 0,
        id: 1,
        attempt: 1,
        instance_id: String::new(),
        at: DateTime::UNIX_EPOCH + chrono::Duration::milliseconds(millis),
        kind: HistoryKind::Claimed,
        message: None,
    };
    let history = [step(5_000), step(5_340), step(725_340), step(725_000)];
    let gaps: Vec<_> = (0..5).map(|i| since_previous(&history, &i)).collect();
    assert_eq!(gaps, ["-", "+340 ms", "+12 min", "+0 ms", "-"]);
}

#[test]
fn relative_times() {
    assert_eq!(relative(0), "now");
    assert_eq!(relative(42), "in 42 s");
    assert_eq!(relative(-240), "4 min ago");
    assert_eq!(relative(7_200), "in 2 h");
    assert_eq!(relative(-200_000), "2 d ago");
}

#[test]
fn short_ids() {
    assert_eq!(
        short_instance("api-7f9c:01JC8ZQ4V7M3N2K5R6T8W9XK7Q"),
        "api-7f9c·XK7Q"
    );
    assert_eq!(short_id("01JC8ZQ4V7M3N2K5R6T8W9XK7Q"), "01JC…K7Q");
    assert_eq!(
        max_attempts(Some(JobRetry::Fixed { count: 3, delay: 5 })),
        4
    );
}

#[test]
fn a_waiting_job_reads_how_long_it_waits() {
    let now = Utc::now();
    let row = |at: DateTime<Utc>| {
        let job = JobView {
            id: 1,
            meta: crate::models::JobMeta::default(),
            headers: None,
            body: None,
            schedule_id: None,
            parent_id: None,
            batch_id: None,
            key: None,
            created_at: now,
            status: JobStatus::Waiting,
            attempt: 0,
            status_at: Some(at),
            scheduled_at: None,
            enqueued_at: Some(at),
            claimed_at: None,
            instance_id: None,
            processed_at: None,
            started_at: None,
            rule_at: None,
        };
        JobRowView::new(&job, now).due
    };
    assert_eq!(row(now - chrono::TimeDelta::seconds(30)), "waiting 30 s");
    assert_eq!(row(now + chrono::TimeDelta::seconds(1)), "waiting now");
}

#[test]
fn a_schedule_path_holds_the_id_as_one_segment() {
    for (id, path) in [
        ("nightly", "/ui/schedules/nightly"),
        ("a b/c?d", "/ui/schedules/a%20b%2Fc%3Fd"),
        ("1+1%", "/ui/schedules/1%2B1%25"),
        ("отчёт", "/ui/schedules/%D0%BE%D1%82%D1%87%D1%91%D1%82"),
    ] {
        assert_eq!(schedule_path(id), path, "{id}");
    }
}
