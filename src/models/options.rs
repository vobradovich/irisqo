//! The settings of an instance, independent of how they were read: build [`Options`] by hand
//! (`Options::new(db_url)` and override what differs) or let the command line do it
//! (`irisqo::cli`). The state keeps them as they are, `AppState::options`.

use std::{collections::BTreeSet, fmt, str::FromStr, time::Duration};

use super::{AllowTargets, ApiTokens, Environment, KafkaClusters, SigningKeys};

/// How often an instance sends its heartbeat and renews the leases of the jobs it holds.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// An instance without a heartbeat for this long is dead: its jobs are released.
pub const INSTANCE_EXPIRE: Duration = Duration::from_secs(30);
/// The lease of a claim: the holder renews it every [`HEARTBEAT_INTERVAL`] while it holds the
/// job, the lock reaper releases a job whose lease has ended.
pub const CLAIM_LEASE: Duration = Duration::from_secs(30);

/// The longest a background service waits for a database call ([`crate::db::pool::bounded`]).
pub const DB_DEADLINE: Duration = Duration::from_secs(10);

// an instance and a lease outlive at least three missed heartbeats
const _: () = assert!(HEARTBEAT_INTERVAL.as_secs() * 3 <= INSTANCE_EXPIRE.as_secs());
const _: () = assert!(HEARTBEAT_INTERVAL.as_secs() * 3 <= CLAIM_LEASE.as_secs());
// a write of an outcome that hangs gives up while the job is still leased
const _: () = assert!(DB_DEADLINE.as_secs() < CLAIM_LEASE.as_secs());

/// The longest timeout of a job in milliseconds, as `enqueue_v1` takes it: an `int32` of the API.
pub const MAX_TIMEOUT: u32 = 999_999_999;

const DEFAULT_DB_CONNECTIONS: u32 = 32;
pub const DEFAULT_SCHEMA: &str = "irisqo";
const DEFAULT_PORT: u16 = 8102;
const DEFAULT_MAX_BODY_SIZE: usize = 64 * 1024;
const DEFAULT_MAX_BATCH_BODY_SIZE: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_RESPONSE_SIZE: usize = 64 * 1024;
/// A response body above this is written by its worker on its own, not in a batch of the completer.
pub const LARGE_RESPONSE: usize = 1024 * 1024;

/// A setting that cannot work; the message names it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

impl ConfigError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// The command line reports its errors as text.
impl From<ConfigError> for String {
    fn from(error: ConfigError) -> Self {
        error.0
    }
}

/// Everything an instance is configured with. [`Options::validate`] checks the whole.
#[derive(Debug, Clone)]
pub struct Options {
    pub db: DbOptions,
    /// API port.
    pub port: u16,
    pub environment: Environment,
    /// The longest HTTP request body, in bytes.
    pub max_body_size: usize,
    /// The longest body of `POST /api/v1/batches`, in bytes; each job in it is held to `max_body_size`.
    pub max_batch_body_size: usize,
    /// Open the API (`/to/*`, `/api/v1/*`) and the UI; `None`: both are open.
    pub api_tokens: Option<ApiTokens>,
    /// Link to a trace in the UI: `{trace_id}` is replaced, e.g.
    /// `http://localhost:5080/web/traces?trace_id={trace_id}`.
    pub trace_url: Option<String>,
    /// The base of `data.result.url` in webhooks; `None`: a path.
    pub public_url: Option<url::Url>,
    /// PEM file with CA certificates to trust when calling the targets, besides the system
    /// store (`rustls` feature only). Postgres has `sslrootcert` in its URL.
    pub ca_file: Option<std::path::PathBuf>,
    /// Private addresses and networks a job may call anyway.
    pub allow_targets: AllowTargets,
    /// The Kafka clusters of the `kafka://` jobs (`kafka` feature only).
    pub kafka: KafkaClusters,
    /// Do not create the schema or run the migrations at the start: the deploy does it.
    pub no_migrate: bool,
    /// What this process does; [`Options::effective_roles`] is what it really does.
    pub roles: Roles,
    pub worker: WorkerOptions,
    pub scheduler: SchedulerOptions,
    pub retention: RetentionOptions,
}

impl Options {
    /// The defaults and the database at `db_url`, the only setting that has none.
    #[must_use]
    pub fn new(db_url: impl Into<String>) -> Self {
        Self {
            db: DbOptions::new(db_url),
            port: DEFAULT_PORT,
            environment: Environment::default(),
            max_body_size: DEFAULT_MAX_BODY_SIZE,
            max_batch_body_size: DEFAULT_MAX_BATCH_BODY_SIZE,
            api_tokens: None,
            trace_url: None,
            public_url: None,
            ca_file: None,
            allow_targets: AllowTargets::default(),
            kafka: KafkaClusters::default(),
            no_migrate: false,
            roles: Roles::default(),
            worker: WorkerOptions::default(),
            scheduler: SchedulerOptions::default(),
            retention: RetentionOptions::default(),
        }
    }

    /// The roles this process really runs: `retention` needs a retention period.
    #[must_use]
    pub fn effective_roles(&self) -> Roles {
        self.roles
            .iter()
            .filter(|&role| role != Role::Retention || self.retention.retains())
            .collect()
    }

    /// Size of the service pool: what the services of the roles and the promoter hold at most, plus 1 spare.
    #[must_use]
    pub fn service_connections(&self) -> u32 {
        let roles = self.effective_roles();
        // every role is spelled out: a new one cannot be left out of the pool
        let services: u32 = roles
            .iter()
            .map(|role| match role {
                // claim, completer, and a large result written on its own
                Role::Worker => 2 + u32::from(self.worker.max_response_size > LARGE_RESPONSE),
                Role::Scheduler => 2, // scheduler, queuestats (with the stats buckets)
                Role::Retention => 1,
                Role::Api | Role::Ui => 0,
            })
            .sum();
        // the promoter, a task of the processes that make its keys (`services::run`)
        let promoter = u32::from(roles.runs_promoter());
        // heartbeat 1, spare 1 (the `/ready` probe)
        services + promoter + 1 + 1
    }

    /// Size of the HTTP pool: what `db.connections` leaves after the services, 0 when nothing.
    #[must_use]
    pub fn http_connections(&self) -> u32 {
        self.db
            .connections
            .saturating_sub(self.service_connections())
    }

    /// The first setting that cannot work. A login or a certificate of a Kafka cluster is for its client
    /// to refuse: [`Kafka::check`](crate::features::kafka::Kafka::check).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.effective_roles().is_empty() {
            return Err(ConfigError::new(
                "no role to run: roles is empty, or only retention while every retention period is 0",
            ));
        }
        if self.db.url.is_empty() {
            return Err(ConfigError::new("the database URL is empty"));
        }
        check_schema(&self.db.schema)?;
        if self
            .db
            .statement_timeout
            .is_some_and(|t| t < Duration::from_millis(1) || t > DB_DEADLINE)
        {
            return Err(ConfigError::new(format!(
                "db.statement_timeout must be from 1 ms to {} ms: the services wait no longer",
                DB_DEADLINE.as_millis()
            )));
        }
        if self.http_connections() == 0 {
            let services = self.service_connections();
            return Err(ConfigError::new(format!(
                "db.connections must be above {services}: the services of the roles take {services}, HTTP needs at least 1"
            )));
        }
        if self.worker.workers == 0 {
            return Err(ConfigError::new("worker.workers must be at least 1"));
        }
        if self.worker.max_timeout > MAX_TIMEOUT {
            return Err(ConfigError::new(format!(
                "worker.max_timeout must be at most {MAX_TIMEOUT}"
            )));
        }
        if self.worker.timeout > self.worker.max_timeout {
            return Err(ConfigError::new(
                "worker.timeout must not exceed worker.max_timeout",
            ));
        }
        if let Some(url) = &self.trace_url
            && !url.contains("{trace_id}")
        {
            return Err(ConfigError::new("trace_url must contain {trace_id}"));
        }
        if let Some(url) = &self.public_url
            && !(matches!(url.scheme(), "http" | "https")
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none())
        {
            return Err(ConfigError::new(
                "public_url must be an http or https URL without a query, a fragment or a user",
            ));
        }
        // native-tls would trust the system store only, and drop the file silently
        if cfg!(not(feature = "rustls")) && self.ca_file.is_some() {
            return Err(ConfigError::new(
                "ca_file needs the rustls feature: a native-tls build trusts the system store only",
            ));
        }
        // the API would take jobs that no worker can send
        if cfg!(not(feature = "kafka")) && !self.kafka.is_empty() {
            return Err(ConfigError::new(
                "kafka needs the kafka feature: this build has no Kafka client",
            ));
        }
        Ok(())
    }
}

/// What an instance does. A process runs the set of roles it is given ([`Roles`]); the probes
/// (`/live`, `/ready`), the heartbeat and the shutdown are not roles: every instance has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// `/to/*` and `/api/v1/*`: queues the jobs and manages them.
    Api,
    /// `/ui/*`: the pages. They read the database themselves, so the role needs no `Api`.
    Ui,
    /// Runs the jobs: calls the targets, writes the results, retries, sends the callbacks.
    Worker,
    /// Moves the due jobs to the queue, releases the stuck locks and the jobs of dead instances,
    /// records the metrics of the queue. At least one instance of the cluster must have it.
    Scheduler,
    /// Deletes what is older than its retention period; without one it is not run.
    Retention,
}

impl Role {
    const ALL: [Role; 5] = [
        Role::Api,
        Role::Ui,
        Role::Worker,
        Role::Scheduler,
        Role::Retention,
    ];

    /// The name in `--roles` and in `instances.roles`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::Api => "api",
            Role::Ui => "ui",
            Role::Worker => "worker",
            Role::Scheduler => "scheduler",
            Role::Retention => "retention",
        }
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let name = name.trim();
        Role::ALL
            .into_iter()
            .find(|role| role.as_str().eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                format!("unknown role {name:?}: api, ui, worker, scheduler or retention")
            })
    }
}

/// A set of [`Role`]s: all of them by default; `api,worker` on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roles(BTreeSet<Role>);

impl Roles {
    #[must_use]
    pub fn contains(&self, role: Role) -> bool {
        self.0.contains(&role)
    }

    /// Whether the instance answers clients, programs (the API) or people (the UI): the probes do not count.
    #[must_use]
    pub fn serves_clients(&self) -> bool {
        self.contains(Role::Api) || self.contains(Role::Ui)
    }

    /// Whether the instance runs the promoter: its keys come from the worker's completer, the API
    /// and the UI.
    #[must_use]
    pub fn runs_promoter(&self) -> bool {
        self.contains(Role::Worker) || self.serves_clients()
    }

    pub fn iter(&self) -> impl Iterator<Item = Role> + '_ {
        self.0.iter().copied()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The names, in the order of the roles: what the heartbeat writes.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.iter().map(Role::as_str).collect()
    }
}

impl Default for Roles {
    fn default() -> Self {
        Role::ALL.into_iter().collect()
    }
}

impl FromIterator<Role> for Roles {
    fn from_iter<I: IntoIterator<Item = Role>>(roles: I) -> Self {
        Roles(roles.into_iter().collect())
    }
}

impl FromStr for Roles {
    type Err = String;

    /// `api,worker`: names separated by commas, in any case and order; at least one.
    fn from_str(list: &str) -> Result<Self, Self::Err> {
        list.split(',').map(str::parse::<Role>).collect()
    }
}

impl fmt::Display for Roles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.names().join(","))
    }
}

/// The database of the queue.
#[derive(Clone)]
pub struct DbOptions {
    /// `postgres://user:pass@host/db`.
    pub url: String,
    /// Pool size; keep the sum over the instances below the Postgres `max_connections`.
    pub connections: u32,
    /// Postgres schema of the tables and functions, created when missing.
    pub schema: String,
    /// Create the schema when missing; false when it exists already and the role may not
    /// create schemas (`CREATE` on the database).
    pub create_schema: bool,
    /// `statement_timeout` of the services' connections: the server ends a statement they no
    /// longer wait for.
    pub statement_timeout: Option<Duration>,
}

impl DbOptions {
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            connections: DEFAULT_DB_CONNECTIONS,
            schema: DEFAULT_SCHEMA.to_owned(),
            create_schema: true,
            statement_timeout: None,
        }
    }
}

/// Not derived: the URL holds the password.
impl fmt::Debug for DbOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // every field named: a new one must be decided on here
        let Self {
            url: _,
            connections,
            schema,
            create_schema,
            statement_timeout,
        } = self;
        f.debug_struct("DbOptions")
            .field("url", &"<redacted>")
            .field("connections", connections)
            .field("schema", schema)
            .field("create_schema", create_schema)
            .field("statement_timeout", statement_timeout)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct SchedulerOptions {
    pub poll_interval: Duration,
    /// Max jobs moved from `scheduled` to `enqueued` by one statement.
    pub prefetch: u16,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(1),
            prefetch: 1000,
        }
    }
}

/// What the `retention` role deletes, and after how long.
#[derive(Debug, Clone)]
pub struct RetentionOptions {
    /// The `completed` and `cancelled` jobs, and the stopped instances; `None` keeps them.
    pub jobs: Option<Duration>,
    /// The `failed` jobs (the dead letters); `None` keeps them.
    pub failed: Option<Duration>,
}

impl RetentionOptions {
    /// A period is set: the `retention` role has something to do.
    #[must_use]
    pub fn retains(&self) -> bool {
        self.jobs.is_some() || self.failed.is_some()
    }
}

impl Default for RetentionOptions {
    fn default() -> Self {
        Self {
            jobs: Some(Duration::from_secs(7 * 86_400)),
            failed: Some(Duration::from_secs(30 * 86_400)),
        }
    }
}

/// A period as people write it: `7d`, `2d10h`, `90m`, `1w`, `P7D`; days are 24 hours, months
/// and years are refused (their length varies), zero is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period(pub Option<Duration>);

impl FromStr for Period {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if text == "0" {
            return Ok(Period(None));
        }
        let span: jiff::Span = text
            .parse()
            .map_err(|err| format!("{text:?} is not a period like 7d or 2d10h: {err}"))?;
        let signed = span
            .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
            .map_err(|err| format!("{text:?}: {err}"))?;
        let duration = Duration::try_from(signed).map_err(|_| format!("{text:?} is negative"))?;
        Ok(Period((!duration.is_zero()).then_some(duration)))
    }
}

impl fmt::Display for Period {
    /// `7d`, `2d 10h`, `1h 30m`; `0` for none.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(duration) = self.0 else {
            return f.write_str("0");
        };
        let round = jiff::SpanRound::new()
            .largest(jiff::Unit::Day)
            .relative(jiff::SpanRelativeTo::days_are_24_hours());
        match jiff::Span::try_from(duration).and_then(|span| span.round(round)) {
            Ok(span) => write!(f, "{span:#}"),
            Err(_) => write!(f, "{} s", duration.as_secs()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkerOptions {
    /// Worker tasks; `workers * prefetch` jobs are in flight in all.
    pub workers: usize,
    /// First pause before polling an empty queue again; it doubles up to `max_poll_interval`.
    pub poll_interval: Duration,
    pub max_poll_interval: Duration,
    /// A job queued by the API, the UI or the scheduler wakes the worker; `false`: `--no-wake`.
    pub wake: bool,
    /// Jobs a worker holds and runs at once (and claims in one fetch).
    pub prefetch: u16,
    /// The timeout of a job that sets none, in milliseconds; not above `max_timeout`.
    pub timeout: u32,
    /// Upper bound for the per-job `_timeout`, in milliseconds; at most [`MAX_TIMEOUT`].
    pub max_timeout: u32,
    /// The longest response body a job takes: a longer one fails the job.
    pub max_response_size: usize,
    /// On shutdown, how long the running jobs may finish; the rest are released.
    pub shutdown_timeout: Duration,
    /// Sign the deliveries and the callbacks; `None`: they are not signed.
    pub signing_keys: Option<SigningKeys>,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            workers: 16,
            poll_interval: Duration::from_millis(200),
            max_poll_interval: Duration::from_millis(1000),
            wake: true,
            prefetch: 4,
            timeout: 3000,
            max_timeout: 300_000,
            max_response_size: DEFAULT_MAX_RESPONSE_SIZE,
            shutdown_timeout: Duration::from_secs(20),
            signing_keys: None,
        }
    }
}

#[cfg(test)]
impl WorkerOptions {
    /// Options for a unit test.
    pub(crate) fn for_tests() -> Self {
        Self {
            workers: 1,
            poll_interval: Duration::from_secs(1),
            max_poll_interval: Duration::from_secs(1),
            prefetch: 1,
            shutdown_timeout: Duration::from_secs(1),
            ..Self::default()
        }
    }
}

/// A schema name that is safe to quote into SQL: lower case letters, digits and `_`.
pub(crate) fn check_schema(name: &str) -> Result<(), ConfigError> {
    let mut chars = name.chars();
    let valid = name.len() <= 63
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if valid && !name.starts_with("pg_") {
        Ok(())
    } else {
        Err(ConfigError::new(format!(
            "db schema {name:?}: use up to 63 characters of a-z, 0-9 and _, starting with a letter or _, not pg_*"
        )))
    }
}

#[test]
fn schema_names() {
    for ok in ["irisqo", "_q", "queue_2", "a"] {
        assert!(check_schema(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "Irisqo",
        "2q",
        "a-b",
        "a\"b",
        "pg_catalog",
        "public;drop",
    ] {
        assert!(check_schema(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_defaults_are_valid_and_the_password_is_not_shown() {
    let options = Options::new("postgres://user:s3cr3t@localhost/irisqo");
    options.validate().expect("the defaults work");
    assert!(!format!("{options:?}").contains("s3cr3t"));
}

#[test]
fn a_ca_file_needs_rustls() {
    let mut options = Options::new("postgres://localhost/irisqo");
    options.ca_file = Some("ca.pem".into());
    assert_eq!(options.validate().is_err(), cfg!(not(feature = "rustls")));
}

#[test]
fn a_setting_that_cannot_work_is_named() {
    let bad = |change: fn(&mut Options)| {
        let mut options = Options::new("postgres://localhost/irisqo");
        change(&mut options);
        options.validate().expect_err("invalid").to_string()
    };
    assert!(bad(|o| o.db.url.clear()).contains("database URL"));
    assert!(bad(|o| o.db.schema = "Public".into()).contains("schema"));
    assert!(bad(|o| o.db.connections = 0).contains("db.connections"));
    assert!(bad(|o| o.db.connections = 8).contains("above 8"));
    assert!(bad(|o| o.worker.workers = 0).contains("worker.workers"));
    assert!(bad(|o| o.worker.timeout = o.worker.max_timeout + 1).contains("max_timeout"));
    assert!(bad(|o| o.worker.max_timeout = MAX_TIMEOUT + 1).contains("at most 999999999"));
    assert!(bad(|o| o.trace_url = Some("http://t/".into())).contains("{trace_id}"));
    // under 1 ms it would be sent as `0ms`, no limit at all; past the deadline nobody waits for it
    for timeout in [
        Duration::ZERO,
        Duration::from_micros(500),
        DB_DEADLINE + Duration::from_millis(1),
    ] {
        let mut options = Options::new("postgres://localhost/irisqo");
        options.db.statement_timeout = Some(timeout);
        let err = options.validate().expect_err("out of range").to_string();
        assert!(err.contains("statement_timeout"), "{timeout:?}");
    }
    for url in [
        "ftp://irisqo.example",
        "https://irisqo.example/?a=1",
        "https://irisqo.example/#a",
        "https://user:pass@irisqo.example",
    ] {
        let mut options = Options::new("postgres://localhost/irisqo");
        options.public_url = Some(url.parse().unwrap());
        let err = options.validate().expect_err(url).to_string();
        assert!(err.contains("public_url"), "{url}");
    }
}

#[test]
fn roles_are_parsed_by_name() {
    let roles: Roles = " Worker , api,worker".parse().expect("roles");
    assert_eq!(
        roles.names(),
        ["api", "worker"],
        "a set, in the order of the roles"
    );
    assert_eq!(roles.to_string(), "api,worker");
    assert_eq!(
        Roles::default().to_string(),
        "api,ui,worker,scheduler,retention"
    );
    for name in Role::ALL {
        assert_eq!(name.as_str().parse(), Ok(name));
    }
    for bad in ["", ",", "api,", "http", "relay", "api worker"] {
        assert!(bad.parse::<Roles>().is_err(), "{bad:?}");
    }
}

#[test]
fn retention_runs_only_with_a_retention_time() {
    let mut options = Options::new("postgres://localhost/irisqo");
    assert!(options.effective_roles().contains(Role::Retention));
    options.retention.jobs = None;
    assert!(
        options.effective_roles().contains(Role::Retention),
        "the failed jobs are still purged"
    );
    options.retention.failed = None;
    assert!(!options.effective_roles().contains(Role::Retention));
    options.validate().expect("the others still run");

    options.roles = "retention".parse().expect("roles");
    let err = options.validate().expect_err("nothing to run");
    assert!(err.to_string().contains("no role"), "{err}");
}

#[test]
fn the_service_pool_is_sized_by_the_roles() {
    let services = |roles: &str| {
        let mut options = Options::new("postgres://localhost/irisqo");
        options.roles = roles.parse().expect("roles");
        options.service_connections()
    };
    // heartbeat 1 and spare 1 always, the promoter 1 with worker, api or ui
    assert_eq!(services("api,ui"), 3);
    assert_eq!(services("worker"), 5);
    assert_eq!(services("scheduler"), 4);
    assert_eq!(services("retention"), 3);
    assert_eq!(services("api,ui,worker,scheduler,retention"), 8);
    // a worker that may get a body above 1 MiB writes it on its own connection
    let mut options = Options::new("postgres://localhost/irisqo");
    options.roles = "worker".parse().expect("roles");
    options.worker.max_response_size = LARGE_RESPONSE;
    assert_eq!(options.service_connections(), 5);
    options.worker.max_response_size = LARGE_RESPONSE + 1;
    assert_eq!(options.service_connections(), 6);
    let mut options = Options::new("postgres://localhost/irisqo");
    options.db.connections = 32;
    assert_eq!(options.http_connections(), 24);
}

#[test]
fn periods_are_parsed_as_people_write_them() {
    let hours = |h: u64| Ok(Period(Some(Duration::from_secs(h * 3600))));
    assert_eq!("7d".parse(), hours(168));
    assert_eq!("2d10h".parse(), hours(58));
    assert_eq!(" 2d 10h ".parse(), hours(58));
    assert_eq!("1w".parse(), hours(168));
    assert_eq!("P30D".parse(), hours(720));
    assert_eq!("0".parse(), Ok(Period(None)));
    assert_eq!(
        "0d".parse(),
        Ok(Period(None)),
        "a zero period is none, never purge-all"
    );
    for bad in ["", "7", "-1d", "1mo", "1y", "1.5d", "seven days"] {
        assert!(bad.parse::<Period>().is_err(), "{bad:?}");
    }
    let period = |secs| Period(Some(Duration::from_secs(secs))).to_string();
    assert_eq!(period(58 * 3600), "2d 10h");
    assert_eq!(period(30 * 86_400), "30d");
    assert_eq!(Period(None).to_string(), "0");
}

#[test]
fn kafka_needs_its_feature() {
    let settings = super::KafkaSettings::parse("bootstrap.servers=b:9092").expect("settings");
    let mut options = Options::new("postgres://x");
    options.kafka = KafkaClusters::from([("c".to_owned(), settings)]);
    assert_eq!(options.validate().is_err(), cfg!(not(feature = "kafka")));
}
