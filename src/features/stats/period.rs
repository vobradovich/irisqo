use chrono::{DateTime, Duration, Utc};

use crate::db::stats::SlotRow;

/// A period of the statistics, by slots: an hour by the minute, 6 hours by 5 minutes, 24 hours by
/// the hour, 7 days by 6 hours, 30 days by the day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, utoipa::ToSchema)]
pub enum Period {
    #[serde(rename = "1h")]
    Hour,
    #[serde(rename = "6h")]
    SixHours,
    #[default]
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
}

impl Period {
    pub const ALL: [Period; 5] = [
        Period::Hour,
        Period::SixHours,
        Period::Day,
        Period::Week,
        Period::Month,
    ];

    /// The periods of a schedule: its completed runs are kept 7 days.
    pub const SCHEDULE: [Period; 4] = [Period::Hour, Period::SixHours, Period::Day, Period::Week];

    /// The periods of the tops of jobs: `stats_top` keeps a day.
    pub const TOP: [Period; 3] = [Period::Hour, Period::SixHours, Period::Day];

    pub const fn as_str(self) -> &'static str {
        match self {
            Period::Hour => "1h",
            Period::SixHours => "6h",
            Period::Day => "24h",
            Period::Week => "7d",
            Period::Month => "30d",
        }
    }

    /// The width of a slot and the number of slots.
    pub const fn slots(self) -> (Duration, i32) {
        match self {
            Period::Hour => (Duration::minutes(1), 60),
            Period::SixHours => (Duration::minutes(5), 72),
            Period::Day => (Duration::hours(1), 24),
            Period::Week => (Duration::hours(6), 28),
            Period::Month => (Duration::days(1), 30),
        }
    }

    pub fn until(self, since: DateTime<Utc>) -> DateTime<Utc> {
        let (step, n) = self.slots();
        since + step * n
    }

    /// `at` cut to the start of its slot.
    pub fn cut(self, at: DateTime<Utc>) -> DateTime<Utc> {
        let (step, _) = self.slots();
        // not `duration_trunc`: it fails before 1677
        let start = at.timestamp().div_euclid(step.num_seconds()) * step.num_seconds();
        DateTime::from_timestamp(start, 0).unwrap_or(at)
    }

    /// The start of the first slot that is all after `at`.
    pub fn first_after(self, at: DateTime<Utc>) -> DateTime<Utc> {
        let (step, _) = self.slots();
        let cut = self.cut(at);
        if cut < at { cut + step } else { cut }
    }

    /// The start of the first slot: `at`, a past period, or the latest one when `at` is not before it.
    pub fn since(self, now: DateTime<Utc>, at: Option<DateTime<Utc>>) -> DateTime<Utc> {
        let latest = self.latest(now);
        at.map_or(latest, |at| self.cut(at).min(latest))
    }

    /// The start of the latest period: its last slot is the current one.
    pub fn latest(self, now: DateTime<Utc>) -> DateTime<Utc> {
        let (step, n) = self.slots();
        self.cut(now) + step - step * n
    }
}

/// Finished jobs of a slot or of the period.
#[derive(Debug, Clone, Default)]
pub struct Totals {
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub retried: i64,
    pub released: i64,
    /// Runs of a schedule made by a run now, whatever their outcome; none in the queue stats.
    pub manual: i64,
    pub(super) dur_sum: f64,
    pub(super) dur_count: i64,
    pub(super) dur_max: f64,
}

impl Totals {
    pub fn add(&mut self, row: &SlotRow) {
        // every column: a new one of `stats` must be added here or ignored by name
        let SlotRow {
            slot: _,
            completed,
            failed,
            cancelled,
            retried,
            released,
            dur_sum,
            dur_count,
            dur_max,
        } = row;
        self.completed += completed;
        self.failed += failed;
        self.cancelled += cancelled;
        self.retried += retried;
        self.released += released;
        self.dur_sum += dur_sum;
        self.dur_count += dur_count;
        self.dur_max = self.dur_max.max(*dur_max);
    }

    /// The average seconds of the jobs that have a duration, none without one.
    pub fn avg_seconds(&self) -> Option<f64> {
        #[allow(clippy::cast_precision_loss)]
        (self.dur_count > 0).then_some(self.dur_sum / self.dur_count as f64)
    }

    pub fn max_seconds(&self) -> Option<f64> {
        (self.dur_count > 0).then_some(self.dur_max)
    }
}

/// The slots of a period, each with its start, and their sum.
#[derive(Debug)]
pub struct Slots {
    pub slots: Vec<(DateTime<Utc>, Totals)>,
    pub totals: Totals,
}

impl Slots {
    /// From the rows of the period, each with the runs now of it (none for the queue); a row
    /// outside of it is left out.
    pub fn fill<'a>(
        period: Period,
        since: DateTime<Utc>,
        rows: impl IntoIterator<Item = (&'a SlotRow, i64)>,
    ) -> Self {
        let (step, n) = period.slots();
        let mut slots: Vec<(DateTime<Utc>, Totals)> = (0..n)
            .map(|i| (since + step * i, Totals::default()))
            .collect();
        let mut totals = Totals::default();
        for (row, manual) in rows {
            // not `/`: it rounds the slot before the first one to 0
            let slot = (row.slot - since)
                .num_seconds()
                .div_euclid(step.num_seconds());
            if let Some((_, t)) = usize::try_from(slot).ok().and_then(|i| slots.get_mut(i)) {
                for t in [t, &mut totals] {
                    t.add(row);
                    t.manual += manual;
                }
            }
        }
        Slots { slots, totals }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().expect("time")
    }

    #[test]
    fn latest_period_ends_with_current_slot() {
        let now = at("2026-12-15T10:30:20Z");
        // the last slot holds 10:30
        assert_eq!(Period::Hour.since(now, None), at("2026-12-15T09:31:00Z"));
        assert_eq!(
            Period::SixHours.since(now, None),
            at("2026-12-15T04:35:00Z")
        );
        assert_eq!(Period::Day.since(now, None), at("2026-12-14T11:00:00Z"));
        assert_eq!(Period::Week.since(now, None), at("2026-12-08T12:00:00Z"));
    }

    #[test]
    fn past_period_starts_at_its_slot_up_to_latest() {
        let now = at("2026-12-15T10:30:20Z");
        assert_eq!(
            Period::Day.since(now, Some(at("2026-12-10T00:00:00Z"))),
            at("2026-12-10T00:00:00Z")
        );
        // cut to its step
        assert_eq!(
            Period::Hour.since(now, Some(at("2026-12-10T05:07:30Z"))),
            at("2026-12-10T05:07:00Z")
        );
        assert_eq!(
            Period::Day.since(now, Some(at("2026-12-15T09:00:00Z"))),
            Period::Day.since(now, None)
        );
    }

    #[test]
    fn cut_starts_slot_at_any_time() {
        for (time, start) in [
            ("2026-12-10T05:07:30.5Z", "2026-12-10T00:00:00Z"),
            ("2026-12-10T06:00:00Z", "2026-12-10T06:00:00Z"),
            ("1969-12-31T23:59:59Z", "1969-12-31T18:00:00Z"),
            ("1600-01-01T12:34:56Z", "1600-01-01T12:00:00Z"),
        ] {
            assert_eq!(Period::Week.cut(at(time)), at(start), "{time}");
        }
    }

    #[test]
    fn first_after_is_start_of_whole_slot() {
        assert_eq!(
            Period::Day.first_after(at("2026-12-10T05:07:30Z")),
            at("2026-12-10T06:00:00Z")
        );
        assert_eq!(
            Period::Day.first_after(at("2026-12-10T05:00:00Z")),
            at("2026-12-10T05:00:00Z")
        );
    }

    #[test]
    fn fill_leaves_out_rows_outside_period() {
        let since = at("2026-12-10T00:00:00Z");
        let row = |slot: &str| SlotRow {
            slot: at(slot),
            completed: 1,
            failed: 0,
            cancelled: 0,
            retried: 0,
            released: 0,
            dur_sum: 0.0,
            dur_count: 0,
            dur_max: 0.0,
        };
        let rows = [
            row("2026-12-09T23:59:00Z"),
            row("2026-12-10T00:59:00Z"),
            row("2026-12-11T00:00:00Z"),
        ];
        let Slots { slots, totals } =
            Slots::fill(Period::Day, since, rows.iter().map(|row| (row, 0)));
        assert_eq!((slots.len(), totals.completed), (24, 1));
        assert_eq!(slots[0].1.completed, 1);
    }

    #[test]
    fn as_str_is_name_in_json() {
        for period in Period::ALL {
            assert_eq!(
                serde_json::to_value(period).expect("json"),
                period.as_str(),
                "{period:?}"
            );
        }
    }
}
