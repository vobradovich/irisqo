//! The statistics of the queue, for the API and the UI: every read goes through a cache, so a page
//! or a dashboard opened by many costs one read a second.

use std::{collections::HashMap, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::{
    db::{
        self,
        jobview::RecentStats,
        stats::{FailedSchedule, InstanceResults, QueueStats, Tail, TopBy, TopJob},
    },
    features::schedules,
    models::{Cached, Error},
};

pub use http::routes;
pub use period::{Period, Slots, Totals};

pub(crate) mod http;
mod period;

/// How long a count of the queue, of its latest minutes or of a schedule is served again.
const FRESH: Duration = Duration::from_secs(1);
/// The tops change when a minute is closed, every 15 s at most; the failing schedules are read
/// through all the schedules, the results of the instances through the jobs of a day.
const FRESH_SLOW: Duration = Duration::from_secs(15);
/// `statement_timeout` of every read.
const DEADLINE: &str = "5s";

/// The queue now.
#[derive(Debug, Clone, Copy)]
pub struct QueueNow {
    pub at: DateTime<Utc>,
    pub queue: QueueStats,
    pub recent: RecentStats,
}

/// The finished jobs of a period.
#[derive(Debug)]
pub struct JobsOf {
    pub slots: Slots,
    /// Up to here every minute is closed; a slot that ends later may still grow.
    pub closed_until: DateTime<Utc>,
}

/// The statistics this process read last. A start inside of a slot is cut to it: the callers give
/// one that is, but each uncut one would be a read of its own.
#[derive(Debug)]
pub struct Stats {
    queue: Cached<(), QueueNow>,
    tail: Cached<(), Tail>,
    jobs: Cached<(Period, DateTime<Utc>), JobsOf>,
    top: Cached<(TopBy, Period, DateTime<Utc>), Vec<TopJob>>,
    failing: Cached<(), Vec<FailedSchedule>>,
    instances: Cached<(), HashMap<String, InstanceResults>>,
    /// None: no such schedule.
    schedules: Cached<(String, Period, DateTime<Utc>), Option<Slots>>,
}

impl Default for Stats {
    fn default() -> Self {
        Stats {
            queue: Cached::new(FRESH),
            tail: Cached::new(FRESH),
            jobs: Cached::new(FRESH),
            top: Cached::new(FRESH_SLOW),
            failing: Cached::new(FRESH_SLOW),
            instances: Cached::new(FRESH_SLOW).keep_failures(),
            schedules: Cached::new(FRESH),
        }
    }
}

impl Stats {
    pub async fn queue(&self, db: &PgPool) -> Result<Arc<QueueNow>, Error> {
        let read = async {
            let mut tx = db::begin_read(db, DEADLINE).await?;
            let queue = db::stats::queue_stats(&mut *tx).await?;
            let recent = db::jobview::recent_stats(&mut *tx).await?;
            tx.commit().await?;
            Ok(QueueNow {
                at: Utc::now(),
                queue,
                recent,
            })
        };
        self.queue.get((), read).await
    }

    /// The minutes not closed yet.
    pub async fn tail(&self, db: &PgPool) -> Result<Arc<Tail>, Error> {
        let read = async {
            let mut tx = db::begin_read(db, DEADLINE).await?;
            let tail = db::stats::tail(&mut tx).await?;
            tx.commit().await?;
            Ok(tail)
        };
        self.tail.get((), read).await
    }

    /// The finished jobs of `period` from `since`.
    pub async fn jobs(
        &self,
        db: &PgPool,
        period: Period,
        since: DateTime<Utc>,
    ) -> Result<Arc<JobsOf>, Error> {
        let since = period.cut(since);
        let read = async {
            let (step, _) = period.slots();
            let until = period.until(since);
            // of a past period too: its last minutes may not be closed yet
            let tail = self.tail(db).await?;
            let mut tx = db::begin_read(db, DEADLINE).await?;
            let rows =
                db::stats::slots(&mut *tx, since, step, tail.since.clamp(since, until)).await?;
            tx.commit().await?;
            let rows = rows.iter().chain(&tail.rows).map(|row| (row, 0));
            Ok(JobsOf {
                slots: Slots::fill(period, since, rows),
                closed_until: tail
                    .closed_until
                    .map_or(since, |end| end.clamp(since, until)),
            })
        };
        self.jobs.get((period, since), read).await
    }

    /// The first 20 jobs of the closed minutes of `period`; by attempts only those that needed a
    /// second one.
    pub async fn top_jobs(
        &self,
        db: &PgPool,
        by: TopBy,
        period: Period,
        since: DateTime<Utc>,
    ) -> Result<Arc<Vec<TopJob>>, Error> {
        let since = period.cut(since);
        let read = async {
            let mut tx = db::begin_read(db, DEADLINE).await?;
            let mut jobs = db::stats::top_jobs(&mut *tx, since, period.until(since), by).await?;
            tx.commit().await?;
            if by == TopBy::Attempt {
                jobs.retain(|job| job.attempt > 0);
            }
            Ok(jobs)
        };
        self.top.get((by, period, since), read).await
    }

    pub async fn failing_schedules(&self, db: &PgPool) -> Result<Arc<Vec<FailedSchedule>>, Error> {
        let read = async {
            let mut tx = db::begin_read(db, DEADLINE).await?;
            let schedules = db::stats::failed_schedules(&mut *tx).await?;
            tx.commit().await?;
            Ok(schedules)
        };
        self.failing.get((), read).await
    }

    /// The results of the last 24 hours by instance.
    pub async fn instance_results(
        &self,
        db: &PgPool,
    ) -> Result<Arc<HashMap<String, InstanceResults>>, Error> {
        let read = async {
            let mut tx = db::begin_read(db, DEADLINE).await?;
            let results = db::stats::instance_results(&mut *tx).await?;
            tx.commit().await?;
            Ok(results)
        };
        self.instances.get((), read).await
    }

    /// The finished runs of a schedule in `period` from `since`; none when there is no such schedule.
    pub async fn schedule(
        &self,
        db: &PgPool,
        schedule_id: &str,
        period: Period,
        since: DateTime<Utc>,
    ) -> Result<Arc<Option<Slots>>, Error> {
        let since = period.cut(since);
        let read = async {
            let (step, _) = period.slots();
            let until = period.until(since);
            let mut tx = db::begin_read(db, DEADLINE).await?;
            let rows = if schedules::db::get_by_id(&mut *tx, schedule_id)
                .await?
                .is_some()
            {
                Some(db::stats::run_slots(&mut *tx, schedule_id, since, step, until).await?)
            } else {
                None
            };
            tx.commit().await?;
            Ok(rows.map(|rows| {
                let rows = rows.iter().map(|row| (&row.counts, row.manual));
                Slots::fill(period, since, rows)
            }))
        };
        self.schedules
            .get((schedule_id.to_owned(), period, since), read)
            .await
    }
}
