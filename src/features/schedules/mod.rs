pub use db::{ScheduleQuery, ScheduleView, advance, list_view, pause, resume};
pub use http::routes;
pub use job_schedule::{JobSchedule, ScheduleRule};
pub use schedule_row::ScheduleRow;

pub mod db;
pub(crate) mod http;
mod job_schedule;
mod schedule_row;

/// A schedule id as one path segment: it may contain `/`, `?` or a space.
pub fn path_segment(id: &str) -> String {
    // form encoding writes a space as `+`, a path needs `%20`; a `+` itself is already `%2B`
    url::form_urlencoded::byte_serialize(id.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}
