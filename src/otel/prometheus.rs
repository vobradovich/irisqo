//! `/metrics` (`OTEL_METRICS_EXPORTER=prometheus`): the meter provider in the Prometheus text format.

use std::sync::OnceLock;

use ::prometheus::{Registry, TextEncoder};
use opentelemetry_prometheus::PrometheusExporter;
use opentelemetry_sdk::error::OTelSdkError;

pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

static REGISTRY: OnceLock<Registry> = OnceLock::new();

/// `None` until [`install`]: `/metrics` is a 404.
pub fn registry() -> Option<&'static Registry> {
    REGISTRY.get()
}

/// The reader of the process-wide [`registry`]; once.
pub fn install() -> Result<PrometheusExporter, OTelSdkError> {
    let registry = Registry::new();
    let reader = reader(&registry)?;
    REGISTRY
        .set(registry)
        .map_err(|_| OTelSdkError::InternalFailure("the prometheus reader is installed".into()))?;
    Ok(reader)
}

pub(crate) fn reader(registry: &Registry) -> Result<PrometheusExporter, OTelSdkError> {
    opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .build()
}

pub fn render(registry: &Registry) -> Result<String, ::prometheus::Error> {
    TextEncoder::new().encode_to_string(&registry.gather())
}

#[cfg(test)]
mod tests {
    use opentelemetry::{KeyValue, metrics::MeterProvider};
    use opentelemetry_sdk::metrics::SdkMeterProvider;

    use super::*;

    #[test]
    fn counters_histograms_and_gauges_in_the_text_format() {
        let registry = Registry::new();
        let provider = SdkMeterProvider::builder()
            .with_reader(reader(&registry).expect("reader"))
            .build();
        let meter = provider.meter("irisqo");
        meter
            .u64_counter("irisqo.jobs.created")
            .with_unit("{job}")
            .build()
            .add(2, &[KeyValue::new("job.type", "immediate")]);
        meter
            .f64_histogram("irisqo.job.attempt.duration")
            .with_unit("s")
            .with_boundaries(vec![0.1, 1.0])
            .build()
            .record(0.5, &[KeyValue::new("job.outcome", "completed")]);
        meter
            .u64_gauge("irisqo.queue.depth")
            .with_unit("{job}")
            .build()
            .record(7, &[KeyValue::new("job.state", "a \"b\" \\ c\nd")]);
        meter
            .i64_up_down_counter("irisqo.jobs.in_flight")
            .build()
            .add(-1, &[]);

        let text = render(&registry).expect("text");
        let has = |line: &str| {
            assert!(
                text.lines().any(|l| l.starts_with(line)),
                "no {line:?} in\n{text}"
            );
        };
        has("# TYPE irisqo_jobs_created_total counter");
        has("irisqo_jobs_created_total{job_type=\"immediate\"");
        has("# TYPE irisqo_job_attempt_duration_seconds histogram");
        has("irisqo_job_attempt_duration_seconds_bucket{job_outcome=\"completed\"");
        assert!(
            text.contains("le=\"0.1\"} 0") && text.contains("le=\"1\"} 1"),
            "{text}"
        );
        assert!(text.contains("le=\"+Inf\"} 1"), "{text}");
        has("irisqo_job_attempt_duration_seconds_sum{job_outcome=\"completed\"");
        has("irisqo_job_attempt_duration_seconds_count{job_outcome=\"completed\"");
        has("# TYPE irisqo_queue_depth gauge");
        assert!(
            text.contains(r#"state="a \"b\" \\ c\nd""#),
            "not escaped:\n{text}"
        );
        has("# TYPE irisqo_jobs_in_flight gauge");
        has("irisqo_jobs_in_flight{");
    }
}
