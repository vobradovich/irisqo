use chrono::{DateTime, Utc};
use serde::Serialize;

use super::JobSchedule;
use crate::models::ParamError;

#[derive(Debug, Clone, sqlx::FromRow, Serialize, utoipa::ToSchema)]
pub struct ScheduleRow {
    pub schedule_id: String,
    pub rule: String,
    /// The IANA zone of a cron schedule.
    pub tz: String,
    pub until: Option<DateTime<Utc>>,
    pub next_id: Option<i64>,
    pub next_at: Option<DateTime<Utc>>,
    /// The last run created, excluding a run now; kept after its job is deleted.
    pub last_id: Option<i64>,
    pub paused: bool,
}

impl crate::models::Cursor for ScheduleRow {
    type Cursor = String;

    fn cursor(&self) -> String {
        self.schedule_id.clone()
    }
}

impl ScheduleRow {
    /// The rule of the schedule, parsed from its columns.
    pub fn schedule(&self) -> Result<JobSchedule, ParamError> {
        JobSchedule::from_row(&self.rule, &self.tz, self.until)
    }
}
