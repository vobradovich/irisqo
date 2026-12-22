//! OpenAPI 3.0 of a 3.1 description, for the generators that do not read 3.1 (NSwag, Refitter) or
//! stumble on its unions (Kiota): `docs/openapi-3.0.yaml` and `docs/webhook-3.0.yaml`.
//!
//! Stricter than 3.1: a union of types keeps its first form (`retry` an object, `at` a time), a
//! union of objects tagged by a field is one object, the tag an enum and the other fields optional,
//! and a `$ref` stands alone; the server checks the rest.

use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

const COMPONENT: &str = "#/components/schemas/";

/// The 3.0 description of `doc`, a 3.1 description as utoipa writes it.
pub fn downgrade(mut doc: Value) -> Value {
    doc["openapi"] = json!("3.0.3");
    // 3.0 knows `url` only
    if let Some(license) = doc["info"]["license"].as_object_mut() {
        license.remove("identifier");
    }
    let schemas = doc["components"]["schemas"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let referenced = refs(&doc);
    if let Some(components) = doc["components"]["schemas"].as_object_mut() {
        components
            .values_mut()
            .for_each(|schema| fix(schema, &schemas));
    }
    fix_operations(&mut doc["paths"], &schemas);
    // a union merged into its users leaves its parts unused (every part is merged by now)
    let used = refs(&doc);
    if let Some(components) = doc["components"]["schemas"].as_object_mut() {
        components.retain(|name, _| !referenced.contains(name) || used.contains(name));
    }
    doc
}

/// The names of the components that `value` refers to.
fn refs(value: &Value) -> BTreeSet<String> {
    walk(value)
        .into_iter()
        .filter_map(|v| v.get("$ref")?.as_str()?.strip_prefix(COMPONENT))
        .map(str::to_owned)
        .collect()
}

/// `value` and every value in it.
fn walk(value: &Value) -> Vec<&Value> {
    let mut all = Vec::new();
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(object) => stack.extend(object.values()),
            Value::Array(items) => stack.extend(items),
            _ => {}
        }
        all.push(value);
    }
    all
}

/// Fixes every `schema` of the parameters, bodies and responses under `value`.
fn fix_operations(value: &mut Value, schemas: &Map<String, Value>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object.iter_mut() {
                if key == "schema" {
                    fix(child, schemas);
                } else {
                    fix_operations(child, schemas);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|c| fix_operations(c, schemas)),
        _ => {}
    }
}

/// Makes `schema` and the schemas in it 3.0; `schemas` are the components as 3.1 has them.
fn fix(schema: &mut Value, schemas: &Map<String, Value>) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let mut nullable = false;
    if let Some(Value::Array(union)) = object.remove("oneOf") {
        nullable = union.iter().any(is_null);
        let forms: Vec<&Value> = union.iter().filter(|form| !is_null(form)).collect();
        let flat: Vec<Value> = forms.iter().map(|form| flatten(form, schemas)).collect();
        let one = if flat.len() > 1 && flat.iter().all(|f| f.get("properties").is_some()) {
            merge_variants(flat)
        } else {
            // a union of types keeps its first form: the one a client sends
            forms.first().map_or(json!({}), |form| (*form).clone())
        };
        absorb(object, one);
    }
    if let Some(Value::Array(parts)) = object.remove("allOf") {
        let one = merge_all(parts.iter().map(|part| flatten(part, schemas)));
        absorb(object, one);
    }
    if let Some(Value::Array(types)) = object.get("type") {
        nullable |= types.iter().any(|t| t == "null");
        let mut types = types.iter().filter(|t| *t != "null");
        let (Some(one), None) = (types.next(), types.next()) else {
            panic!("one type besides null: {types:?}");
        };
        let one = one.clone();
        object.insert("type".into(), one);
    }
    if nullable {
        object.insert("nullable".into(), json!(true));
    }
    if let Some(Value::Array(examples)) = object.remove("examples")
        && let Some(example) = examples.into_iter().next()
    {
        object.insert("example".into(), example);
    }
    object.remove("propertyNames");
    // 3.0 ignores what is next to a `$ref`; `allOf: [$ref]` with them is a new class to NSwag
    // and Kiota. Optional, the field is nullable in a client without `nullable`.
    if let Some(reference) = object.remove("$ref") {
        object.clear();
        object.insert("$ref".into(), reference);
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = object.get_mut(key) {
            fix(child, schemas);
        }
    }
    if let Some(Value::Object(properties)) = object.get_mut("properties") {
        properties.values_mut().for_each(|p| fix(p, schemas));
    }
}

fn is_null(schema: &Value) -> bool {
    schema["type"] == "null"
}

/// Adds the keywords of `one` that `object` does not have: its own description wins.
fn absorb(object: &mut Map<String, Value>, one: Value) {
    if let Value::Object(one) = one {
        for (key, value) in one {
            object.entry(key).or_insert(value);
        }
    }
}

/// `schema` as one object: its `$ref`, `allOf` and union of objects resolved, still 3.1 inside.
fn flatten(schema: &Value, schemas: &Map<String, Value>) -> Value {
    if let Some(name) = schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix(COMPONENT))
    {
        let component = schemas
            .get(name)
            .unwrap_or_else(|| panic!("no schema {name}"));
        return flatten(component, schemas);
    }
    let mut one = if let Some(parts) = schema["allOf"].as_array() {
        merge_all(parts.iter().map(|part| flatten(part, schemas)))
    } else if let Some(forms) = schema["oneOf"].as_array() {
        let forms = forms.iter().filter(|form| !is_null(form));
        merge_variants(forms.map(|form| flatten(form, schemas)).collect())
    } else {
        return schema.clone();
    };
    if let Some(description) = schema.get("description") {
        one["description"] = description.clone();
    }
    one
}

/// The object of all the `parts`: every property, every required one.
fn merge_all(parts: impl Iterator<Item = Value>) -> Value {
    let mut properties = Map::new();
    let mut required: Vec<Value> = Vec::new();
    for part in parts {
        if let Some(Value::Object(more)) = part.get("properties") {
            for (name, property) in more {
                properties.entry(name).or_insert_with(|| property.clone());
            }
        }
        for name in part["required"].as_array().into_iter().flatten() {
            if !required.contains(name) {
                required.push(name.clone());
            }
        }
    }
    json!({ "type": "object", "required": required, "properties": properties })
}

/// The object of a union of `variants`: every property, required only if every variant requires
/// it; the tag, required with one value in each, is the enum of them and tells the variants apart.
fn merge_variants(variants: Vec<Value>) -> Value {
    let mut one = merge_all(variants.iter().cloned());
    let in_every = |name: &Value| {
        variants
            .iter()
            .all(|v| v["required"].as_array().is_some_and(|r| r.contains(name)))
    };
    let required: Vec<Value> = one["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|name| in_every(name))
        .cloned()
        .collect();
    one["required"] = json!(required);
    for name in required.iter().filter_map(Value::as_str) {
        // a tag is one text value in every variant
        let values: Option<Vec<&str>> = variants
            .iter()
            .map(
                |v| match v["properties"][name]["enum"].as_array()?.as_slice() {
                    [Value::String(value)] => Some(value.as_str()),
                    _ => None,
                },
            )
            .collect();
        let Some(values) = values else { continue };
        let said: Vec<String> = values
            .iter()
            .zip(&variants)
            .filter_map(|(value, variant)| {
                let description = variant["description"].as_str()?;
                Some(format!("- `{value}`: {description}"))
            })
            .collect();
        let tag = &mut one["properties"][name];
        tag["enum"] = json!(values);
        if !said.is_empty() {
            tag["description"] = json!(said.join("\n"));
        }
    }
    one
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::openapi::{ApiDoc, WebhookDoc};
    use utoipa::OpenApi;

    fn api() -> Value {
        downgrade(serde_json::to_value(ApiDoc::openapi()).expect("json"))
    }

    fn webhook() -> Value {
        downgrade(serde_json::to_value(WebhookDoc::openapi()).expect("json"))
    }

    #[test]
    fn downgrade_leaves_no_keyword_of_3_1() {
        for doc in [api(), webhook()] {
            assert_eq!(doc["openapi"], "3.0.3");
            assert!(doc["info"]["license"].get("identifier").is_none());
            for value in walk(&doc) {
                let Value::Object(object) = value else {
                    continue;
                };
                for key in [
                    "oneOf",
                    "anyOf",
                    "allOf",
                    "examples",
                    "propertyNames",
                    "const",
                ] {
                    assert!(!object.contains_key(key), "{key}: {value}");
                }
                // a property named `type` is an object
                if let Some(t) = object.get("type") {
                    assert!(!t.is_array() && t != "null", "{value}");
                }
                if object.contains_key("$ref") {
                    assert_eq!(object.len(), 1, "a $ref alone: {value}");
                }
            }
            // what pruning removes, nothing refers to
            let schemas = doc["components"]["schemas"].as_object().expect("schemas");
            for name in refs(&doc) {
                assert!(schemas.contains_key(&name), "{name}");
            }
        }
    }

    #[test]
    fn downgrade_keeps_a_header_nullable() {
        let doc = webhook();
        let parameters = doc["paths"]["/irisqo-webhook"]["post"]["parameters"]
            .as_array()
            .expect("parameters");
        let signature = parameters
            .iter()
            .find(|p| p["name"] == "webhook-signature")
            .expect("webhook-signature");
        assert_eq!(
            signature["schema"],
            json!({ "type": "string", "nullable": true })
        );
    }

    #[test]
    fn downgrade_makes_a_union_of_tagged_objects_one_object() {
        let doc = api();
        let schemas = &doc["components"]["schemas"];
        let retry = &schemas["JobRetry"];
        assert_eq!(
            retry["properties"]["policy"]["enum"],
            json!(["fixed", "fibonacci", "exponential"])
        );
        assert_eq!(retry["required"], json!(["count", "policy"]));
        assert_eq!(retry["properties"]["max_delay"]["nullable"], true);
        let meta = &schemas["JobMeta"];
        assert_eq!(
            meta["properties"]["sink"]["enum"],
            json!(["noop", "http", "kafka"])
        );
        assert_eq!(meta["required"], json!(["sink"]));
        for field in ["url", "method", "retry", "callback"] {
            assert!(meta["properties"].get(field).is_some(), "{field}");
        }
        let result = &schemas["JobResultMeta"];
        assert_eq!(
            result["properties"]["result"]["enum"],
            json!(["none", "cancelled", "timeout", "error", "http", "kafka"])
        );
        assert!(result["properties"].get("status_code").is_some());
        // merged into their users: no class of their own
        for gone in [
            "JobSink",
            "JobResultType",
            "HttpMeta",
            "KafkaMeta",
            "HttpResponseMeta",
            "KafkaAck",
        ] {
            assert!(schemas.get(gone).is_none(), "{gone}");
        }
    }

    #[test]
    fn downgrade_keeps_the_first_form_of_a_union_of_types() {
        let doc = api();
        let job = &doc["components"]["schemas"]["JobRequest"]["properties"];
        assert_eq!(job["at"]["type"], "string");
        assert_eq!(job["at"]["format"], "date-time");
        assert_eq!(job["at"]["example"], "2030-01-01T00:00:00Z");
        assert_eq!(
            job["retry"],
            json!({ "$ref": "#/components/schemas/JobRetry" })
        );
        assert_eq!(
            job["flow_key"],
            json!({ "$ref": "#/components/schemas/FlowKey" })
        );
        assert_eq!(job["delay"]["type"], "integer");
        assert_eq!(job["delay"]["nullable"], true);
    }
}
