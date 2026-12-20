//! Batches: jobs queued together, with one callback when all of them have ended (docs/batches.md).

pub use http::{BatchRequest, cancel, routes};
pub use webhook::{BatchEventType, BatchWebhook};

pub mod db;
pub(crate) mod http;
mod webhook;

/// The most jobs of a batch, also in `enqueue_batch_v1`.
pub const MAX_JOBS: usize = 1000;
