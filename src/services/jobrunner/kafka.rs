//! The `kafka` sink: a message to a topic.

use std::time::Instant;

use bytes::Bytes;
use chrono::Utc;
use opentelemetry::{KeyValue, global, trace::SpanKind};
use tracing::{Instrument, field::Empty};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use super::add_delivery_headers;
use crate::{
    features::{
        kafka::{KafkaErrorKind, Message},
        results::JobResult,
    },
    models::{AppState, Error, JobRow, KafkaMeta},
    otel::{self, HeaderInjector, metrics::metrics},
};

/// Sends the message of the job and waits for its acknowledgement.
pub(super) async fn run(
    app_state: &AppState,
    job: &JobRow,
    KafkaMeta { url, tombstone }: &KafkaMeta,
    body: Bytes,
    attempt: i32,
) -> Result<JobResult, Error> {
    let mut headers = job.header_map()?;
    add_delivery_headers(
        &mut headers,
        job,
        attempt,
        Utc::now().timestamp(),
        &body,
        app_state.options.worker.signing_keys.as_ref(),
    );
    let span = tracing::info_span!(
        target: otel::TRACING_TARGET,
        "send",
        otel.name = "send",
        otel.kind = ?SpanKind::Producer,
        otel.status_code = Empty,
        messaging.system = "kafka",
        messaging.operation.name = "send",
        messaging.destination.name = url.topic(),
        messaging.destination.partition.id = Empty,
        messaging.kafka.offset = Empty,
        irisqo.kafka.cluster = url.cluster(),
        exception.message = Empty,
    );
    global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&span.context(), &mut HeaderInjector(&mut headers));
    });
    let message = Message {
        url,
        headers: &headers,
        value: (!tombstone).then_some(body),
    };
    let start = Instant::now();
    let sent = app_state.kafka.send(message).instrument(span.clone()).await;
    let mut attrs = vec![
        KeyValue::new("messaging.system", "kafka"),
        KeyValue::new("messaging.operation.name", "send"),
    ];
    // a cluster this worker does not know has any name: no label
    if !matches!(&sent, Err(err) if err.kind == KafkaErrorKind::UnknownCluster) {
        let cluster = url.cluster().to_owned();
        attrs.push(KeyValue::new("irisqo.kafka.cluster", cluster));
    }
    if let Err(err) = &sent {
        attrs.push(KeyValue::new("error.type", err.kind.as_str()));
        span.record("otel.status_code", "ERROR");
        span.record("exception.message", tracing::field::display(err));
    }
    metrics()
        .kafka_send_duration
        .record(start.elapsed().as_secs_f64(), &attrs);
    let ack = sent?;
    span.record(
        "messaging.destination.partition.id",
        ack.partition.to_string(),
    );
    span.record("messaging.kafka.offset", ack.offset);
    Ok(JobResult::kafka(attempt, ack))
}
