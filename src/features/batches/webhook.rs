//! The callback of a batch: one, when it is finished, however its jobs ended.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::db::{BatchMeta, Counts, UnsuccessfulJob};
use crate::{
    features::callbacks::{Origin, callback_job, is_sendable, public_link},
    models::{CallbackMode, JobCreate},
};

/// The type of the event of a batch.
#[derive(Debug, Clone, Copy, Serialize, utoipa::ToSchema)]
pub enum BatchEventType {
    #[serde(rename = "irisqo.batch.finished")]
    Finished,
}

impl BatchEventType {
    pub const fn as_str(self) -> &'static str {
        match self {
            BatchEventType::Finished => "irisqo.batch.finished",
        }
    }
}

/// The body of the callback of a batch, in both modes; in the `webhook` one as Standard Webhooks
/// has it.
#[derive(Serialize, utoipa::ToSchema)]
pub struct BatchWebhook<'a> {
    #[serde(rename = "type")]
    pub kind: BatchEventType,
    /// When the batch finished.
    pub timestamp: DateTime<Utc>,
    pub data: BatchWebhookData<'a>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct BatchWebhookData<'a> {
    pub batch: WebhookBatch<'a>,
    /// Every failed and cancelled job of the batch, by id.
    pub unsuccessful: &'a [UnsuccessfulJob],
    /// `GET /api/v1/batches/{id}` after `--public-url`, or the path alone.
    #[schema(example = "https://irisqo.example/api/v1/batches/7")]
    pub url: String,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct WebhookBatch<'a> {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub total: i32,
    pub completed: i32,
    pub failed: i32,
    pub cancelled: i32,
    /// Deleted by hand before the batch finished.
    pub deleted: i32,
    /// Every job completed.
    pub succeeded: bool,
}

/// A batch that has just ended, with all that its callback is made of.
#[derive(Debug)]
pub struct BatchOutcome<'a> {
    pub id: i64,
    pub key: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub total: i32,
    pub counts: Counts,
    pub unsuccessful: &'a [UnsuccessfulJob],
}

impl BatchOutcome<'_> {
    /// The job of the callback; `None` when the batch has none, or it cannot be sent.
    pub fn callback(&self, meta: &BatchMeta, public_url: Option<&url::Url>) -> Option<JobCreate> {
        let callback = meta.callback.as_ref()?;
        if !is_sendable(callback, &format!("batch {}", self.id)) {
            return None;
        }
        let kind = BatchEventType::Finished;
        let webhook = BatchWebhook {
            kind,
            timestamp: self.finished_at,
            data: BatchWebhookData {
                batch: WebhookBatch {
                    id: self.id,
                    key: self.key,
                    created_at: self.created_at,
                    total: self.total,
                    completed: self.counts.completed,
                    failed: self.counts.failed,
                    cancelled: self.counts.cancelled,
                    deleted: self.total - self.counts.ended(),
                    succeeded: self.counts.completed == self.total,
                },
                unsuccessful: self.unsuccessful,
                url: public_link(public_url, &format!("/api/v1/batches/{}", self.id)),
            },
        };
        let body = serde_json::to_vec(&webhook)
            .inspect_err(|err| {
                tracing::error!(
                    batch_id = self.id,
                    "no callback: its body cannot be made: {err}"
                );
            })
            .ok()?;
        let mut headers = HashMap::from([("content-type".into(), "application/json".into())]);
        if callback.mode == CallbackMode::Relay {
            headers.insert("irisqo-batch-id".into(), self.id.to_string());
            if let Some(key) = self.key {
                headers.insert("irisqo-batch-key".into(), key.to_owned());
            }
            headers.insert("irisqo-event-type".into(), kind.as_str().into());
        }
        let origin = Origin {
            traceparent: meta.traceparent.clone(),
            tracestate: meta.tracestate.clone(),
            batch_id: Some(self.id),
        };
        Some(callback_job(callback, headers, body.into(), origin))
    }
}
