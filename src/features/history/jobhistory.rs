#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize, utoipa::ToSchema)]
pub struct JobHistoryRow {
    /// The order of the steps, the cursor of the pages.
    #[serde(skip)]
    #[schema(ignore)]
    pub seq: i64,
    pub id: i64,
    pub attempt: i32,
    pub instance_id: String,
    pub at: chrono::DateTime<chrono::Utc>,
    #[sqlx(try_from = "String")]
    pub kind: HistoryKind,
    pub message: Option<String>,
}

impl crate::models::Cursor for JobHistoryRow {
    type Cursor = i64;

    fn cursor(&self) -> i64 {
        self.seq
    }
}

/// A step in the history of a job (`history.kind` in the database).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum HistoryKind {
    Scheduled,
    Waiting,
    Enqueued,
    Claimed,
    Released,
    Retried,
    Completed,
    Failed,
    Cancelled,
    Callback,
    /// Not a known step: a newer database.
    #[serde(other)]
    Unknown,
}

impl HistoryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            HistoryKind::Scheduled => "scheduled",
            HistoryKind::Waiting => "waiting",
            HistoryKind::Enqueued => "enqueued",
            HistoryKind::Claimed => "claimed",
            HistoryKind::Released => "released",
            HistoryKind::Retried => "retried",
            HistoryKind::Completed => "completed",
            HistoryKind::Failed => "failed",
            HistoryKind::Cancelled => "cancelled",
            HistoryKind::Callback => "callback",
            HistoryKind::Unknown => "unknown",
        }
    }

    /// What the UI shows.
    pub const fn label(self) -> &'static str {
        match self {
            HistoryKind::Scheduled => "Scheduled",
            HistoryKind::Waiting => "Waiting",
            HistoryKind::Enqueued => "Enqueued",
            HistoryKind::Claimed => "Claimed",
            HistoryKind::Released => "Released",
            HistoryKind::Retried => "Retried",
            HistoryKind::Completed => "Completed",
            HistoryKind::Failed => "Failed",
            HistoryKind::Cancelled => "Cancelled",
            HistoryKind::Callback => "Callback",
            HistoryKind::Unknown => "Unknown",
        }
    }
}

impl From<String> for HistoryKind {
    fn from(value: String) -> Self {
        serde_json::from_value(serde_json::Value::String(value)).unwrap_or(Self::Unknown)
    }
}

impl std::fmt::Display for HistoryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
