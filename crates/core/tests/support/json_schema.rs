//! A validator of the JSON Schema keywords the schema copies under `tests/data/` use, and of no other.
//!
//! A schema that holds a keyword outside that set panics, so a schema this cannot judge never passes.

use serde_json::{Map, Value};

/// The keywords that say nothing about a document. `$defs` is read through `$ref`.
const ANNOTATIONS: [&str; 5] = ["$schema", "$id", "$defs", "title", "description"];

/// Every violation of `schema` by `document`, each as the JSON pointer of the value and what is wrong with it.
pub fn validate(schema: &Value, document: &Value) -> Vec<String> {
    check_keywords(schema);
    let mut violations = Vec::new();
    check(schema, schema, document, "", &mut violations);
    violations
}

fn object(schema: &Value) -> &Map<String, Value> {
    schema
        .as_object()
        .unwrap_or_else(|| panic!("a schema that is no object: {schema}"))
}

/// Panics on a keyword outside the subset, anywhere in `schema`, whether or not a document reaches it.
fn check_keywords(schema: &Value) {
    for (keyword, value) in object(schema) {
        match keyword.as_str() {
            "$defs" | "properties" => value
                .as_object()
                .expect("an object of schemas")
                .values()
                .for_each(check_keywords),
            "items" => check_keywords(value),
            "additionalProperties" if value.is_boolean() => {}
            "additionalProperties" => check_keywords(value),
            "type" | "required" | "$ref" | "const" | "enum" | "minimum" => {}
            other if ANNOTATIONS.contains(&other) => {}
            other => panic!("the validator does not read the schema keyword {other:?}"),
        }
    }
}

fn check(root: &Value, schema: &Value, value: &Value, at: &str, violations: &mut Vec<String>) {
    let schema = object(schema);
    let mut fail = |what: String| violations.push(format!("{at}: {what}"));

    if let Some(expected) = schema.get("type") {
        let types = match expected {
            Value::Array(types) => types.iter().collect(),
            one => vec![one],
        };
        if !types.iter().any(|name| is_of(value, name)) {
            fail(format!("is not of type {expected}"));
        }
    }
    if let Some(constant) = schema.get("const")
        && value != constant
    {
        fail(format!("is not {constant}"));
    }
    if let Some(choices) = schema.get("enum")
        && !choices.as_array().expect("choices").contains(value)
    {
        fail(format!("is none of {choices}"));
    }
    if let Some(minimum) = schema.get("minimum")
        && let Some(number) = value.as_f64()
        && number < minimum.as_f64().expect("a minimum")
    {
        fail(format!("is below {minimum}"));
    }
    if let Some(members) = value.as_object() {
        for name in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = name.as_str().expect("a name");
            if !members.contains_key(name) {
                fail(format!("lacks {name:?}"));
            }
        }
    }

    if let Some(reference) = schema.get("$ref") {
        let target = reference
            .as_str()
            .and_then(|reference| reference.strip_prefix('#'))
            .and_then(|pointer| root.pointer(pointer))
            .unwrap_or_else(|| panic!("a reference that is not local: {reference}"));
        check(root, target, value, at, violations);
    }
    if let (Some(items), Some(elements)) = (schema.get("items"), value.as_array()) {
        for (position, element) in elements.iter().enumerate() {
            check(
                root,
                items,
                element,
                &format!("{at}/{position}"),
                violations,
            );
        }
    }
    if let Some(members) = value.as_object() {
        let properties = schema.get("properties").and_then(Value::as_object);
        for (name, member) in members {
            let at = format!("{at}/{name}");
            match properties.and_then(|properties| properties.get(name)) {
                Some(property) => check(root, property, member, &at, violations),
                None => match schema.get("additionalProperties") {
                    Some(Value::Bool(false)) => violations.push(format!("{at}: is not allowed")),
                    Some(Value::Bool(true)) | None => {}
                    Some(additional) => check(root, additional, member, &at, violations),
                },
            }
        }
    }
}

fn is_of(value: &Value, name: &Value) -> bool {
    match name.as_str().expect("a type name") {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        other => panic!("the validator does not read the type {other:?}"),
    }
}
