//! Values with a rule of their own: one that exists is valid. A request has them as they came and
//! makes them in its validation, so every wrong field is reported. None has a `sqlx::Type`: it
//! would build one from the database without the check.

use std::ops::Deref;

use chrono::{DateTime, TimeDelta, Utc};

use super::{Params, new_ulid};

/// The idempotency key of a job or a batch, the id of a schedule: 1 to 255 visible ASCII
/// characters, so always a header value (`Irisqo-Job-Key`). `enqueue_v1` checks the same.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobKey(String);

impl JobKey {
    pub const RULE: &str = "must be 1 to 255 visible ASCII characters, no space";

    /// A new key of a callback job.
    pub fn of_callback() -> Self {
        JobKey(format!("cb_{}", new_ulid()))
    }

    /// The key of the query, if it has one.
    pub(crate) fn read(params: &mut Params<'_>) -> Option<Self> {
        params.parse("key", Self::RULE, |key| Self::try_from(key.to_owned()).ok())
    }
}

impl TryFrom<String> for JobKey {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = (1..=255).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic());
        valid.then_some(JobKey(value)).ok_or(Self::RULE)
    }
}

impl Deref for JobKey {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<JobKey> for String {
    fn from(key: JobKey) -> Self {
        key.0
    }
}

/// The seconds of `delay`: what `schedules.delay` (an `int`) and `enqueue_v1` take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delay(i32);

impl Delay {
    pub const RULE: &str = "must be at most 999999999";
    const MAX: i32 = 999_999_999;

    pub const fn secs(self) -> i32 {
        self.0
    }

    pub fn after(self, time: DateTime<Utc>) -> DateTime<Utc> {
        time + TimeDelta::seconds(i64::from(self.0))
    }
}

impl TryFrom<i64> for Delay {
    type Error = &'static str;

    fn try_from(secs: i64) -> Result<Self, Self::Error> {
        i32::try_from(secs)
            .ok()
            .filter(|secs| (0..=Self::MAX).contains(secs))
            .map(Delay)
            .ok_or(Self::RULE)
    }
}

/// The `limit` of a list: 1 to `MAX` rows, `DEFAULT` when absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageSize<const MAX: u16, const DEFAULT: u16>(u16);

impl<const MAX: u16, const DEFAULT: u16> PageSize<MAX, DEFAULT> {
    pub(crate) fn read(params: &mut Params<'_>) -> Self {
        PageSize(params.number("limit", 1..=MAX).unwrap_or(DEFAULT))
    }

    pub fn get(self) -> i32 {
        i32::from(self.0)
    }

    pub fn rows(self) -> usize {
        usize::from(self.0)
    }

    /// The rows to read: one more tells whether there is a next page.
    pub fn with_next(self) -> i32 {
        self.get() + 1
    }
}

#[test]
fn job_key_takes_visible_ascii_only() {
    for (key, valid) in [
        ("order-42", true),
        ("a/b?c", true),
        (&*"k".repeat(255), true),
        (&*"k".repeat(256), false),
        ("", false),
        ("a b", false),
        ("ключ", false),
        ("a\0", false),
    ] {
        assert_eq!(JobKey::try_from(key.to_owned()).is_ok(), valid, "{key}");
    }
    assert!(JobKey::try_from(String::from(JobKey::of_callback())).is_ok());
}

#[test]
fn delay_takes_up_to_its_maximum() {
    assert_eq!(
        Delay::try_from(999_999_999).map(Delay::secs),
        Ok(999_999_999)
    );
    for secs in [-1, 1_000_000_000, i64::MAX] {
        assert_eq!(Delay::try_from(secs), Err(Delay::RULE), "{secs}");
    }
}
