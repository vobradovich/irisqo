//! Metrics: the HTTP ones follow the OpenTelemetry semantic conventions,
//! the queue ones are `irisqo.*`.

use std::{
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Instant,
};

use axum::{extract::MatchedPath, extract::Request, middleware::Next, response::Response};
use opentelemetry::{
    KeyValue, global,
    metrics::{Counter, Histogram, Meter, UpDownCounter},
};
use sqlx::{Pool, Postgres};

use crate::db::stats::{QueueStats, QueueWaits};

/// Seconds; the semantic conventions buckets for HTTP durations.
const HTTP_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];
/// Seconds; a job attempt lasts up to `--max-timeout` (5 min by default).
const JOB_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];
/// Seconds; a job of a rate-limited flow may wait for minutes or hours.
const WAIT_BUCKETS: [f64; 16] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0, 900.0, 3600.0,
];

#[derive(Debug)]
pub struct Metrics {
    /// `http.server.request.duration` {http.request.method, http.route, http.response.status_code}
    pub http_server_duration: Histogram<f64>,
    /// `http.server.active_requests` {http.request.method}
    pub http_server_active: UpDownCounter<i64>,
    /// `http.client.request.duration` {http.request.method, server.address, server.port,
    /// http.response.status_code | error.type}
    pub http_client_duration: Histogram<f64>,
    /// `irisqo.jobs.created` {job.type: immediate | delayed | scheduled}: a job a request made
    pub jobs_created: Counter<u64>,
    /// `irisqo.job.attempt.duration` {job.outcome: completed | failed | retry}
    pub job_attempt_duration: Histogram<f64>,
    /// `irisqo.job.queue.duration` {job.flow: none | declared | undeclared}: from due to claimed
    pub job_queue_duration: Histogram<f64>,
    /// `irisqo.schedule.lateness`: from the time of its rule to the claim of a run's first attempt
    pub schedule_lateness: Histogram<f64>,
    /// `irisqo.jobs.in_flight`: attempts running on this instance
    pub jobs_in_flight: UpDownCounter<i64>,
    /// `irisqo.locks.expired`: jobs released by the lock reaper
    pub locks_expired: Counter<u64>,
    /// `irisqo.instances.expired`: instances declared dead (their jobs released)
    pub instances_expired: Counter<u64>,
    /// `irisqo.retention.deleted` {kind: completed | cancelled | failed | schedules | instances}
    pub retention_deleted: Counter<u64>,
    /// `irisqo.queue.*`
    pub queue: QueueGauges,
}

/// The instruments, created on first use from the global meter provider
/// (so it must be set before: `Telemetry::init`).
pub fn metrics() -> &'static Metrics {
    static METRICS: OnceLock<Metrics> = OnceLock::new();
    METRICS.get_or_init(|| Metrics::new(&global::meter("irisqo")))
}

impl Metrics {
    pub fn new(meter: &Meter) -> Self {
        Self {
            http_server_duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP server requests")
                .with_boundaries(HTTP_BUCKETS.to_vec())
                .build(),
            http_server_active: meter
                .i64_up_down_counter("http.server.active_requests")
                .with_unit("{request}")
                .with_description("Number of active HTTP server requests")
                .build(),
            http_client_duration: meter
                .f64_histogram("http.client.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP client requests (job deliveries)")
                .with_boundaries(HTTP_BUCKETS.to_vec())
                .build(),
            jobs_created: meter
                .u64_counter("irisqo.jobs.created")
                .with_unit("{job}")
                .with_description("Jobs created through the API")
                .build(),
            job_attempt_duration: meter
                .f64_histogram("irisqo.job.attempt.duration")
                .with_unit("s")
                .with_description("Duration of job attempts, by outcome")
                .with_boundaries(JOB_BUCKETS.to_vec())
                .build(),
            job_queue_duration: meter
                .f64_histogram("irisqo.job.queue.duration")
                .with_unit("s")
                .with_description(
                    "How long a job waited from due (enqueued) to claimed, by the class of its flow",
                )
                .with_boundaries(WAIT_BUCKETS.to_vec())
                .build(),
            schedule_lateness: meter
                .f64_histogram("irisqo.schedule.lateness")
                .with_unit("s")
                .with_description(
                    "How late the first attempt of a schedule run was claimed after the time of its rule",
                )
                .with_boundaries(WAIT_BUCKETS.to_vec())
                .build(),
            jobs_in_flight: meter
                .i64_up_down_counter("irisqo.jobs.in_flight")
                .with_unit("{job}")
                .with_description("Job attempts running on this instance")
                .build(),
            locks_expired: meter
                .u64_counter("irisqo.locks.expired")
                .with_unit("{job}")
                .with_description("Jobs released by the lock reaper")
                .build(),
            instances_expired: meter
                .u64_counter("irisqo.instances.expired")
                .with_unit("{instance}")
                .with_description("Instances declared dead, their jobs released")
                .build(),
            retention_deleted: meter
                .u64_counter("irisqo.retention.deleted")
                .with_unit("{row}")
                .with_description("Rows deleted by the retention")
                .build(),
            queue: QueueGauges::new(meter),
        }
    }
}

/// The gauges of the whole queue, observed at every export from the last count of it. Without
/// one they export nothing: a plain gauge repeats its last number for as long as the database is lost.
///
/// - `irisqo.queue.depth` {state: scheduled | waiting | enqueued | processing}
/// - `irisqo.queue.lag`: seconds the oldest job ready for a worker has waited
/// - `irisqo.queue.wait` {flow.paused}: seconds the oldest job of `waiting` has waited for its flow
#[derive(Debug, Clone, Default)]
pub struct QueueGauges(Arc<Mutex<Option<(QueueStats, QueueWaits)>>>);

impl QueueGauges {
    fn new(meter: &Meter) -> Self {
        let gauges = Self::default();
        let last = gauges.clone();
        meter
            .u64_observable_gauge("irisqo.queue.depth")
            .with_unit("{job}")
            .with_description("Jobs in the queue, by state (the whole queue, not this instance)")
            .with_callback(move |observer| {
                let Some((stats, _)) = last.get() else { return };
                for (state, count) in [
                    ("scheduled", stats.scheduled),
                    ("waiting", stats.waiting),
                    ("enqueued", stats.enqueued),
                    ("processing", stats.processing),
                ] {
                    let count = u64::try_from(count).unwrap_or_default();
                    observer.observe(count, &[KeyValue::new("state", state)]);
                }
            })
            .build();
        let last = gauges.clone();
        meter
            .f64_observable_gauge("irisqo.queue.lag")
            .with_unit("s")
            .with_description(
                "How long the oldest job ready for a worker has waited (a job waiting for \
                 the limits of its flow is no lag)",
            )
            .with_callback(move |observer| {
                let Some((stats, _)) = last.get() else { return };
                observer.observe(stats.lag, &[]);
            })
            .build();
        let last = gauges.clone();
        meter
            .f64_observable_gauge("irisqo.queue.wait")
            .with_unit("s")
            .with_description(
                "How long the oldest waiting job has waited for a place in its flow, the \
                 paused flows apart",
            )
            .with_callback(move |observer| {
                let Some((_, waits)) = last.get() else { return };
                observer.observe(waits.active, &[KeyValue::new("flow.paused", false)]);
                observer.observe(waits.paused, &[KeyValue::new("flow.paused", true)]);
            })
            .build();
        gauges
    }

    /// `None`: the numbers are not known.
    pub fn set(&self, counted: Option<(QueueStats, QueueWaits)>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = counted;
    }

    fn get(&self) -> Option<(QueueStats, QueueWaits)> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `db.client.connection.count` {db.client.connection.state: idle | used} and
/// `db.client.connection.max` of each pool by `db.client.connection.pool.name`, observed at every export.
pub fn register_pool_metrics(observed: Vec<(&'static str, Pool<Postgres>)>) {
    let meter = global::meter("irisqo");
    let observed_max = observed.clone();
    meter
        .u64_observable_gauge("db.client.connection.count")
        .with_unit("{connection}")
        .with_description("Connections of the pool, by state")
        .with_callback(move |observer| {
            for (name, pool) in &observed {
                let size = u64::from(pool.size());
                let idle = u64::try_from(pool.num_idle()).unwrap_or(u64::MAX);
                observer.observe(idle, &[pool_attr(name), state_attr("idle")]);
                observer.observe(
                    size.saturating_sub(idle),
                    &[pool_attr(name), state_attr("used")],
                );
            }
        })
        .build();
    meter
        .u64_observable_gauge("db.client.connection.max")
        .with_unit("{connection}")
        .with_description("Max connections of the pool")
        .with_callback(move |observer| {
            for (name, pool) in &observed_max {
                let max = u64::from(pool.options().get_max_connections());
                observer.observe(max, &[pool_attr(name)]);
            }
        })
        .build();
}

fn pool_attr(name: &'static str) -> KeyValue {
    KeyValue::new("db.client.connection.pool.name", name)
}

fn state_attr(state: &'static str) -> KeyValue {
    KeyValue::new("db.client.connection.state", state)
}

/// Axum middleware for the HTTP server metrics.
pub async fn track_http_server(req: Request, next: Next) -> Response {
    let metrics = metrics();
    let method = KeyValue::new("http.request.method", req.method().as_str().to_owned());
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|path| KeyValue::new("http.route", path.as_str().to_owned()));
    let active = [method.clone()];
    metrics.http_server_active.add(1, &active);
    let start = Instant::now();
    let response = next.run(req).await;
    metrics.http_server_active.add(-1, &active);
    let mut attrs = vec![
        method,
        KeyValue::new(
            "http.response.status_code",
            i64::from(response.status().as_u16()),
        ),
    ];
    attrs.extend(route);
    metrics
        .http_server_duration
        .record(start.elapsed().as_secs_f64(), &attrs);
    response
}
