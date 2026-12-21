use std::fmt;

use crate::models::{Error, HEARTBEAT_INTERVAL};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Pool, Postgres};

/// Upsert an instance heartbeat, updating `seen_at` when it already exists.
pub async fn live(
    db: impl sqlx::PgExecutor<'_>,
    instance_id: &str,
    roles: &[&str],
) -> Result<(), Error> {
    const SQL: &str = "
    INSERT INTO instances(instance_id, roles, version) VALUES ($1, $2, $3)
    ON CONFLICT (instance_id) DO UPDATE SET seen_at = now(), stopped_at = NULL, roles = $2
    ";
    sqlx::query(SQL)
        .bind(instance_id)
        .bind(roles)
        .bind(env!("CARGO_PKG_VERSION"))
        .execute(db)
        .await?;
    Ok(())
}

/// `stale`: not stopped, but over 10 seconds without a heartbeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, utoipa::ToSchema)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum InstanceStatus {
    Running,
    Stale,
    Stopped,
}

impl InstanceStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            InstanceStatus::Running => "running",
            InstanceStatus::Stale => "stale",
            InstanceStatus::Stopped => "stopped",
        }
    }
}

/// An irisqo process.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, utoipa::ToSchema)]
pub struct InstanceRow {
    pub instance_id: String,
    pub version: String,
    /// What it runs: `api`, `ui`, `worker`, `scheduler`, `retention`.
    pub roles: Vec<String>,
    pub status: InstanceStatus,
    pub started_at: DateTime<Utc>,
    /// The last heartbeat.
    pub seen_at: DateTime<Utc>,
    #[schema(required = true)]
    pub stopped_at: Option<DateTime<Utc>>,
    /// The jobs it holds now.
    pub processing: i64,
}

impl crate::models::Cursor for InstanceRow {
    type Cursor = String;

    fn cursor(&self) -> String {
        InstanceCursor::after(self).to_string()
    }
}

/// What the next page starts after, `<microseconds>,<id>`: the time too, not only the id to find it
/// by, as the retention may delete the instance between two pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceCursor {
    started_at: DateTime<Utc>,
    instance_id: String,
}

impl InstanceCursor {
    pub const RULE: &str = "must be the `next_cursor` of a page";

    pub fn after(row: &InstanceRow) -> Self {
        InstanceCursor {
            started_at: row.started_at,
            instance_id: row.instance_id.clone(),
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let (micros, id) = value.split_once(',')?;
        Some(InstanceCursor {
            started_at: DateTime::from_timestamp_micros(micros.parse().ok()?)?,
            instance_id: (!id.is_empty() && !id.contains('\0')).then(|| id.to_owned())?,
        })
    }
}

impl fmt::Display for InstanceCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let micros = self.started_at.timestamp_micros();
        write!(f, "{micros},{}", self.instance_id)
    }
}

/// Which instances a list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InstanceFilter {
    /// Not stopped (including the ones that missed their heartbeat).
    #[default]
    Live,
    All,
    Only(InstanceStatus),
}

impl InstanceFilter {
    /// The filters of the UI.
    pub const TABS: [InstanceFilter; 2] = [InstanceFilter::Live, InstanceFilter::All];

    pub const ALL: [InstanceFilter; 5] = [
        InstanceFilter::Live,
        InstanceFilter::Only(InstanceStatus::Running),
        InstanceFilter::Only(InstanceStatus::Stale),
        InstanceFilter::Only(InstanceStatus::Stopped),
        InstanceFilter::All,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            InstanceFilter::Live => "live",
            InstanceFilter::All => "all",
            InstanceFilter::Only(status) => status.as_str(),
        }
    }

    /// One of [`InstanceFilter::TABS`].
    pub fn parse(value: &str) -> Self {
        Self::TABS
            .into_iter()
            .find(|f| f.as_str() == value)
            .unwrap_or_default()
    }
}

/// The instances, the last started first, `limit` at most; after the last instance of the
/// previous page.
pub async fn list(
    pool: &Pool<Postgres>,
    filter: InstanceFilter,
    before: Option<&InstanceCursor>,
    limit: i32,
) -> Result<Vec<InstanceRow>, Error> {
    const SQL: &str = "
    SELECT i.instance_id, i.version, i.roles, i.status, i.started_at, i.seen_at, i.stopped_at,
        (SELECT count(*) FROM claimed AS c WHERE c.instance_id = i.instance_id) AS processing
    FROM (
        SELECT *, CASE
            WHEN stopped_at IS NOT NULL THEN 'stopped'
            WHEN seen_at < now() - $4 THEN 'stale'
            ELSE 'running'
        END AS status
        FROM instances
    ) AS i
    WHERE ($1 = 'all' OR ($1 = 'live' AND i.stopped_at IS NULL) OR i.status = $1)
      AND ($2::timestamptz IS NULL OR (i.started_at, i.instance_id) < ($2, $5))
    ORDER BY i.started_at DESC, i.instance_id DESC
    LIMIT $3";
    let rows = sqlx::query_as::<_, InstanceRow>(SQL)
        .bind(filter.as_str())
        .bind(before.map(|cursor| cursor.started_at))
        .bind(limit)
        .bind(HEARTBEAT_INTERVAL * 2)
        .bind(before.map(|cursor| cursor.instance_id.as_str()))
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[test]
fn instance_cursor_keeps_microseconds_and_id() {
    let cursor = InstanceCursor {
        started_at: DateTime::from_timestamp_micros(1_766_329_200_123_456).expect("time"),
        instance_id: "my_host:01jc".to_owned(),
    };
    assert_eq!(cursor.to_string(), "1766329200123456,my_host:01jc");
    assert_eq!(InstanceCursor::parse(&cursor.to_string()), Some(cursor));
    for wrong in [
        "",
        "host:01jc",
        ",host",
        "12,",
        "x,host",
        "9223372036854775807,host",
        "1,a\0",
    ] {
        assert_eq!(InstanceCursor::parse(wrong), None, "{wrong:?}");
    }
}
