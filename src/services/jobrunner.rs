use crate::models::{CallbackMode, SigningKeys};
use crate::{
    db::{self, pool::Operation},
    features::{
        self,
        callbacks::JobOutcome,
        results::{self, JobResult, is_retryable_status},
    },
    models::{
        AppState, Error, JobCreate, JobEntry, JobMeta, JobRetry, JobRow, JobSink, JobWithAttempt,
        LARGE_RESPONSE, targets,
    },
    otel::{
        self, HeaderInjector,
        metrics::{Active, metrics},
    },
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use hyper::body::Body;
use hyper::header::HeaderValue;
use opentelemetry::{
    Context, KeyValue, global,
    trace::{SpanKind, TraceContextExt},
};
use sqlx::{Connection, PgConnection};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::time;
use tracing::{Instrument, field::Empty};
#[allow(unused_imports)]
use tracing::{debug, error, info, warn};
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// Final result of a job attempt, to be written to `processed`.
#[derive(Debug)]
pub struct Completion {
    pub job_id: i64,
    pub schedule_id: Option<String>,
    /// The time of the schedule's run (`jobs.scheduled_at`): it tells `advance` a used slot.
    pub scheduled_at: Option<DateTime<Utc>>,
    pub result: JobResult,
    /// The callback this outcome makes, built with the outcome and written with it.
    pub callback: Option<Box<JobCreate>>,
    /// The flow whose place the job frees.
    pub flow_key: Option<String>,
}

impl Completion {
    /// What `processed_many` writes. A fn, not a closure: the completer's future stays `Send`.
    fn row(&self) -> (i64, &JobResult, Option<&JobCreate>) {
        (self.job_id, &self.result, self.callback.as_deref())
    }

    fn entry(&self) -> JobEntry {
        JobEntry {
            id: self.job_id,
            attempt: self.result.attempt,
        }
    }
}

/// Another attempt of a job, to be written back to the queue.
#[derive(Debug)]
pub struct Retry {
    pub entry: JobEntry,
    /// `None`: at once (`enqueued`, or `waiting` for a job of a flow); otherwise `scheduled` at this time.
    pub at: Option<DateTime<Utc>>,
    pub message: String,
    /// The flow whose place the job frees.
    pub flow_key: Option<String>,
}

/// How a job attempt ends; [`complete`] writes it.
#[derive(Debug)]
pub enum Outcome {
    Done(Completion),
    Retry(Retry),
}

impl Outcome {
    /// The bytes of the response body it carries.
    #[must_use]
    pub fn body_len(&self) -> usize {
        match self {
            Self::Done(completion) => completion.result.body.len(),
            Self::Retry(_) => 0,
        }
    }

    /// Writing it enqueues a callback. A freed flow place wakes the loader from the promoter.
    #[must_use]
    pub fn wakes(&self) -> bool {
        match self {
            Self::Done(completion) => completion.callback.is_some(),
            Self::Retry(_) => false,
        }
    }
}

/// Runs a job and writes its outcome right away.
pub async fn job_run(app_state: &AppState, job_with_attempt: JobWithAttempt) {
    let outcome = job_execute(app_state, job_with_attempt).await;
    complete(app_state, vec![outcome]).await;
}

/// Runs a job attempt and returns its outcome, a final result or a retry, for [`complete`]
/// (so that the outcomes are written in batches; one above [`LARGE_RESPONSE`] its worker writes).
///
/// The attempt is a `job.run` span, a child of the request that created the job
/// (`meta.traceparent`), so retries are siblings. A schedule run instead starts its
/// own trace with a link to that request: a schedule would grow one trace forever.
pub async fn job_execute(app_state: &AppState, job_with_attempt: JobWithAttempt) -> Outcome {
    let meta = &job_with_attempt.job.meta;
    let span = tracing::info_span!(
        target: otel::TRACING_TARGET,
        "job.run",
        otel.name = "job.run",
        otel.kind = ?SpanKind::Consumer,
        otel.status_code = Empty,
        job.id = job_with_attempt.job.id,
        job.attempt = job_with_attempt.attempt,
        job.schedule_id = job_with_attempt.job.schedule_id.as_deref(),
        job.outcome = Empty,
    );
    let request =
        otel::context_from_trace_headers(meta.traceparent.as_deref(), meta.tracestate.as_deref());
    let parent = if job_with_attempt.job.schedule_id.is_some() {
        let link = request.span().span_context().clone();
        if link.is_valid() {
            span.add_link(link);
        }
        Context::new()
    } else {
        request
    };
    _ = span
        .set_parent(parent)
        .inspect_err(|err| debug!("job.run set_parent error {:?}", err));
    let metrics = metrics();
    let in_flight = Active::new(&metrics.jobs_in_flight, Vec::new());
    let start = Instant::now();
    let outcome = job_attempt(app_state, job_with_attempt)
        .instrument(span.clone())
        .await;
    drop(in_flight);
    let status = match &outcome {
        Outcome::Done(completion) => completion.result.processed_status(),
        Outcome::Retry(_) => "retry",
    };
    metrics.job_attempt_duration.record(
        start.elapsed().as_secs_f64(),
        &[KeyValue::new("job.outcome", status)],
    );
    span.record("job.outcome", status);
    span.record(
        "otel.status_code",
        if status == "completed" { "OK" } else { "ERROR" },
    );
    outcome
}

/// Runs inside the span of the attempt: its trace and span are kept in the result.
async fn job_attempt(app_state: &AppState, job_with_attempt: JobWithAttempt) -> Outcome {
    let instance_id = &app_state.instance_id;
    let JobWithAttempt { mut job, attempt } = job_with_attempt;
    let entry = JobEntry {
        id: job.id,
        attempt,
    };
    let job_id = job.id;
    debug!({ instance_id, job_id, attempt }, "==> run");
    let job_result = match job.meta.sink {
        JobSink::Noop => Ok(JobResult::none(attempt)),
        JobSink::Http(_) => job_run_http(app_state, &mut job, attempt).await,
    };
    let mut result = match job_result {
        Ok(result) => result,
        Err(err) => match retry_or_error(instance_id, entry, &job.meta, err) {
            Ok(retry) => return Outcome::Retry(retry),
            Err(err) => {
                let result = JobResult::failed(attempt, err);
                warn!({ instance_id, job_id }, "====> job failed={:?}", &result.meta);
                result
            }
        },
    };
    let span = tracing::Span::current();
    result.traced(otel::span_ids(&span));
    // the callback goes on the attempt's trace and sampling flag, once the result is complete
    let callback = job.meta.callback.as_ref().and_then(|_| {
        let trace = otel::span_traceparent(&span);
        JobOutcome::of(&job, &result, trace)
            .callback(app_state.options.public_url.as_ref())
            .map(Box::new)
    });
    Outcome::Done(Completion {
        job_id,
        flow_key: job
            .meta
            .flow_key
            .as_ref()
            .map(|key| key.as_str().to_owned()),
        schedule_id: job.schedule_id,
        scheduled_at: job.scheduled_at,
        result,
        callback,
    })
}

/// Max response bytes one statement writes: sqlx holds two more copies of them meanwhile.
const STATEMENT_BYTES: usize = 16 * 1024 * 1024;

/// Pauses between repeats of a failed write: 250 ms doubling, 30 s in all besides the attempts,
/// each within `DB_DEADLINE` (the lease is renewed meanwhile).
fn write_pauses() -> impl Iterator<Item = Duration> {
    (0..7).map(|i| Duration::from_millis(250 << i))
}

/// Repeats a write that failed with a transient database error, after each of the `pauses`.
async fn write_with_retry<T, F, Fut>(
    pauses: impl IntoIterator<Item = Duration>,
    mut write: F,
) -> Result<T, Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Error>>,
{
    for pause in pauses {
        match write().await {
            Err(err) if err.is_transient() => {
                warn!("write failed, again in {pause:?}: {err:?}");
                time::sleep(pause).await;
            }
            result => return result,
        }
    }
    write().await
}

/// Writes the outcomes: one statement for all retries, one for the final results of plain jobs per
/// [`STATEMENT_BYTES`] of bodies, a transaction per scheduled job (its result and next run atomically).
pub async fn complete(app_state: &AppState, outcomes: Vec<Outcome>) {
    let instance_id = &app_state.instance_id;
    let wakes = outcomes.iter().any(Outcome::wakes);
    let pool = &app_state.service_pool;
    let (mut plain, mut scheduled) = (Vec::with_capacity(outcomes.len()), Vec::new());
    let mut retries = db::jobqueue::Retries::default();
    // every outcome frees its flow place
    let mut freed: Vec<String> = Vec::new();
    for outcome in outcomes {
        match outcome {
            Outcome::Done(mut completion) => {
                freed.extend(completion.flow_key.take());
                if completion.schedule_id.is_some() {
                    scheduled.push(completion);
                } else {
                    plain.push(completion);
                }
            }
            Outcome::Retry(retry) => {
                freed.extend(retry.flow_key);
                retries.push(retry.entry, retry.at, retry.message);
            }
        }
    }
    // a callback of a flow enters `waiting`
    freed.extend(
        plain
            .iter()
            .chain(&scheduled)
            .filter_map(|c| c.callback.as_ref()?.meta.flow_key.as_ref())
            .map(|key| key.as_str().to_owned()),
    );
    if !retries.is_empty() {
        let total = retries.len() as u64;
        _ = write_with_retry(write_pauses(), || {
            pool.run(Operation::WriteRetries, async |conn| {
                db::jobqueue::retry_many(conn, instance_id, &retries).await
            })
        })
        .await
        .inspect(|&affected| {
            if affected < total {
                warn!({ instance_id, total, affected }, "some jobs are not locked by this attempt, skip retry");
            }
        })
        .inspect_err(|err| error!({ instance_id, total }, "db::jobqueue::retry_many error {:?}", err));
        // given up or not, each group frees its jobs now: a hung write renews no other lease
        app_state.held.remove(retries.entries());
    }
    while !plain.is_empty() {
        // freed once written, not with the last statement
        let statement: Vec<_> = plain.drain(..statement_len(&plain)).collect();
        write_results(app_state, &statement).await;
    }
    for completion in &scheduled {
        let job_id = completion.job_id;
        _ = write_with_retry(write_pauses(), || {
            pool.run(Operation::WriteScheduledResult, async |conn| {
                let written = processed_scheduled(&mut *conn, instance_id, completion).await;
                shrink_after(conn, completion.result.body.len());
                written
            })
        })
        .await
        .inspect_err(|err| error!({ instance_id, job_id }, "processed error {:?}", err));
        app_state.held.remove([completion.entry()]);
    }
    // off the path of the next results
    if !freed.is_empty() {
        app_state.wake_promoter(freed);
    }
    if wakes {
        app_state.wake.notify_one();
    }
}

/// The leading results that one statement writes: up to [`STATEMENT_BYTES`] of bodies, the first
/// even above it.
fn statement_len(plain: &[Completion]) -> usize {
    let mut bytes = 0;
    plain
        .iter()
        .position(|c| {
            bytes += c.result.body.len();
            bytes > STATEMENT_BYTES
        })
        .map_or(plain.len(), |len| len.max(1))
}

/// Writes the final results of plain jobs in one statement.
async fn write_results(app_state: &AppState, plain: &[Completion]) {
    let instance_id = &app_state.instance_id;
    let total = plain.len() as u64;
    let body_bytes = plain.iter().map(|c| c.result.body.len()).sum();
    _ = write_with_retry(write_pauses(), || {
        app_state.service_pool.run(Operation::WriteResults, async |conn| {
            let written =
                results::processed_many(&mut *conn, plain.iter().map(Completion::row), instance_id)
                    .await;
            shrink_after(conn, body_bytes);
            written
        })
    })
    .await
    .inspect(|&affected| {
        if affected < total {
            // The lock was lost (lock expired, instance expired, job deleted)
            warn!({ instance_id, total, affected }, "some jobs are not locked by this attempt, skip");
        }
    })
    .inspect_err(|err| {
        error!({ instance_id, total }, "results::processed_many error {:?}", err);
    });
    app_state.held.remove(plain.iter().map(Completion::entry));
}

/// sqlx keeps the buffers of a connection as large as its largest message, for the life of the
/// connection: after a write of more than [`LARGE_RESPONSE`] of bodies they go back to their usual size.
fn shrink_after(conn: &mut PgConnection, body_bytes: usize) {
    if body_bytes > LARGE_RESPONSE {
        conn.shrink_buffers();
    }
}

/// Calls the target of the job. The body of the row is taken out: the one buffer is signed and
/// sent.
async fn job_run_http(
    app_state: &AppState,
    job: &mut JobRow,
    attempt: i32,
) -> Result<JobResult, Error> {
    let job_id = job.id;
    // jobs stored before the limit existed may carry a bigger timeout
    let options = &app_state.options.worker;
    let timeout_ms = job
        .meta
        .timeout
        .unwrap_or(options.timeout)
        .min(options.max_timeout);
    let delivery = job.meta.callback_as;
    let (mut req, body) = job.take_request()?;
    // the time and the signature are of this attempt, over the body as it is sent
    let timestamp = Utc::now().timestamp();
    let keys = options.signing_keys.as_ref();
    let headers = req.headers_mut();
    // every mode is named: a new one decides its headers and its signature
    match delivery {
        Some(CallbackMode::Webhook) => {
            // a webhook has the headers of the standard and none of ours
            if let Some(key) = job.key.as_deref() {
                add_webhook_headers(headers, key, timestamp, &body, keys);
            }
        }
        None | Some(CallbackMode::Relay) => {
            add_delivery_headers(headers, job, attempt, timestamp, &body, keys);
        }
    }
    let mut attrs = client_attrs(req.method(), req.uri());
    let span = tracing::info_span!(
        target: otel::TRACING_TARGET,
        "HTTP request",
        otel.name = otel::method_label(req.method()),
        otel.kind = ?SpanKind::Client,
        otel.status_code = Empty,
        http.request.method = %req.method(),
        url.scheme = req.uri().scheme_str().unwrap_or_default(),
        server.address = req.uri().host().unwrap_or_default(),
        server.port = req.uri().port_u16(),
        http.response.status_code = Empty,
        http.response.body.size = Empty,
        exception.message = Empty,
    );
    // The receiver continues the trace: traceparent/tracestate of this client span
    global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&span.context(), &mut HeaderInjector(req.headers_mut()));
    });
    // Call: the timeout covers the whole exchange, including reading the body
    let call = async {
        // an IP in the URL is not resolved, so it is checked here (names: models::targets)
        if let Some(host) = req.uri().host()
            && let Err(detail) = app_state.targets.check_host(host)
        {
            return Err(Error::BlockedTarget(format!("{host} {detail}")));
        }
        let response = app_state.client.request(req).await.map_err(|err| {
            match targets::blocked_target(&err) {
                Some(blocked) => Error::BlockedTarget(blocked.to_string()),
                None => Error::HyperClientError(err),
            }
        })?;
        debug!({ instance_id = app_state.instance_id, job_id }, "====> response={:?}", response);
        // StatusCode
        let status_code: hyper::StatusCode = response.status();
        let version: hyper::Version = response.version();
        // Headers
        let mut header_hashmap = HashMap::new();
        for (k, v) in response.headers() {
            if let Ok(val) = v.to_str() {
                header_hashmap.insert(k.to_string(), val.to_owned());
            }
        }
        // Body
        let body = read_limited(response.into_body(), options.max_response_size).await?;
        Ok::<_, Error>((status_code, version, header_hashmap, body))
    };
    let start = Instant::now();
    // '?': timeout; the block yields the request/body result
    let exchange = async { time::timeout(Duration::from_millis(timeout_ms.into()), call).await? }
        .instrument(span.clone())
        .await;
    match &exchange {
        Ok((status_code, _, _, body)) => {
            attrs.push(KeyValue::new(
                "http.response.status_code",
                i64::from(status_code.as_u16()),
            ));
            if !status_code.is_success() {
                attrs.push(KeyValue::new("error.type", status_code.as_str().to_owned()));
            } else if matches!(body, ResponseBody::TooLarge { .. }) {
                attrs.push(KeyValue::new("error.type", "response_too_large"));
            }
        }
        Err(err) => attrs.push(KeyValue::new("error.type", error_type(err))),
    }
    metrics()
        .http_client_duration
        .record(start.elapsed().as_secs_f64(), &attrs);
    let (status_code, version, header_hashmap, body) = exchange.inspect_err(|err| {
        span.record("otel.status_code", "ERROR");
        span.record("exception.message", tracing::field::display(err));
    })?;
    // i64: unsigned values are exported as strings
    span.record("http.response.status_code", i64::from(status_code.as_u16()));
    // a body over the limit is not kept: the result has the status and the headers only
    let (bytes, too_large) = match body {
        ResponseBody::Whole(bytes) => {
            span.record(
                "http.response.body.size",
                i64::try_from(bytes.len()).unwrap_or(i64::MAX),
            );
            (bytes, None)
        }
        ResponseBody::TooLarge { size } => (Bytes::new(), Some(size)),
    };
    // Result
    let job_result = JobResult::http(attempt, status_code, version, Some(header_hashmap), bytes);
    if status_code.is_server_error() {
        span.record("otel.status_code", "ERROR");
        return Err(Error::ServerError(Box::new(job_result)));
    }
    // a 3xx is not followed and not a success either: it is not worth another attempt
    if !status_code.is_success() {
        return Err(Error::ClientError(Box::new(job_result)));
    }
    // a success whose body is not here is not a success of the job
    if let Some(size) = too_large {
        span.record("otel.status_code", "ERROR");
        let max_size = options.max_response_size;
        let error = match size {
            Some(size) => format!("response too large: {size} bytes, the limit is {max_size}"),
            None => format!("response too large: over the limit of {max_size} bytes"),
        };
        // a 2xx is never retried: it ends as a failure of the job
        return Err(Error::ClientError(Box::new(job_result.failed_with(error))));
    }
    Ok(job_result)
}

/// A response body as far as `--max-response-size` lets it be read.
enum ResponseBody {
    Whole(Bytes),
    /// Longer than the limit: not read to its end; `size` is the length it declared, if it did.
    TooLarge {
        size: Option<usize>,
    },
}

/// Reads a response body of `limit` bytes at most: it is too large by its declared length, else
/// when it has gone over. A body that came in one piece is not copied.
async fn read_limited(
    mut body: hyper::body::Incoming,
    limit: usize,
) -> Result<ResponseBody, Error> {
    let declared = body
        .size_hint()
        .exact()
        .and_then(|n| usize::try_from(n).ok());
    if declared.is_some_and(|size| size > limit) {
        return Ok(ResponseBody::TooLarge { size: declared });
    }
    // a lone piece is kept as it came; the pieces and their copy are never held all at once
    let mut first: Option<Bytes> = None;
    let mut joined = Vec::new();
    let mut size = 0;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(Error::HyperError)?.into_data() else {
            continue;
        };
        size += data.len();
        if size > limit {
            return Ok(ResponseBody::TooLarge { size: declared });
        }
        if data.is_empty() {
            continue;
        }
        if first.is_none() && joined.is_empty() {
            first = Some(data);
            continue;
        }
        if let Some(first) = first.take() {
            // a declared length past memory only loses the preallocation
            _ = joined.try_reserve(declared.unwrap_or(size).max(size));
            joined.extend_from_slice(&first);
        }
        joined.extend_from_slice(&data);
    }
    Ok(ResponseBody::Whole(first.unwrap_or_else(|| {
        joined.shrink_to_fit();
        Bytes::from(joined)
    })))
}

/// The `Irisqo-*` headers of a delivery. They let the target recognize a redelivery (delivery
/// is at least once) and, with signing keys, check that irisqo sent it.
fn add_delivery_headers(
    headers: &mut hyper::HeaderMap,
    job: &JobRow,
    attempt: i32,
    timestamp: i64,
    body: &[u8],
    signing_keys: Option<&SigningKeys>,
) {
    headers.insert("irisqo-job-id", job.id.into());
    headers.insert("irisqo-attempt", attempt.into());
    if let Some(value) = job
        .schedule_id
        .as_deref()
        .and_then(|s| HeaderValue::from_str(s).ok())
    {
        headers.insert("irisqo-schedule-id", value);
    }
    if let Some(at) = job.scheduled_at {
        headers.insert("irisqo-scheduled-at", at.timestamp().into());
    }
    // a key that is not a header value (not ASCII) is not sent, as in a relay
    if let Some(value) = job
        .key
        .as_deref()
        .and_then(|k| HeaderValue::from_str(k).ok())
    {
        headers.insert("irisqo-job-key", value);
    }
    headers.insert("irisqo-timestamp", timestamp.into());
    // the job id: every job has one, and it has no `.` that a key may have
    if let Some(keys) = signing_keys
        && let Ok(value) = HeaderValue::from_str(&keys.sign(&job.id.to_string(), timestamp, body))
    {
        headers.insert("irisqo-signature", value);
    }
}

/// The headers of the standard on a webhook: the key of its callback job, the time of this
/// delivery and, when there are signing keys, the signature of `{key}.{timestamp}.{body}`.
fn add_webhook_headers(
    headers: &mut hyper::HeaderMap,
    key: &str,
    timestamp: i64,
    body: &[u8],
    signing_keys: Option<&SigningKeys>,
) {
    if let Ok(value) = HeaderValue::from_str(key) {
        headers.insert("webhook-id", value);
    }
    headers.insert("webhook-timestamp", timestamp.into());
    if let Some(keys) = signing_keys
        && let Ok(value) = HeaderValue::from_str(&keys.sign(key, timestamp, body))
    {
        headers.insert("webhook-signature", value);
    }
}

/// `http.client.request.duration` attributes known before the request is sent.
fn client_attrs(method: &hyper::Method, uri: &hyper::Uri) -> Vec<KeyValue> {
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        });
    vec![
        KeyValue::new("http.request.method", otel::method_label(method)),
        KeyValue::new("server.address", uri.host().unwrap_or_default().to_owned()),
        KeyValue::new("server.port", i64::from(port)),
    ]
}

/// `error.type` of a failed exchange (no response).
fn error_type(err: &Error) -> &'static str {
    match err {
        Error::Timeout(_) => "timeout",
        Error::BlockedTarget(_) => "blocked_target",
        Error::HyperClientError(_) | Error::HyperError(_) | Error::IoError(_) => "connection",
        Error::JobNotFound(_)
        | Error::ResultNotFound(_)
        | Error::ScheduleNotFound(_)
        | Error::FlowNotFound(_)
        | Error::BatchNotFound(_)
        | Error::BatchFinished(_)
        | Error::KeysTaken(_)
        | Error::TooManyJobs(_)
        | Error::DbDeadline
        | Error::Unavailable
        | Error::DbError(_)
        | Error::HttpError(_)
        | Error::InvalidParams(_)
        | Error::ServerError(_)
        | Error::ClientError(_) => "_OTHER",
    }
}

async fn processed_scheduled(
    conn: &mut PgConnection,
    instance_id: &str,
    completion: &Completion,
) -> Result<(), Error> {
    let Completion {
        job_id,
        schedule_id,
        scheduled_at,
        result,
        callback,
        // taken in `complete`: the place is freed for every outcome
        flow_key: _,
    } = completion;
    let job_id = *job_id;
    // Result and next schedule run are written atomically
    let mut tx = conn.begin().await?;
    let affected =
        results::processed(&mut *tx, job_id, instance_id, result, callback.as_deref()).await?;
    if affected == 0 {
        // The lock was lost (lock expired, instance expired, job deleted): nothing to complete or reschedule
        warn!({ instance_id, job_id }, "job is not locked by this attempt, skip");
        return Ok(());
    }
    if let Some(schedule_id) = schedule_id.as_deref()
        && let Some(next_id) = features::schedules::advance(
            &mut tx,
            schedule_id,
            job_id,
            *scheduled_at,
            Utc::now(),
            instance_id,
        )
        .await?
    {
        debug!({ instance_id, job_id, next_id }, "==> next run of the schedule");
    }
    tx.commit().await?;
    Ok(())
}

/// Another attempt when the error is worth one and the policy of `meta` allows it;
/// otherwise the error back, the final result of the job.
fn retry_or_error(
    instance_id: &str,
    entry: JobEntry,
    meta: &JobMeta,
    err: Error,
) -> Result<Retry, Error> {
    let job_id = entry.id;
    let (retryable, retry_after) = match &err {
        Error::HyperError(_) | Error::HyperClientError(_) | Error::Timeout(_) => (true, None),
        Error::ServerError(res) | Error::ClientError(res) => (
            res.status_code().is_some_and(is_retryable_status),
            res.retry_after(Utc::now().timestamp()),
        ),
        Error::JobNotFound(_)
        | Error::ResultNotFound(_)
        | Error::ScheduleNotFound(_)
        | Error::FlowNotFound(_)
        | Error::BatchNotFound(_)
        | Error::BatchFinished(_)
        | Error::KeysTaken(_)
        | Error::TooManyJobs(_)
        | Error::DbDeadline
        | Error::Unavailable
        | Error::DbError(_)
        | Error::IoError(_)
        | Error::HttpError(_)
        | Error::InvalidParams(_) => {
            error!({ instance_id, job_id }, "====> error {:?}", err);
            (false, None)
        }
        Error::BlockedTarget(target) => {
            warn!({ instance_id, job_id }, "blocked target: {target}");
            (false, None)
        }
    };
    if !retryable {
        return Err(err);
    }
    let Some(delay) = retry_delay(entry.attempt, meta.retry, retry_after) else {
        return Err(err);
    };
    Ok(Retry {
        entry,
        at: (delay > 0).then(|| Utc::now() + chrono::Duration::seconds(i64::from(delay))),
        message: error_message(&err),
        flow_key: meta.flow_key.as_ref().map(|key| key.as_str().to_owned()),
    })
}

/// Why an attempt failed, for the history of the job.
fn error_message(err: &Error) -> String {
    match err {
        Error::ClientError(res) | Error::ServerError(res) => res.history_message(),
        Error::Timeout(_) => Some("timeout".into()),
        Error::JobNotFound(_)
        | Error::ResultNotFound(_)
        | Error::ScheduleNotFound(_)
        | Error::FlowNotFound(_)
        | Error::BatchNotFound(_)
        | Error::BatchFinished(_)
        | Error::KeysTaken(_)
        | Error::TooManyJobs(_)
        | Error::DbDeadline
        | Error::Unavailable
        | Error::DbError(_)
        | Error::IoError(_)
        | Error::HttpError(_)
        | Error::HyperError(_)
        | Error::HyperClientError(_)
        | Error::InvalidParams(_)
        | Error::BlockedTarget(_) => None,
    }
    .unwrap_or_else(|| err.to_string())
}

/// Seconds until the next attempt: backoff with jitter, but never sooner than the
/// `Retry-After` of the response. `None` when the retries are exhausted.
fn retry_delay(attempt: i32, job_retry: Option<JobRetry>, retry_after: Option<u32>) -> Option<u32> {
    let attempt: u16 = attempt.try_into().unwrap_or(u16::MAX);
    let job_retry = job_retry?;
    let delay = job_retry.jittered_delay(attempt)?;
    // up to the longest delay of the policy
    Some(delay.max(retry_after.unwrap_or(0).min(job_retry.max_delay())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const FAST: [Duration; 2] = [Duration::from_millis(1); 2];

    #[tokio::test]
    async fn a_transient_error_is_repeated() {
        let calls = AtomicU32::new(0);
        let res = write_with_retry(FAST, || async {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0..2 => Err(Error::DbError(sqlx::Error::PoolTimedOut)),
                _ => Ok(7),
            }
        })
        .await;
        assert_eq!(res.ok(), Some(7));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn another_error_is_not_repeated() {
        let calls = AtomicU32::new(0);
        let res: Result<(), Error> = write_with_retry(FAST, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(Error::DbError(sqlx::Error::RowNotFound))
        })
        .await;
        assert!(res.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn completion(body: usize) -> Completion {
        let mut result = JobResult::none(1);
        result.body = Bytes::from(vec![0; body]);
        Completion {
            job_id: 1,
            schedule_id: None,
            scheduled_at: None,
            result,
            callback: None,
            flow_key: None,
        }
    }

    #[test]
    fn a_statement_takes_results_up_to_its_bytes_and_the_first_above_them() {
        const MIB: usize = 1024 * 1024;
        let len = |sizes: &[usize]| {
            statement_len(&sizes.iter().map(|&s| completion(s)).collect::<Vec<_>>())
        };
        assert_eq!(len(&[1, 2, 3]), 3);
        assert_eq!(len(&[8 * MIB, 8 * MIB, 1]), 2);
        assert_eq!(len(&[8 * MIB, 8 * MIB + 1]), 1);
        assert_eq!(len(&[20 * MIB, 1]), 1);
        assert_eq!(len(&[]), 0);
    }

    #[tokio::test]
    async fn a_write_is_repeated_only_so_often() {
        let calls = AtomicU32::new(0);
        let res: Result<(), Error> = write_with_retry(FAST, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(Error::DbError(sqlx::Error::PoolTimedOut))
        })
        .await;
        assert!(res.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
