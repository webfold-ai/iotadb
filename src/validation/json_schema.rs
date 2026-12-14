//! A JSON Schema validator over a **documented subset**, for validating a face's documents.
//!
//! JSON Schema is the document-level standard the validation landscape adopts, and iotadb already
//! renders one for its ontology ([`crate::ontology::to_json_schema`]). This is the matching
//! checker: no new dependency, and the subset is stated rather than implied.
//!
//! ## Supported keywords
//!
//! `type` (a name or an array of names: `null`, `boolean`, `object`, `array`, `number`,
//! `integer`, `string`), `enum`, `const`, `required`, `properties`, `additionalProperties`
//! (boolean only), `minProperties`, `maxProperties`, `items`, `minItems`, `maxItems`,
//! `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `minLength`, `maxLength`,
//! `pattern`, `allOf`, `anyOf`, and the boolean schemas `true`/`false`.
//!
//! ## Not supported
//!
//! `$ref`/`$defs`, `oneOf`, `not`, `if`/`then`/`else`, `patternProperties`, `propertyNames`,
//! `contains`, `uniqueItems`, `format`, and `additionalProperties` as a schema. A keyword outside
//! the subset is ignored, exactly as JSON Schema says an unknown keyword is; the subset is
//! documented so a caller knows which guarantees it is getting.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A JSON Schema document (the subset in the module docs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonSchema(pub Value);

impl JsonSchema {
    /// A schema from a JSON document.
    #[must_use]
    pub fn new(schema: Value) -> Self {
        JsonSchema(schema)
    }

    /// Every violation of `value`, each with its path. Empty means valid.
    #[must_use]
    pub fn errors(&self, value: &Value) -> Vec<String> {
        let mut out = Vec::new();
        check(&self.0, value, "$", &mut out);
        out
    }

    /// Whether `value` validates.
    #[must_use]
    pub fn is_valid(&self, value: &Value) -> bool {
        self.errors(value).is_empty()
    }
}

fn type_matches(want: &str, value: &Value) -> bool {
    match want {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value.as_f64().is_some_and(|x| x.fract() == 0.0)
        }
        "string" => value.is_string(),
        _ => false,
    }
}

fn check(schema: &Value, value: &Value, path: &str, out: &mut Vec<String>) {
    match schema {
        Value::Bool(true) => {}
        Value::Bool(false) => out.push(format!("{path}: the schema is false")),
        Value::Object(map) => check_object(map, value, path, out),
        _ => out.push(format!("{path}: the schema is not an object or a boolean")),
    }
}

#[allow(clippy::too_many_lines)]
fn check_object(
    schema: &serde_json::Map<String, Value>,
    value: &Value,
    path: &str,
    out: &mut Vec<String>,
) {
    if let Some(t) = schema.get("type") {
        let wanted: Vec<&str> = match t {
            Value::String(s) => vec![s.as_str()],
            Value::Array(xs) => xs.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !wanted.is_empty() && !wanted.iter().any(|w| type_matches(w, value)) {
            out.push(format!(
                "{path}: expected type {wanted:?}, found {}",
                kind(value)
            ));
        }
    }
    if let Some(Value::Array(values)) = schema.get("enum") {
        if !values.contains(value) {
            out.push(format!("{path}: value is not in the enum"));
        }
    }
    if let Some(c) = schema.get("const") {
        if c != value {
            out.push(format!("{path}: value is not the const"));
        }
    }
    match value {
        Value::Object(obj) => {
            if let Some(Value::Array(required)) = schema.get("required") {
                for r in required.iter().filter_map(Value::as_str) {
                    if !obj.contains_key(r) {
                        out.push(format!("{path}: missing required property `{r}`"));
                    }
                }
            }
            if let Some(Value::Object(props)) = schema.get("properties") {
                for (name, sub) in props {
                    if let Some(v) = obj.get(name) {
                        check(sub, v, &format!("{path}.{name}"), out);
                    }
                }
            }
            if let Some(Value::Bool(false)) = schema.get("additionalProperties") {
                let allowed: Vec<&String> = schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .map(|m| m.keys().collect())
                    .unwrap_or_default();
                for key in obj.keys() {
                    if !allowed.contains(&key) {
                        out.push(format!(
                            "{path}: additional property `{key}` is not allowed"
                        ));
                    }
                }
            }
            if let Some(Value::Number(n)) = schema.get("minProperties") {
                if let Some(min) = n.as_u64() {
                    if obj.len() < min as usize {
                        out.push(format!("{path}: {} properties, minimum {min}", obj.len()));
                    }
                }
            }
            if let Some(Value::Number(n)) = schema.get("maxProperties") {
                if let Some(max) = n.as_u64() {
                    if obj.len() > max as usize {
                        out.push(format!("{path}: {} properties, maximum {max}", obj.len()));
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(sub) = schema.get("items") {
                for (i, item) in items.iter().enumerate() {
                    check(sub, item, &format!("{path}[{i}]"), out);
                }
            }
            if let Some(Value::Number(n)) = schema.get("minItems") {
                if let Some(min) = n.as_u64() {
                    if items.len() < min as usize {
                        out.push(format!("{path}: {} items, minimum {min}", items.len()));
                    }
                }
            }
            if let Some(Value::Number(n)) = schema.get("maxItems") {
                if let Some(max) = n.as_u64() {
                    if items.len() > max as usize {
                        out.push(format!("{path}: {} items, maximum {max}", items.len()));
                    }
                }
            }
        }
        Value::Number(n) => {
            if let Some(x) = n.as_f64() {
                numeric_bounds(schema, x, path, out);
            }
        }
        Value::String(s) => {
            if let Some(Value::Number(n)) = schema.get("minLength") {
                if let Some(min) = n.as_u64() {
                    if (s.chars().count() as u64) < min {
                        out.push(format!("{path}: string shorter than {min}"));
                    }
                }
            }
            if let Some(Value::Number(n)) = schema.get("maxLength") {
                if let Some(max) = n.as_u64() {
                    if s.chars().count() as u64 > max {
                        out.push(format!("{path}: string longer than {max}"));
                    }
                }
            }
            if let Some(Value::String(p)) = schema.get("pattern") {
                match regex::Regex::new(p) {
                    Ok(re) if !re.is_match(s) => {
                        out.push(format!("{path}: string does not match `{p}`"))
                    }
                    Err(e) => out.push(format!("{path}: the pattern `{p}` does not compile: {e}")),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if let Some(Value::Array(all)) = schema.get("allOf") {
        for sub in all {
            check(sub, value, path, out);
        }
    }
    if let Some(Value::Array(any)) = schema.get("anyOf") {
        if !any.iter().any(|sub| {
            let mut probe = Vec::new();
            check(sub, value, path, &mut probe);
            probe.is_empty()
        }) {
            out.push(format!("{path}: no anyOf branch matched"));
        }
    }
}

fn numeric_bounds(
    schema: &serde_json::Map<String, Value>,
    x: f64,
    path: &str,
    out: &mut Vec<String>,
) {
    let num = |k: &str| schema.get(k).and_then(Value::as_f64);
    if let Some(min) = num("minimum") {
        if x < min {
            out.push(format!("{path}: {x} is less than the minimum {min}"));
        }
    }
    if let Some(max) = num("maximum") {
        if x > max {
            out.push(format!("{path}: {x} is greater than the maximum {max}"));
        }
    }
    if let Some(min) = num("exclusiveMinimum") {
        if x <= min {
            out.push(format!(
                "{path}: {x} is not above the exclusive minimum {min}"
            ));
        }
    }
    if let Some(max) = num("exclusiveMaximum") {
        if x >= max {
            out.push(format!(
                "{path}: {x} is not below the exclusive maximum {max}"
            ));
        }
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
