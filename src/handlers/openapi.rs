//! The description of the API (OpenAPI 3.1) at `GET /api/v1/openapi.json`: the SDKs are generated
//! from it, checked in as `docs/openapi.yaml` (`irisqo openapi` prints it as JSON), and as
//! `docs/openapi-3.0.yaml` for the generators that do not read 3.1 (see `compat`).

use super::{job_request::JobRequest, jobs};
use crate::features::{
    batches::{self, BatchWebhook},
    callbacks::CallbackWebhook,
    flows, history, instances, results, schedules, stats,
};
use crate::models::{JobCreateRow, ParamError, Problem};
use axum::{Json, Router, routing::get};
use utoipa::{Modify, OpenApi};

#[cfg(test)]
mod compat;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "irisqo",
        description = "Jobs and schedules over HTTP.",
        contact(name = "irisqo", url = "https://irisqo.dev")
    ),
    paths(
        jobs::create,
        jobs::list,
        jobs::get_by_id,
        jobs::delete_by_id,
        jobs::cancel,
        jobs::retry,
        jobs::run,
        batches::http::create,
        batches::http::list,
        batches::http::get_by_id,
        batches::http::jobs,
        batches::http::cancel_by_id,
        schedules::http::upsert,
        schedules::http::get_all,
        schedules::http::get_by_id,
        schedules::http::pause,
        schedules::http::resume,
        schedules::http::run,
        schedules::http::delete,
        stats::http::schedule,
        flows::http::get_all,
        flows::http::get_undeclared,
        flows::http::get_by_id,
        flows::http::upsert,
        flows::http::pause,
        flows::http::resume,
        flows::http::delete,
        instances::http::get_all,
        stats::http::queue,
        stats::http::jobs,
        stats::http::top_jobs,
        stats::http::failing_schedules,
        history::get_history_by_id,
        results::http::result_by_id,
        results::http::result_by_id_raw,
    ),
    components(schemas(
        JobRequest,
        JobCreateRow,
        ParamError,
        Problem,
        CallbackWebhook,
        BatchWebhook
    )),
    modifiers(&ApiToken),
    // `()`: no token is needed without --api-token
    security((), ("api_token" = []))
)]
pub struct ApiDoc;

/// `Authorization: Bearer <token>` of `--api-token`.
struct ApiToken;

impl Modify for ApiToken {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
        let scheme = HttpBuilder::new()
            .scheme(HttpAuthScheme::Bearer)
            .description(Some("--api-token; required only when it is set"))
            .build();
        openapi
            .components
            .get_or_insert_default()
            .add_security_scheme("api_token", SecurityScheme::Http(scheme));
    }
}

/// The endpoint of a receiver of `webhook` callbacks, for a server generator: `docs/webhook.yaml`.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "irisqo webhook receiver",
        description = "The endpoint that gets the webhooks of irisqo (Standard Webhooks): \
            its path is any `callback.url`. See docs/callbacks.md.",
        contact(name = "irisqo", url = "https://irisqo.dev")
    ),
    paths(receive_webhook),
    components(schemas(CallbackWebhook, BatchWebhook))
)]
pub struct WebhookDoc;

/// A webhook of irisqo: `irisqo.job.completed`, `irisqo.job.failed` or `irisqo.job.cancelled`.
/// The one of a batch, `irisqo.batch.finished`, has the body `BatchWebhook`: tell them by `type`.
#[utoipa::path(
    post,
    path = "/irisqo-webhook",
    operation_id = "receive_irisqo_webhook",
    tag = "webhooks",
    params(
        ("webhook-id" = String, Header,
            description = "The key of the callback job, the same on every retry: drop duplicates by it"),
        ("webhook-timestamp" = i64, Header,
            description = "Unix seconds of this delivery: refuse one too far from now"),
        ("webhook-signature" = Option<String>, Header,
            description = "`v1,<base64>` per signing key, separated by a space; absent without --signing-key"),
    ),
    request_body(content = CallbackWebhook, content_type = "application/json"),
    responses(
        (status = 204, description = "Received; any 2xx is a delivery. 408, 425, 429, 5xx and no \
            response are retried; any other status fails the callback at once"),
    )
)]
#[allow(dead_code)] // described, never served: the receiver serves it
fn receive_webhook() {}

pub fn routes() -> Router {
    Router::new().route("/openapi.json", get(|| async { Json(ApiDoc::openapi()) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `UPDATE_SPEC=1` writes `spec` to `docs/{file}`; otherwise the file must already hold it.
    fn check_spec(file: &str, spec: &str) {
        let path = format!("{}/docs/{file}", env!("CARGO_MANIFEST_DIR"));
        if std::env::var_os("UPDATE_SPEC").is_some() {
            std::fs::write(&path, spec).expect("write");
        }
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            written == spec,
            "docs/{file} is stale: UPDATE_SPEC=1 cargo test"
        );
    }

    /// `docs/webhook.yaml` is the description of [`WebhookDoc`].
    #[test]
    fn the_webhook_spec_is_up_to_date() {
        check_spec(
            "webhook.yaml",
            &WebhookDoc::openapi().to_yaml().expect("yaml"),
        );
    }

    /// `docs/openapi.yaml` is the description of [`ApiDoc`], the contract of the SDKs.
    #[test]
    fn the_api_spec_is_up_to_date() {
        check_spec("openapi.yaml", &ApiDoc::openapi().to_yaml().expect("yaml"));
    }

    /// `docs/openapi-3.0.yaml` and `docs/webhook-3.0.yaml` are the same descriptions in 3.0.
    #[test]
    fn the_3_0_specs_are_up_to_date() {
        for (file, doc) in [
            ("openapi-3.0.yaml", ApiDoc::openapi()),
            ("webhook-3.0.yaml", WebhookDoc::openapi()),
        ] {
            let doc = compat::downgrade(serde_json::to_value(doc).expect("json"));
            check_spec(file, &yaml_serde::to_string(&doc).expect("yaml"));
        }
    }

    /// A description is read in the docs of an SDK: no link to a Rust item in it.
    #[test]
    fn descriptions_have_no_rust_doc_link() {
        for doc in [ApiDoc::openapi(), WebhookDoc::openapi()] {
            let doc = serde_json::to_string(&doc).expect("json");
            assert!(
                !doc.contains("[`"),
                "a rustdoc link in a description: {doc}"
            );
        }
    }

    /// A client checks the limits that `enqueue_v1` and the API check: the schema says them.
    #[test]
    fn the_description_has_the_limits_of_a_job() {
        use crate::models::JobRetry;
        let doc = serde_json::to_value(ApiDoc::openapi()).expect("json");
        let schemas = &doc["components"]["schemas"];
        for timeout in [
            &schemas["JobRequest"]["properties"]["timeout"],
            &schemas["JobCallback"]["properties"]["timeout"],
            &schemas["JobMeta"]["allOf"][1]["properties"]["timeout"],
        ] {
            // `MAX_TIMEOUT` of the options, the longest `--max-timeout`
            assert_eq!(timeout["maximum"], 999_999_999, "{timeout}");
        }
        let job = &schemas["JobRequest"]["properties"];
        assert_eq!(job["delay"]["maximum"], 999_999_999);
        assert_eq!(job["interval"]["minimum"], 1);
        for policy in schemas["JobRetry"]["oneOf"].as_array().expect("policies") {
            let fields = &policy["properties"];
            assert_eq!(fields["count"]["maximum"], JobRetry::MAX_COUNT, "{policy}");
            for field in ["delay", "max_delay"] {
                if let Some(delay) = fields.get(field) {
                    assert_eq!(delay["maximum"], JobRetry::MAX_DELAY, "{policy}");
                }
            }
        }
    }

    /// A generated client has only the values and the fields that an answer may have.
    #[test]
    fn stats_schemas_say_what_answers_have() {
        let doc = serde_json::to_value(ApiDoc::openapi()).expect("json");
        let schemas = &doc["components"]["schemas"];
        for (schema, periods) in [
            ("TopJobs", &["1h", "6h", "24h"][..]),
            ("ScheduleStats", &["1h", "6h", "24h", "7d"]),
            ("JobStats", &["1h", "6h", "24h", "7d", "30d"]),
        ] {
            let period = &schemas[schema]["properties"]["period"];
            assert_eq!(period["enum"], serde_json::json!(periods), "{schema}");
        }
        // null, but always there
        for (schema, field) in [
            ("JobCounts", "duration_avg_seconds"),
            ("JobCounts", "duration_max_seconds"),
            ("RunCounts", "duration_avg_seconds"),
            ("RunCounts", "duration_max_seconds"),
            ("InstanceRow", "stopped_at"),
        ] {
            let required = schemas[schema]["required"].as_array().expect("required");
            assert!(required.contains(&field.into()), "{schema}.{field}");
            let kind = &schemas[schema]["properties"][field]["type"];
            let nullable = kind
                .as_array()
                .is_some_and(|kinds| kinds.contains(&"null".into()));
            assert!(nullable, "{schema}.{field}: {kind}");
        }
    }

    #[test]
    fn the_description_has_the_job_api() {
        let doc = serde_json::to_value(ApiDoc::openapi()).expect("json");
        for path in [
            "/api/v1/jobs",
            "/api/v1/batches",
            "/api/v1/schedules/{id}",
            "/api/v1/flows/{id}",
            "/api/v1/instances",
        ] {
            assert!(doc["paths"].get(path).is_some(), "{path}");
        }
        // an operation id names a client method: every one is its own
        let mut ids: Vec<_> = doc["paths"]
            .as_object()
            .expect("paths")
            .values()
            .flat_map(|path| path.as_object().expect("path").values())
            .map(|operation| operation["operationId"].as_str().expect("operationId"))
            .collect();
        let operations = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), operations, "{ids:?}");
        assert_eq!(operations, 35);
        let schemas = &doc["components"]["schemas"];
        let job = schemas["JobRequest"]["properties"]
            .as_object()
            .expect("properties");
        for field in ["url", "flow_key", "priority", "retry", "at", "callback"] {
            assert!(job.get(field).is_some(), "{field}");
        }
        assert!(job.get("body_raw").is_none(), "an internal field");
        for field in ["url", "mode", "retry", "timeout"] {
            assert!(
                schemas["JobCallback"]["properties"].get(field).is_some(),
                "{field}"
            );
        }
        // the policy is an object tagged by `policy`
        assert!(
            schemas["JobRetry"].to_string().contains("fibonacci"),
            "{}",
            schemas["JobRetry"]
        );
        // `at` is a time or unix seconds; `method` is a list of values
        assert_eq!(
            job["at"]["oneOf"].as_array().map(Vec::len),
            Some(2),
            "{}",
            job["at"]
        );
        // the url is the only required field
        assert_eq!(
            schemas["JobRequest"]["required"],
            serde_json::json!(["url"])
        );
        // a page refers to its row: one class of it
        assert_eq!(
            schemas["CursorPage_FlowRow"]["properties"]["data"]["items"],
            serde_json::json!({ "$ref": "#/components/schemas/FlowRow" })
        );
        // a cursor is null on the first and the last page: a generated client must accept it
        for (page, kind) in [
            ("CursorPage_JobRow", "integer"),
            ("CursorPage_FlowRow", "string"),
        ] {
            for field in ["cursor", "next_cursor"] {
                let schema = &schemas[page]["properties"][field];
                assert_eq!(
                    schema["type"],
                    serde_json::json!([kind, "null"]),
                    "{page}.{field}"
                );
                assert!(schema["description"].is_string(), "{page}.{field}");
            }
        }
        // a job repeats with the fields of a schedule
        for field in ["cron", "interval", "tz", "until"] {
            assert!(job.get(field).is_some(), "{field}");
        }
    }
}
