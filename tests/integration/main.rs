//! Integration tests against a real Postgres.
//!
//! `#[sqlx::test]` creates a fresh database per test (and runs the migrations),
//! so the server from `DATABASE_URL` only needs the right to `CREATE DATABASE`.
//!
//! ```bash
//! DATABASE_URL=postgres://postgres@localhost/postgres cargo test --features integration-tests
//! ```

mod api_v1;
mod batches;
mod callbacks;
mod common;
mod delivery;
mod flows;
#[cfg(feature = "kafka")]
mod kafka;
mod limits;
mod otel;
mod reliability;
mod roles;
mod schedules;
mod security;
mod smoke;
mod stats;
mod telemetry;
mod tls;
mod ui;
mod ui_bulk;
mod ui_jobs;
