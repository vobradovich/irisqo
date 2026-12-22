use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt::Display,
    iter,
    ops::RangeInclusive,
    str::FromStr,
};

use axum::http::StatusCode;
use tokio::time::error::Elapsed;

use super::Problem;
use crate::features::{kafka::KafkaError, results::JobResult};

/// The problem type of [`Error::InvalidParams`] (RFC 9457 `type`), documented there.
pub const INVALID_PARAMS_TYPE: &str =
    "https://github.com/vobradovich/irisqo/blob/main/docs/problems.md#invalid-parameters";

/// A rejected request parameter (`url`, `_delay`, `_cron`...): the API returns them all
/// at once (RFC 9457 `errors` extension), the UI form shows each one next to its field.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ParamError {
    /// The field, as JSON names it (`delay`, `callback.url`, `jobs[3].url`), however the job came.
    #[schema(value_type = String)]
    pub parameter: Cow<'static, str>,
    /// What is wrong, for a human: "must be a number of seconds".
    pub detail: String,
}

impl ParamError {
    pub fn new(parameter: impl Into<Cow<'static, str>>, detail: impl Into<String>) -> Self {
        Self {
            parameter: parameter.into(),
            detail: detail.into(),
        }
    }

    /// The error of a field of `parent`: `callback.url` of `jobs[3]` is `jobs[3].callback.url`.
    #[must_use]
    pub fn under(self, parent: &str) -> Self {
        Self::new(format!("{parent}.{}", self.parameter), self.detail)
    }
}

/// What is wrong with a timeout that does not parse.
pub const MILLISECONDS_RULE: &str = "must be a positive number of milliseconds";

/// What is wrong with a priority that does not parse.
pub const PRIORITY_RULE: &str = "must be an integer from -2147483648 to 2147483647";

/// What an API request has in its query.
pub trait FromQuery: Sized {
    /// Reads every parameter; a wrong one is an error in `params`.
    fn from_query(params: &mut Params<'_>) -> Self;
}

/// Parameters as text by name (`/to/` without the `_` of its parameters): each one is parsed
/// on its own, and each one that does not parse is an error, named `prefix` and its name. One
/// that is never read is an error too: the list of the names that go to a parser and the
/// parser itself cannot differ without a test noticing it.
pub struct Params<'a> {
    values: &'a HashMap<String, String>,
    prefix: &'static str,
    read: HashSet<&'static str>,
    errors: Vec<ParamError>,
}

impl<'a> Params<'a> {
    pub fn new(values: &'a HashMap<String, String>, prefix: &'static str) -> Self {
        Self {
            values,
            prefix,
            read: HashSet::new(),
            errors: Vec::new(),
        }
    }

    /// The parameter `name` as it is.
    pub fn raw(&mut self, name: &'static str) -> Option<&'a str> {
        self.read.insert(name);
        self.values.get(name).map(String::as_str)
    }

    /// The parameter `name` parsed; `None` when it is absent, or when it does not parse, with an
    /// error that says `rule`.
    pub fn parse<T>(
        &mut self,
        name: &'static str,
        rule: &str,
        parse: impl FnOnce(&str) -> Option<T>,
    ) -> Option<T> {
        let parsed = parse(self.raw(name)?);
        if parsed.is_none() {
            self.error(name, rule);
        }
        parsed
    }

    /// A number in `range`.
    pub fn number<T>(&mut self, name: &'static str, range: RangeInclusive<T>) -> Option<T>
    where
        T: FromStr + PartialOrd + Display,
    {
        let rule = format!("must be a number from {} to {}", range.start(), range.end());
        self.parse(name, &rule, |value| {
            value.parse().ok().filter(|number| range.contains(number))
        })
    }

    /// A text without NUL, which Postgres cannot hold; not empty.
    pub fn text(&mut self, name: &'static str) -> Option<String> {
        self.parse(name, "must not be empty or have a NUL character", |text| {
            (!text.is_empty() && !text.contains('\0')).then(|| text.to_owned())
        })
    }

    /// One of `values`, by its name.
    pub fn one_of<T: Copy>(
        &mut self,
        name: &'static str,
        values: &[T],
        as_str: fn(T) -> &'static str,
    ) -> Option<T> {
        let names: Vec<_> = values.iter().map(|&value| as_str(value)).collect();
        let rule = format!("must be one of: {}", names.join(", "));
        self.parse(name, &rule, |text| {
            values.iter().copied().find(|&value| as_str(value) == text)
        })
    }

    pub fn error(&mut self, name: &str, detail: impl Into<String>) {
        let parameter = format!("{}{name}", self.prefix);
        self.errors.push(ParamError::new(parameter, detail));
    }

    /// The errors of the parameters that were read, with the ones given `twice`; the others are ignored.
    #[must_use = "the errors must be reported"]
    pub fn into_errors_of_read(mut self, twice: &[String]) -> Vec<ParamError> {
        for name in twice {
            if self.read.contains(name.as_str()) {
                self.error(name, "is given twice");
            }
        }
        self.errors
    }

    /// The errors of the parameters that did not parse, and of the ones that were not read.
    #[must_use = "the errors must be reported"]
    pub fn into_errors(mut self) -> Vec<ParamError> {
        let mut unread: Vec<&str> = (self.values.keys())
            .map(String::as_str)
            .filter(|name| !self.read.contains(name))
            .collect();
        unread.sort_unstable();
        for name in unread {
            self.error(name, "is not a parameter");
        }
        self.errors
    }
}

fn describe(errors: &[ParamError]) -> String {
    errors
        .iter()
        .map(|e| format!("{}: {}", e.parameter, e.detail))
        .collect::<Vec<_>>()
        .join("; ")
}

/// `err` and its causes: hyper itself says `client error (Connect)`, a cause says why.
pub(crate) fn with_causes(err: &(dyn core::error::Error + 'static)) -> String {
    iter::successors(Some(err), |&err| err.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

// region:    Error
#[derive(thiserror::Error, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum Error {
    #[error("Job Not Found - {0}")]
    JobNotFound(i64),

    /// No such job, or it is not processed yet.
    #[error("Result Not Found - {0}")]
    ResultNotFound(i64),

    #[error("Schedule Not Found - {0}")]
    ScheduleNotFound(String),

    #[error("Flow Not Found - {0}")]
    FlowNotFound(String),

    #[error("Batch Not Found - {0}")]
    BatchNotFound(i64),

    /// The batch has ended: there is nothing to cancel.
    #[error("Batch Finished - {0}")]
    BatchFinished(i64),

    /// Keys of the jobs of a new batch that other jobs have: every one of them, for a 409.
    #[error("Keys taken: {}", describe(.0))]
    KeysTaken(Vec<ParamError>),

    #[error("Too many jobs in a batch: {0}")]
    TooManyJobs(usize),

    /// The target did not answer within the timeout of the job.
    #[error(transparent)]
    Timeout(#[from] Elapsed),

    /// A database call past its deadline (`db::pool::bounded`): its connection is closed.
    #[error("database call past its deadline")]
    DbDeadline,

    /// A read behind a cache failed, now or a moment ago ([`super::Cached`], which logs why).
    #[error("temporarily unavailable")]
    Unavailable,

    #[error(transparent)]
    DbError(#[from] sqlx::Error),

    #[error(transparent)]
    IoError(#[from] std::io::Error),

    #[error(transparent)]
    HttpError(#[from] axum::http::Error),

    #[error("{}", with_causes(.0))]
    HyperError(#[from] hyper::Error),

    #[error("{}", with_causes(.0))]
    HyperClientError(#[from] hyper_util::client::legacy::Error),

    /// The request parameters are wrong: every one of them, for a 400.
    #[error("Invalid parameters: {}", describe(.0))]
    InvalidParams(Vec<ParamError>),

    #[error("Server Error")]
    ServerError(Box<JobResult>),

    #[error("Client Error")]
    ClientError(Box<JobResult>),

    /// The target address is not allowed (SSRF): never retried.
    #[error("Blocked target: {0}")]
    BlockedTarget(String),

    /// The message of a `kafka` job was not written.
    #[error(transparent)]
    Kafka(#[from] KafkaError),
}

impl Error {
    /// One invalid parameter.
    pub fn invalid(parameter: impl Into<Cow<'static, str>>, detail: impl Into<String>) -> Self {
        Error::InvalidParams(vec![ParamError::new(parameter, detail)])
    }

    /// A database error that may pass (lost connection, restart, deadlock, failover, a deadline): the
    /// write may be repeated.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::DbError(err) => match err {
                sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::Tls(_) => true,
                // read-only (25006), connection (08), deadlock (40), resources (53), shutdown (57)
                sqlx::Error::Database(err) => err.code().is_some_and(|code| {
                    code == "25006" || ["08", "40", "53", "57"].iter().any(|c| code.starts_with(c))
                }),
                // sqlx::Error is non-exhaustive
                _ => false,
            },
            Error::DbDeadline | Error::Unavailable => true,
            Error::JobNotFound(_)
            | Error::ResultNotFound(_)
            | Error::ScheduleNotFound(_)
            | Error::FlowNotFound(_)
            | Error::BatchNotFound(_)
            | Error::BatchFinished(_)
            | Error::KeysTaken(_)
            | Error::TooManyJobs(_)
            | Error::Timeout(_)
            | Error::IoError(_)
            | Error::HttpError(_)
            | Error::HyperError(_)
            | Error::HyperClientError(_)
            | Error::InvalidParams(_)
            | Error::ServerError(_)
            | Error::ClientError(_)
            | Error::Kafka(_)
            | Error::BlockedTarget(_) => false,
        }
    }
}

fn not_found(detail: String) -> Problem {
    Problem::new(StatusCode::NOT_FOUND).with_detail(detail)
}

/// RFC 9457 problem details. Only the invalid parameters are explained; any other
/// error is logged and answered with its status alone: no internals in the response.
impl From<Error> for Problem {
    fn from(item: Error) -> Problem {
        match item {
            Error::InvalidParams(errors) => {
                let detail = match errors.len() {
                    1 => "1 parameter is invalid.".to_owned(),
                    n => format!("{n} parameters are invalid."),
                };
                Problem::new(StatusCode::BAD_REQUEST)
                    .with_type(INVALID_PARAMS_TYPE, "Invalid parameters")
                    .with_detail(detail)
                    .with_errors(errors)
            }
            Error::JobNotFound(id) => not_found(format!("Job {id} does not exist.")),
            Error::ResultNotFound(id) => not_found(format!(
                "Job {id} has no result: it does not exist or is not processed yet."
            )),
            Error::ScheduleNotFound(id) => not_found(format!("Schedule {id} does not exist.")),
            Error::FlowNotFound(name) => not_found(format!("Flow {name} does not exist.")),
            Error::BatchNotFound(id) => not_found(format!("Batch {id} does not exist.")),
            Error::BatchFinished(id) => {
                Problem::new(StatusCode::CONFLICT).with_detail(format!("Batch {id} is finished."))
            }
            Error::KeysTaken(errors) => Problem::new(StatusCode::CONFLICT)
                .with_detail("Other jobs have keys of this batch.")
                .with_errors(errors),
            Error::TooManyJobs(jobs) => {
                Problem::new(StatusCode::PAYLOAD_TOO_LARGE).with_detail(format!(
                    "A batch has up to {} jobs, not {jobs}.",
                    crate::features::batches::MAX_JOBS
                ))
            }
            Error::Unavailable => Problem::new(StatusCode::SERVICE_UNAVAILABLE)
                .with_detail("The database did not answer in time or failed: try again."),
            Error::DbError(err) if crate::db::is_past_deadline(&err) => {
                let problem = Problem::from(Error::Unavailable);
                tracing::warn!(
                    trace_id = problem.trace_id,
                    "request past its deadline: {err}"
                );
                problem
            }
            Error::DbError(sqlx::Error::RowNotFound) => Problem::new(StatusCode::NOT_FOUND),
            Error::Timeout(_)
            | Error::DbDeadline
            | Error::DbError(_)
            | Error::IoError(_)
            | Error::HttpError(_)
            | Error::HyperError(_)
            | Error::HyperClientError(_)
            | Error::ServerError(_)
            | Error::ClientError(_)
            | Error::Kafka(_)
            | Error::BlockedTarget(_) => {
                let problem = Problem::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_detail("The request could not be processed, see the server logs.");
                tracing::error!(trace_id = problem.trace_id, "request failed: {:?}", item);
                problem
            }
        }
    }
}
