//! The `http` sink: a request to the target of the job.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use bytes::Bytes;
use chrono::Utc;
use http_body_util::BodyExt;
use hyper::{body::Body, header::HeaderValue};
use opentelemetry::{KeyValue, global, trace::SpanKind};
use tokio::time;
use tracing::{Instrument, debug, field::Empty};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use super::add_delivery_headers;
use crate::{
    features::results::JobResult,
    models::{AppState, CallbackMode, Error, HttpMeta, JobRow, SigningKeys, targets},
    otel::{self, HeaderInjector, metrics::metrics},
};

/// Calls the target of the job.
pub(super) async fn run(
    app_state: &AppState,
    job: &JobRow,
    target: &HttpMeta,
    body: Bytes,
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
    let mut req = job.request(target, body.clone())?;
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
        Error::Kafka(err) => err.kind.as_str(),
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
