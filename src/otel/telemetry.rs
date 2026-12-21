use std::str::FromStr;

use opentelemetry::{KeyValue, trace::TracerProvider as _};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::{
    Resource,
    logs::SdkLoggerProvider,
    metrics::{MeterProviderBuilder, PeriodicReader, SdkMeterProvider},
    propagation::TraceContextPropagator,
    trace::SdkTracerProvider,
};
use tracing::Level;
use tracing_subscriber::{
    EnvFilter, Layer, filter::Targets, layer::SubscriberExt, util::SubscriberInitExt,
};

use super::{TRACING_TARGET, metrics::limit_targets, prometheus};
use crate::models::Environment;

/// Logs of these crates are never exported as OTel logs: the exporter itself uses them,
/// exporting them would feed back into the exporter.
const LOG_EXPORT_DENY: &str = "hyper=off,h2=off,reqwest=off,rustls=off,tonic=off,opentelemetry=off";

/// Traces, metrics and logs; [`Telemetry::shutdown`] flushes them.
#[derive(Debug)]
pub struct Telemetry {
    tracer_provider: SdkTracerProvider,
    /// `None` without an exporter: the global one does nothing.
    meter_provider: Option<SdkMeterProvider>,
    logger_provider: SdkLoggerProvider,
}

/// Exporter of a signal from the standard env vars: `OTEL_{TRACES,METRICS,LOGS}_EXPORTER`
/// = `otlp` | `console` | `none`; without it `otlp` when an OTLP endpoint is set
/// (`OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_{signal}_ENDPOINT`), `none` otherwise.
fn exporter_kind(signal: &str) -> String {
    std::env::var(format!("OTEL_{signal}_EXPORTER")).unwrap_or_else(|_| {
        let has_endpoint = std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
            || std::env::var_os(format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT")).is_some();
        if has_endpoint { "otlp" } else { "none" }.into()
    })
}

fn report<T, E: std::fmt::Display>(signal: &str, res: Result<T, E>) -> Option<T> {
    res.inspect_err(|err| eprintln!("OTLP {signal} exporter error, not exported: {err}"))
        .ok()
}

/// An item of the `OTEL_METRICS_EXPORTER` list, e.g. `otlp,prometheus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricsExporter {
    Otlp,
    Console,
    /// Served at `/metrics`.
    Prometheus,
    None,
}

impl FromStr for MetricsExporter {
    type Err = String;

    fn from_str(kind: &str) -> Result<Self, Self::Err> {
        match kind.trim() {
            "otlp" => Ok(Self::Otlp),
            "console" => Ok(Self::Console),
            "prometheus" => Ok(Self::Prometheus),
            "none" => Ok(Self::None),
            other => Err(format!("unknown metrics exporter {other:?}")),
        }
    }
}

impl MetricsExporter {
    /// The known items of `list`; an unknown one is reported and skipped.
    fn parse_list(list: &str) -> Vec<Self> {
        list.split(',')
            .filter_map(|kind| kind.parse().inspect_err(|err| eprintln!("{err}")).ok())
            .collect()
    }
}

/// `None` when none of `exporters` reads the metrics: the SDK logs an error for every observable
/// gauge of a provider without a reader.
#[must_use = "set the meter provider"]
pub fn meter_provider(
    mut metrics: MeterProviderBuilder,
    exporters: &[MetricsExporter],
) -> Option<SdkMeterProvider> {
    let mut is_read = false;
    for exporter in exporters {
        is_read |= match exporter {
            MetricsExporter::Otlp => {
                let exporter = opentelemetry_otlp::MetricExporter::builder()
                    .with_http()
                    .build();
                match report("metrics", exporter) {
                    Some(exporter) => {
                        metrics = metrics.with_reader(PeriodicReader::builder(exporter).build());
                        true
                    }
                    None => false,
                }
            }
            MetricsExporter::Console => {
                metrics = metrics.with_reader(
                    PeriodicReader::builder(opentelemetry_stdout::MetricExporter::default())
                        .build(),
                );
                true
            }
            MetricsExporter::Prometheus => match prometheus::install() {
                Ok(reader) => {
                    metrics = metrics.with_reader(reader);
                    true
                }
                Err(err) => {
                    eprintln!("prometheus reader error, /metrics is not served: {err}");
                    false
                }
            },
            MetricsExporter::None => false,
        };
    }
    is_read.then(|| metrics.build())
}

impl Telemetry {
    /// Sets the W3C propagator, the global tracer and meter providers and the global
    /// tracing subscriber: logs to stdout (filtered by `RUST_LOG`) and to OTel,
    /// `otel::tracing` spans to OTel.
    ///
    /// OTLP is HTTP/protobuf, configured by the `OTEL_EXPORTER_OTLP_*` vars;
    /// `OTEL_SERVICE_NAME` overrides the service name, `OTEL_METRIC_EXPORT_INTERVAL` the
    /// metrics export interval (ms). `instance_id` is `service.instance.id`: the instances of one
    /// service are told apart in OTLP, as by the `instance` label of a Prometheus scrape.
    pub fn init(environment: Environment, instance_id: Option<&str>) -> Telemetry {
        let service_name =
            std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| env!("CARGO_PKG_NAME").into());
        let mut resource = Resource::builder()
            .with_service_name(service_name)
            .with_attribute(KeyValue::new(
                "deployment.environment.name",
                environment.as_str(),
            ));
        if let Some(id) = instance_id {
            resource = resource.with_attribute(KeyValue::new("service.instance.id", id.to_owned()));
        }
        let resource = resource.build();

        let mut traces = SdkTracerProvider::builder().with_resource(resource.clone());
        match exporter_kind("TRACES").as_str() {
            "otlp" => {
                let exporter = opentelemetry_otlp::SpanExporter::builder()
                    .with_http()
                    .build();
                if let Some(exporter) = report("traces", exporter) {
                    traces = traces.with_batch_exporter(exporter);
                }
            }
            "console" => {
                traces = traces.with_simple_exporter(opentelemetry_stdout::SpanExporter::default());
            }
            _ => {}
        }

        let meter_provider = meter_provider(
            SdkMeterProvider::builder()
                .with_resource(resource.clone())
                .with_view(limit_targets),
            &MetricsExporter::parse_list(&exporter_kind("METRICS")),
        );

        let mut logs = SdkLoggerProvider::builder().with_resource(resource);
        match exporter_kind("LOGS").as_str() {
            "otlp" => {
                let exporter = opentelemetry_otlp::LogExporter::builder()
                    .with_http()
                    .build();
                if let Some(exporter) = report("logs", exporter) {
                    logs = logs.with_batch_exporter(exporter);
                }
            }
            "console" => {
                logs = logs.with_simple_exporter(opentelemetry_stdout::LogExporter::default());
            }
            _ => {}
        }

        let telemetry = Telemetry {
            tracer_provider: traces.build(),
            meter_provider,
            logger_provider: logs.build(),
        };
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        opentelemetry::global::set_tracer_provider(telemetry.tracer_provider.clone());
        if let Some(meter_provider) = &telemetry.meter_provider {
            opentelemetry::global::set_meter_provider(meter_provider.clone());
        }

        // the errors of every crate: a failed export is logged by the crates of the exporter.
        // RUST_LOG filters the logs only; the exported spans are the `otel::tracing` ones
        let rust_log = std::env::var("RUST_LOG")
            .unwrap_or_else(|_| "error,irisqo=debug,tower_http=debug,sqlx=info".into());
        let log_filter = EnvFilter::new(&rust_log);
        let span_filter = Targets::new().with_target(TRACING_TARGET, Level::INFO);
        let log_export_filter = EnvFilter::new(format!("{rust_log},{LOG_EXPORT_DENY}"));
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_filter(log_filter))
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(telemetry.tracer_provider.tracer("irisqo"))
                    .with_filter(span_filter),
            )
            .with(
                OpenTelemetryTracingBridge::new(&telemetry.logger_provider)
                    .with_filter(log_export_filter),
            )
            .init();
        telemetry
    }

    /// Flushes and stops the exporters.
    pub fn shutdown(&self) {
        let results = [
            ("traces", self.tracer_provider.shutdown()),
            (
                "metrics",
                self.meter_provider
                    .as_ref()
                    .map_or(Ok(()), SdkMeterProvider::shutdown),
            ),
            ("logs", self.logger_provider.shutdown()),
        ];
        for (signal, res) in results {
            if let Err(err) = res {
                eprintln!("telemetry {signal} shutdown error {err:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_provider_without_exporter_is_none() {
        let provider = |exporters| meter_provider(SdkMeterProvider::builder(), exporters);
        assert!(provider(&[]).is_none());
        assert!(provider(&[MetricsExporter::None]).is_none());
        assert!(provider(&[MetricsExporter::None, MetricsExporter::Console]).is_some());
    }

    #[test]
    fn an_unknown_metrics_exporter_is_skipped() {
        assert_eq!(
            MetricsExporter::parse_list("otlp, promethus,prometheus"),
            [MetricsExporter::Otlp, MetricsExporter::Prometheus]
        );
    }
}
