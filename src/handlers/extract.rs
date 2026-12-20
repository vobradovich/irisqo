//! The query and the path of an API request: what is wrong with them is a problem
//! (docs/problems.md), not the plain text of axum.

use std::collections::HashMap;

use axum::{
    extract::{self, FromRequestParts},
    http::request::Parts,
};
use serde::de::DeserializeOwned;
use url::form_urlencoded;

use crate::models::{Error, FromQuery, Params, Problem};

/// The query of a request, or all its errors; parameters that are not known are ignored.
pub(crate) struct Query<T>(pub T);

impl<T: FromQuery, S: Send + Sync> FromRequestParts<S> for Query<T> {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Problem> {
        let mut values = HashMap::new();
        let mut twice = Vec::new();
        let query = parts.uri.query().unwrap_or_default();
        for (name, value) in form_urlencoded::parse(query.as_bytes()).into_owned() {
            if values.insert(name.clone(), value).is_some() && !twice.contains(&name) {
                twice.push(name);
            }
        }
        let mut params = Params::new(&values, "");
        let query = T::from_query(&mut params);
        let errors = params.into_errors_of_read(&twice);
        if errors.is_empty() {
            Ok(Query(query))
        } else {
            Err(Error::InvalidParams(errors).into())
        }
    }
}

/// The `{id}` of a path.
pub(crate) struct Path<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Path<T> {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Problem> {
        let path = extract::Path::from_request_parts(parts, state).await;
        path.map(|extract::Path(id)| Path(id))
            .map_err(|err| Error::invalid("id", err.body_text()).into())
    }
}
