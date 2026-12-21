use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::ParamError;

/// RFC 9457 problem details, sent as `application/problem+json`.
///
/// Without `type` the problem is `about:blank`: `title` is then the status reason phrase.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct Problem {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    pub title: &'static str,
    /// Advisory in RFC 9457, but handy for clients and logs.
    #[serde(serialize_with = "status_code")]
    #[schema(value_type = u16)]
    pub status: StatusCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Every invalid parameter, with the `type` of invalid parameters (docs/problems.md), or every
    /// key of a new batch that is taken (409).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<ParamError>>,
    /// To find the request in traces and logs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
}

impl Problem {
    /// An `about:blank` problem: the status and its reason phrase.
    pub fn new(status: StatusCode) -> Self {
        Self {
            kind: None,
            title: status.canonical_reason().unwrap_or_default(),
            status,
            detail: None,
            errors: None,
            trace_id: crate::otel::current_trace_id(),
        }
    }

    /// What is wrong, for a human.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// A problem of its own (docs/problems.md), not `about:blank`: its `type` and the `title` of it.
    #[must_use]
    pub fn with_type(mut self, kind: &'static str, title: &'static str) -> Self {
        self.kind = Some(kind);
        self.title = title;
        self
    }

    #[must_use]
    pub fn with_errors(mut self, errors: Vec<ParamError>) -> Self {
        self.errors = Some(errors);
        self
    }
}

fn status_code<S: serde::Serializer>(status: &StatusCode, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_u16(status.as_u16())
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = self.status;
        let content_type = [(header::CONTENT_TYPE, "application/problem+json")];
        let mut response = (status, content_type, Json(self)).into_response();
        // what fails so is read again a second later (`Cached`)
        if status == StatusCode::SERVICE_UNAVAILABLE {
            let retry_after = HeaderValue::from_static("1");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, retry_after);
        }
        response
    }
}
