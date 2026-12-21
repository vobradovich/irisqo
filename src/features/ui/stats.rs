//! Stats: the finished jobs of a period from the closed buckets of `stats`, the tops of `stats_top`
//! for 24 hours at most, and the schedules whose last run failed.

use std::sync::Arc;

use askama::Template;
use askama_web::WebTemplate;
use axum::{
    extract::{RawQuery, State},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, DurationRound, Utc};
use url::form_urlencoded;

use super::{
    FilterLink, Nav, server_error,
    views::{Segment, attempts, elapsed, filters, max_attempts, method_url},
};
use crate::{
    db::jobview::JobStatus,
    db::stats::{FailedSchedule, STATS_KEPT, TOP_KEPT, TopBy, TopJob},
    features::stats::{Period, Slots, Totals},
    models::{AppState, Error},
};

/// What only the pages know of a period.
impl Period {
    /// The period and the start of a past one (`at`, RFC 3339) of the query; an invalid value is
    /// ignored.
    pub(super) fn parse(query: Option<&str>, periods: &[Period]) -> (Self, Option<DateTime<Utc>>) {
        let mut period = Period::default();
        let mut at = None;
        for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match &*key {
                "period" => {
                    if let Some(&p) = periods.iter().find(|p| p.as_str() == value) {
                        period = p;
                    }
                }
                "at" => {
                    at = DateTime::parse_from_rfc3339(&value)
                        .ok()
                        .map(|at| at.to_utc())
                }
                _ => {}
            }
        }
        (period, at)
    }

    /// The period a bar opens, and the start of it from the start of the bar.
    pub(super) fn zoom(self, bar: DateTime<Utc>) -> Option<(Period, DateTime<Utc>)> {
        match self {
            Period::Hour => None,
            Period::SixHours => Some((
                Period::Hour,
                bar.duration_trunc(Duration::hours(1)).unwrap_or(bar),
            )),
            Period::Day => Some((Period::Hour, bar)),
            Period::Week => Some((Period::SixHours, bar)),
            Period::Month => Some((Period::Day, bar)),
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Period::Hour => "1 hour",
            Period::SixHours => "6 hours",
            Period::Day => "24 hours",
            Period::Week => "7 days",
            Period::Month => "30 days",
        }
    }

    /// The time of a bar under the chart.
    pub(super) fn axis(self, at: DateTime<Utc>) -> String {
        match self {
            Period::Hour | Period::SixHours | Period::Day => at.format("%H:%M").to_string(),
            Period::Week => at.format("%b %d %H:%M").to_string(),
            Period::Month => at.format("%b %d").to_string(),
        }
    }
}

impl Totals {
    pub fn total(&self) -> i64 {
        self.completed + self.failed + self.cancelled + self.manual
    }

    /// The average duration of the jobs that have one.
    pub fn avg(&self) -> String {
        self.avg_seconds().map_or_else(|| "-".to_owned(), elapsed)
    }

    pub fn max(&self) -> String {
        self.max_seconds().map_or_else(|| "-".to_owned(), elapsed)
    }
}

/// How the jobs of a part of a bar ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Failed,
    Cancelled,
    /// A run now of a schedule.
    Manual,
}

impl Outcome {
    /// The CSS class of its color: `bar-completed`...
    pub const fn as_str(self) -> &'static str {
        match self {
            Outcome::Completed => "completed",
            Outcome::Failed => "failed",
            Outcome::Cancelled => "cancelled",
            Outcome::Manual => "manual",
        }
    }
}

/// A part of a bar, in the units of the `viewBox`.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub outcome: Outcome,
    pub y: f64,
    pub height: f64,
}

/// A bar of the chart: completed, failed and cancelled stacked from the bottom, and the text of
/// its tooltip.
pub struct Bar {
    pub x: u32,
    pub parts: Vec<Part>,
    /// `Dec 15 10:05 – 10:10 UTC`, or `Dec 15 UTC` for a day.
    pub when: String,
    pub totals: Totals,
    /// The page of its period, none for a minute.
    pub href: Option<String>,
    /// It holds minutes not closed yet: counted live, it may still grow.
    pub open: bool,
}

/// The time of a bar in its tooltip.
pub(super) fn when(at: DateTime<Utc>, step: Duration) -> String {
    let end = at + step;
    let midnight = |t: DateTime<Utc>| t.time() == chrono::NaiveTime::MIN;
    if midnight(at) && midnight(end) {
        let last = end - Duration::days(1);
        if last == at {
            format!("{} UTC", at.format("%b %d"))
        } else {
            format!("{} – {} UTC", at.format("%b %d"), last.format("%b %d"))
        }
    } else if at.date_naive() == end.date_naive() || midnight(end) {
        format!("{} – {} UTC", at.format("%b %d %H:%M"), end.format("%H:%M"))
    } else {
        format!(
            "{} – {} UTC",
            at.format("%b %d %H:%M"),
            end.format("%b %d %H:%M")
        )
    }
}

/// The bars of the chart: its `viewBox` is `BAR_STEP * bars` wide and `CHART_HEIGHT` high.
const BAR_STEP: u32 = 10;
const CHART_HEIGHT: f64 = 100.0;

/// `open_from`: where the closed buckets end; `href`: the page of a
/// shorter period from its start.
fn bars(
    slots: &[(DateTime<Utc>, Totals)],
    period: Period,
    open_from: Option<DateTime<Utc>>,
    href: impl Fn(Period, DateTime<Utc>) -> String,
) -> Vec<Bar> {
    let (step, _) = period.slots();
    let max = slots
        .iter()
        .map(|(_, t)| t.total())
        .max()
        .unwrap_or(0)
        .max(1);
    #[allow(clippy::cast_precision_loss)]
    let scale = CHART_HEIGHT / max as f64;
    slots
        .iter()
        .zip(0..)
        .map(|((at, t), i)| {
            let mut y = CHART_HEIGHT;
            let mut parts = Vec::with_capacity(4);
            for (outcome, n) in [
                (Outcome::Completed, t.completed),
                (Outcome::Failed, t.failed),
                (Outcome::Cancelled, t.cancelled),
                (Outcome::Manual, t.manual),
            ] {
                #[allow(clippy::cast_precision_loss)]
                let height = n as f64 * scale;
                if height > 0.0 {
                    y -= height;
                    parts.push(Part { outcome, y, height });
                }
            }
            Bar {
                x: i * BAR_STEP,
                parts,
                when: when(*at, step),
                totals: t.clone(),
                href: period.zoom(*at).map(|(p, start)| href(p, start)),
                open: open_from.is_some_and(|from| *at + step > from),
            }
        })
        .collect()
}

/// The chart of a period (`partials/chart.html`): its bars and the times under them.
pub struct Chart {
    pub bars: Vec<Bar>,
    pub width: u32,
    pub first: String,
    pub last: String,
    /// What the bars count, for a screen reader: `Finished jobs, last 24 hours`.
    pub label: String,
    /// It counts the runs now of a schedule: they are in its legend.
    pub manual: bool,
}

/// What a chart counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChartOf {
    /// The finished jobs of the queue.
    Jobs,
    /// The runs of a schedule, its runs now apart.
    Runs,
}

impl Chart {
    /// `range`: of the period, for its label; `open_from` and `href`: as of [`bars`].
    pub(super) fn new(
        of: ChartOf,
        range: &str,
        slots: &[(DateTime<Utc>, Totals)],
        period: Period,
        open_from: Option<DateTime<Utc>>,
        href: impl Fn(Period, DateTime<Utc>) -> String,
    ) -> Self {
        let (label, manual) = match of {
            ChartOf::Jobs => (format!("Finished jobs, {range}"), false),
            ChartOf::Runs => (format!("Runs, {range}"), true),
        };
        let (_, n) = period.slots();
        let first = slots
            .first()
            .map(|(at, _)| period.axis(*at))
            .unwrap_or_default();
        let last = slots
            .last()
            .map(|(at, _)| period.axis(*at))
            .unwrap_or_default();
        Chart {
            bars: bars(slots, period, open_from, href),
            width: BAR_STEP * n.unsigned_abs(),
            first,
            last,
            label,
            manual,
        }
    }
}

/// The page of a period: the latest without `at`.
fn href(period: Period, at: Option<DateTime<Utc>>) -> String {
    let mut href = format!("/ui/stats?period={}", period.as_str());
    if let Some(at) = at {
        href += &format!("&at={}", at.format("%Y-%m-%dT%H:%M:%SZ"));
    }
    href
}

/// A round button beside the periods: to the period before, after, or the latest.
pub struct Step {
    /// None: there is none (before what is kept, or already the latest).
    pub href: Option<String>,
    pub label: &'static str,
    /// The arrow, an SVG path.
    pub path: &'static str,
}

/// Earlier, later and latest from the period at `since`; none earlier than `kept` back from now.
pub(super) fn steps(
    period: Period,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    kept: Duration,
    href: impl Fn(Option<DateTime<Utc>>) -> String,
) -> [Step; 3] {
    let (step, n) = period.slots();
    let span = step * n;
    let past = since < period.latest(now);
    let later = since + span;
    [
        Step {
            href: (since - span >= now - kept).then(|| href(Some(since - span))),
            label: "Earlier",
            path: "M19 12H5M11 6l-6 6 6 6",
        },
        Step {
            href: past.then(|| href((later < period.latest(now)).then_some(later))),
            label: "Later",
            path: "M5 12h14M13 6l6 6-6 6",
        },
        Step {
            href: past.then(|| href(None)),
            label: "Latest",
            path: "M4 12h12M11 6l6 6-6 6M20 5v14",
        },
    ]
}

pub struct TopJobView {
    pub id: i64,
    pub took: String,
    /// `2 / 4`, and the bar of the attempts beside it.
    pub attempt: String,
    pub segments: [Segment; 6],
    /// Completed, failed or cancelled: of the run in the top, not the last one.
    pub status: JobStatus,
    pub method: String,
    pub url: String,
}

impl TopJobView {
    fn new(job: &TopJob) -> Self {
        let TopJob {
            id,
            duration,
            attempt,
            status,
            meta,
        } = job;
        let (method, url) = meta
            .as_ref()
            .map(|meta| method_url(&meta.sink))
            .unwrap_or_default();
        // a job deleted since its run has no retry policy left: its attempt alone
        let max = meta.as_ref().map(|meta| max_attempts(meta.retry));
        let (attempt, segments) = attempts(*attempt, max);
        TopJobView {
            id: *id,
            took: elapsed(*duration),
            attempt,
            segments,
            status: *status,
            method,
            url,
        }
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "ui/stats.html")]
pub struct StatsPage {
    nav: Nav,
    periods: Vec<FilterLink>,
    /// `last 24 hours`, or the time of a past period: `Dec 14 UTC`.
    range: String,
    /// Earlier, later and the latest beside the periods.
    steps: [Step; 3],
    totals: Totals,
    chart: Chart,
    /// None: a period longer than a day, or older than `stats_top` keeps.
    tops: Option<Tops>,
    failed_schedules: Arc<Vec<FailedSchedule>>,
}

pub struct Tops {
    slowest: Vec<TopJobView>,
    retried: Vec<TopJobView>,
}

async fn load(
    state: &AppState,
    period: Period,
    at: Option<DateTime<Utc>>,
) -> Result<StatsPage, Error> {
    let now = Utc::now();
    let since = period.since(now, at);
    let past = since < period.latest(now);
    let (step, n) = period.slots();
    let (db, stats) = (&state.pool, &state.stats);
    let tops = async {
        if !Period::TOP.contains(&period) || since < now - TOP_KEPT {
            return Ok(None);
        }
        let (slowest, retried) = tokio::try_join!(
            stats.top_jobs(db, TopBy::Duration, period, since),
            stats.top_jobs(db, TopBy::Attempt, period, since),
        )?;
        let view = |jobs: &[TopJob]| jobs.iter().map(TopJobView::new).collect();
        Ok::<_, Error>(Some(Tops {
            slowest: view(&slowest),
            retried: view(&retried),
        }))
    };
    let (jobs, tops, failed_schedules) = tokio::try_join!(
        stats.jobs(db, period, since),
        tops,
        stats.failing_schedules(db),
    )?;
    let Slots { slots, totals } = &jobs.slots;
    let range = if past {
        when(since, step * n)
    } else {
        format!("last {}", period.label())
    };
    let chart = Chart::new(
        ChartOf::Jobs,
        &range,
        slots,
        period,
        Some(jobs.closed_until),
        |p, at| href(p, Some(at)),
    );
    Ok(StatsPage {
        nav: Nav::new(state, "stats"),
        periods: Period::ALL
            .into_iter()
            .map(|p| FilterLink {
                label: p.label(),
                href: href(p, None),
                current: p == period && !past,
            })
            .collect(),
        steps: steps(period, since, now, STATS_KEPT, |at| href(period, at)),
        range,
        chart,
        totals: totals.clone(),
        tops,
        failed_schedules,
    })
}

pub async fn stats_page(State(state): State<Arc<AppState>>, RawQuery(query): RawQuery) -> Response {
    let (period, at) = Period::parse(query.as_deref(), &Period::ALL);
    match load(&state, period, at).await {
        Ok(page) => page.into_response(),
        Err(err) => server_error(&err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::stats::SlotRow;

    fn row(completed: i64, failed: i64) -> SlotRow {
        SlotRow {
            slot: Utc::now(),
            completed,
            failed,
            cancelled: 0,
            retried: 0,
            released: 0,
            dur_sum: 0.0,
            dur_count: 0,
            dur_max: 0.0,
        }
    }

    #[test]
    fn when_names_whole_days_by_date_and_other_times_by_both_ends() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().expect("time");
        let day = at("2026-12-10T00:00:00Z");
        assert_eq!(when(day, Duration::days(1)), "Dec 10 UTC");
        assert_eq!(when(day, Duration::days(7)), "Dec 10 – Dec 16 UTC");
        assert_eq!(
            when(at("2026-12-10T23:00:00Z"), Duration::hours(1)),
            "Dec 10 23:00 – 00:00 UTC"
        );
        assert_eq!(
            when(at("2026-12-10T12:00:00Z"), Duration::days(1)),
            "Dec 10 12:00 – Dec 11 12:00 UTC"
        );
    }

    #[test]
    fn a_bar_opens_the_shorter_period_from_its_start() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().expect("time");
        let bar = at("2026-12-10T05:35:00Z");
        assert_eq!(Period::Hour.zoom(bar), None);
        assert_eq!(
            Period::SixHours.zoom(bar),
            Some((Period::Hour, at("2026-12-10T05:00:00Z")))
        );
        assert_eq!(Period::Month.zoom(bar), Some((Period::Day, bar)));
        assert_eq!(
            href(Period::Day, Some(at("2026-12-10T00:00:00Z"))),
            "/ui/stats?period=24h&at=2026-12-10T00:00:00Z"
        );
        assert_eq!(
            Period::parse(Some("period=24h&at=2026-12-10T00:00:00Z"), &Period::ALL),
            (Period::Day, Some(at("2026-12-10T00:00:00Z")))
        );
        assert_eq!(
            Period::parse(Some("at=yesterday"), &Period::ALL),
            (Period::Day, None)
        );
        assert_eq!(
            Period::parse(Some("period=30d"), &Period::SCHEDULE),
            (Period::Day, None)
        );
    }

    #[test]
    fn average_counts_only_the_jobs_with_a_duration_and_max_is_of_all_bars() {
        let mut totals = Totals::default();
        assert_eq!(
            (totals.avg(), totals.max()),
            ("-".to_owned(), "-".to_owned())
        );
        // two finished, one of them from a worker that did not write `started`
        totals.add(&SlotRow {
            dur_sum: 10.0,
            dur_count: 1,
            dur_max: 10.0,
            ..row(2, 0)
        });
        totals.add(&SlotRow {
            dur_sum: 2.0,
            dur_count: 1,
            dur_max: 2.0,
            ..row(1, 0)
        });
        assert_eq!(
            (totals.avg(), totals.max()),
            ("6.0 s".to_owned(), "10 s".to_owned())
        );
    }

    #[test]
    fn bars_stack_completed_failed_and_cancelled_from_the_bottom() {
        let mut t = Totals::default();
        t.add(&row(3, 1));
        let slots = vec![(Utc::now(), t), (Utc::now(), Totals::default())];
        let bars = bars(&slots, Period::Day, None, |_, _| String::new());
        let [first, second] = bars.as_slice() else {
            panic!("a bar per slot");
        };
        let part = |outcome, y, height| Part { outcome, y, height };
        assert_eq!(
            first.parts,
            vec![
                part(Outcome::Completed, 25.0, 75.0),
                part(Outcome::Failed, 0.0, 25.0)
            ]
        );
        assert!(second.parts.is_empty(), "an empty bar draws nothing");
    }
}
