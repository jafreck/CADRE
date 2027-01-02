//! Portable JSON and offline JSON Schema validation.
use jsonschema::{Draft, PatternCache, PatternOptions, Validator};
use schemars::JsonSchema;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

const DRAFT_2020_12: &str = "https://json-schema.org/draft/2020-12/schema";

/// Without `$schema`, the Draft 7 subset supports `type` (including unions),
/// `const`, `enum`, `properties`, `required`, boolean `additionalProperties`,
/// one `items` schema, and inclusive number, string length and array size bounds.
///
/// A root `$schema` of `https://json-schema.org/draft/2020-12/schema` also allows
/// `oneOf`, `anyOf`, `exclusiveMinimum`, `exclusiveMaximum`, linear-time `pattern`,
/// `title`, `description`, `default` (annotations only), `$defs` and local `$ref`.
/// References use plain JSON Pointer fragments to schema positions, without URI
/// escapes. The expanded traversal is limited to 48 levels and 4096 schema nodes.
/// At most 64 distinct patterns of up to 1024 bytes each are supported.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(inline)]
pub struct Schema(
    #[serde(deserialize_with = "read_value")]
    #[schemars(with = "BTreeMap<String, Value>")]
    pub Value,
);

impl Schema {
    pub fn compile(&self) -> Result<Validator, &'static str> {
        if !portable(&self.0) {
            return Err("INVALID_SCHEMA");
        }
        let draft = match self.0.get("$schema") {
            None => Draft::Draft7,
            Some(uri) if uri == DRAFT_2020_12 => Draft::Draft202012,
            _ => return Err("UNSUPPORTED_SCHEMA"),
        };
        let mut check = SchemaCheck {
            root: &self.0,
            modern: draft == Draft::Draft202012,
            expanded: 0,
            patterns: BTreeSet::new(),
        };
        check.visit(&self.0, 0)?;
        let options = jsonschema::options()
            .with_draft(draft)
            .offline()
            .with_pattern_cache(PatternCache::new())
            .with_pattern_options(
                PatternOptions::regex()
                    .size_limit(64 * 1024)
                    .dfa_size_limit(64 * 1024),
            );
        // The validator skips compilation of unused definitions. Check their
        // patterns too, sharing the compiled expressions with the final build.
        for pattern in check.patterns {
            options
                .build(&serde_json::json!({"pattern": pattern}))
                .map_err(|_| "INVALID_SCHEMA")?;
        }
        options.build(&self.0).map_err(|_| "INVALID_SCHEMA")
    }
}

struct SchemaCheck<'a> {
    root: &'a Value,
    modern: bool,
    expanded: usize,
    patterns: BTreeSet<&'a str>,
}

impl<'a> SchemaCheck<'a> {
    fn visit(&mut self, schema: &'a Value, depth: usize) -> Result<(), &'static str> {
        // Follow every use, not just distinct targets. Depth rules out cycles;
        // the shared budget also bounds exponential fan-out in acyclic graphs.
        self.expanded += 1;
        if self.modern && (depth >= 48 || self.expanded > 4096) {
            return Err("UNSUPPORTED_SCHEMA");
        }
        for (keyword, value) in schema.as_object().ok_or("INVALID_SCHEMA")? {
            match (keyword.as_str(), self.modern) {
                (
                    "type" | "required" | "const" | "minimum" | "maximum" | "minLength"
                    | "maxLength" | "minItems" | "maxItems",
                    _,
                ) => {}
                ("enum", _) => {
                    if !value.as_array().is_some_and(|items| !items.is_empty()) {
                        return Err("INVALID_SCHEMA");
                    }
                }
                ("properties", _) | ("$defs", true) => {
                    for child in value.as_object().ok_or("INVALID_SCHEMA")?.values() {
                        self.visit(child, depth + 1)?;
                    }
                }
                ("items", _) => self.visit(value, depth + 1)?,
                ("additionalProperties", _) if value.is_boolean() => {}
                ("$schema", true) if depth == 0 => {}
                (
                    "title" | "description" | "default" | "exclusiveMinimum" | "exclusiveMaximum",
                    true,
                ) => {}
                ("pattern", true) => {
                    let pattern = value.as_str().ok_or("INVALID_SCHEMA")?;
                    self.patterns.insert(pattern);
                    if pattern.len() > 1024 || self.patterns.len() > 64 {
                        return Err("UNSUPPORTED_SCHEMA");
                    }
                }
                ("oneOf" | "anyOf", true) => {
                    for child in value.as_array().ok_or("INVALID_SCHEMA")? {
                        self.visit(child, depth + 1)?;
                    }
                }
                ("$ref", true) => {
                    let pointer = local_pointer(value.as_str().ok_or("INVALID_SCHEMA")?)?;
                    let target = self.root.pointer(pointer).ok_or("INVALID_SCHEMA")?;
                    self.visit(target, depth + 1)?;
                }
                _ => return Err("UNSUPPORTED_SCHEMA"),
            }
        }
        Ok(())
    }
}

fn local_pointer(reference: &str) -> Result<&str, &'static str> {
    // Avoid aliases between URI decoding and Value::pointer, and never turn
    // literal data under const, enum or default into an executable schema.
    let pointer = reference.strip_prefix('#').ok_or("UNSUPPORTED_SCHEMA")?;
    if !pointer.starts_with('/') || pointer.contains(['%', '#']) {
        return Err("UNSUPPORTED_SCHEMA");
    }
    let mut parts = pointer.split('/').skip(1);
    while let Some(keyword) = parts.next() {
        match keyword {
            "items" => {}
            "$defs" | "properties" | "oneOf" | "anyOf" => {
                parts.next().ok_or("INVALID_SCHEMA")?;
            }
            _ => return Err("UNSUPPORTED_SCHEMA"),
        }
    }
    Ok(pointer)
}

pub(crate) fn portable(value: &Value) -> bool {
    fn check(value: &Value, depth: usize) -> bool {
        match value {
            Value::Array(items) => depth < 48 && items.iter().all(|v| check(v, depth + 1)),
            Value::Object(map) => depth < 48 && map.values().all(|v| check(v, depth + 1)),
            // JSON.stringify loses the sign of negative zero.
            Value::Number(n) => n.as_f64().is_some_and(|n| {
                n.abs() <= 9_007_199_254_740_991.0 && (n != 0.0 || n.is_sign_positive())
            }),
            _ => true,
        }
    }
    check(value, 0)
}

pub(crate) fn validate(value: &Value, validator: Option<&Validator>) -> Result<(), &'static str> {
    if !portable(value) {
        return Err("NON_PORTABLE_RESULT");
    }
    if validator.is_some_and(|schema| !schema.is_valid(value)) {
        return Err("INVALID_RESULT");
    }
    Ok(())
}

/// Decode exactly one JSON value, returning only payload-independent errors.
pub fn decode(bytes: &[u8], validator: &Validator) -> Result<Value, &'static str> {
    let Json(value) = serde_json::from_slice(bytes).map_err(|_| "INVALID_JSON")?;
    validate(&value, Some(validator))?;
    Ok(value)
}

// serde_json::Value normally overwrites duplicate keys before validation.
#[derive(Deserialize)]
#[serde(transparent)]
struct Json(#[serde(deserialize_with = "read_value")] Value);

pub(crate) fn read_value<'de, D: Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
    d.deserialize_any(UniqueKeys)
}

pub(crate) fn read_outputs<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Value>, D::Error> {
    let Value::Object(outputs) = read_value(d)? else {
        return Err(de::Error::custom("INVALID_JSON"));
    };
    Ok(outputs.into_iter().collect())
}

struct UniqueKeys;

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value with unique object keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some((key, Json(value))) = map.next_entry()? {
            if values.insert(key, value).is_some() {
                return Err(de::Error::custom("INVALID_JSON"));
            }
        }
        Ok(Value::Object(values))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(Json(value)) = seq.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("NON_PORTABLE_RESULT"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn role_schemas_preserve_valid_results_and_reject_invalid_ones() {
        let roles: BTreeMap<String, Value> =
            serde_json::from_str(include_str!("../tests/role-schemas.json")).unwrap();
        for (role, case) in &roles {
            let source = case["schemaFrom"].as_str().unwrap_or(role);
            let validator = Schema(roles[source]["schema"].clone()).compile().unwrap();
            let read = |key: &str| decode(&serde_json::to_vec(&case[key]).unwrap(), &validator);
            assert_eq!(read("valid"), Ok(case["valid"].clone()), "{role}");
            assert_eq!(read("invalid"), Err("INVALID_RESULT"), "{role}");
        }
    }

    #[test]
    fn modern_unions_count_matches_and_reference_siblings_still_apply() {
        let mut schema = json!({
            "$schema": DRAFT_2020_12,
            "$defs": {"a/b": {"type": "number", "exclusiveMinimum": 0}},
            "$ref": "#/$defs/a~1b", "exclusiveMaximum": 10,
            "oneOf": [{"type": "integer"}, {"minimum": 5}]
        });
        let one = Schema(schema.clone()).compile().unwrap();
        assert!(one.is_valid(&json!(1)));
        assert!(one.is_valid(&json!(5.5)));
        assert!(!one.is_valid(&json!(5)));
        schema["anyOf"] = schema.as_object_mut().unwrap().remove("oneOf").unwrap();
        let any = Schema(schema).compile().unwrap();
        assert!(any.is_valid(&json!(5)));
        assert!(!any.is_valid(&json!(0)));
        assert!(!any.is_valid(&json!(10)));
    }

    #[test]
    fn new_keywords_require_opt_in_and_unknown_constraints_never_pass() {
        for schema in [
            json!({"anyOf": [{}]}),
            json!({"pattern": ".*"}),
            json!({"$schema": "https://example.org/schema"}),
            json!({"$schema": DRAFT_2020_12, "$defs": {"unused": {"typo": true}}}),
            json!({"$schema": DRAFT_2020_12, "oneOf": [{}, {"not": {}}]}),
            json!({"$schema": DRAFT_2020_12, "items": {"$schema": DRAFT_2020_12}}),
        ] {
            assert_eq!(Schema(schema).compile().unwrap_err(), "UNSUPPORTED_SCHEMA");
        }
        for pattern in ["[", "(?=abc)", "a{1000000}"] {
            let schema = Schema(json!({
                "$schema": DRAFT_2020_12, "$defs": {"unused": {"pattern": pattern}}
            }));
            assert_eq!(schema.compile().unwrap_err(), "INVALID_SCHEMA");
        }
    }

    #[test]
    fn references_cannot_leave_the_schema_or_reinterpret_data() {
        let mut schema = json!({
            "$schema": DRAFT_2020_12,
            "default": {"$ref": "literal data"},
            "properties": {"name": {"type": "string"}, "alias": {"$ref": "#/properties/name"}}
        });
        let validator = Schema(schema.clone()).compile().unwrap();
        assert_eq!(decode(b"{}", &validator), Ok(json!({})));
        assert!(!validator.is_valid(&json!({"alias": 2})));
        for reference in [
            "https://example.org",
            "file:///private",
            "../schema",
            "#",
            "#/default",
            "#/properties/%6eame",
            "#/properties/alias",
        ] {
            schema["properties"]["alias"]["$ref"] = json!(reference);
            assert_eq!(
                Schema(schema.clone()).compile().unwrap_err(),
                "UNSUPPORTED_SCHEMA"
            );
        }
        schema["properties"]["alias"]["$ref"] = json!("#/$defs/missing");
        assert_eq!(Schema(schema).compile().unwrap_err(), "INVALID_SCHEMA");
    }

    #[test]
    fn reject_indirect_cycles_and_exponential_reference_expansion() {
        let mut schema = json!({
            "$schema": DRAFT_2020_12, "$ref": "#/$defs/0",
            "$defs": {"0": {"$ref": "#/$defs/1"}, "1": {"items": {"$ref": "#/$defs/0"}}}
        });
        assert_eq!(
            Schema(schema.clone()).compile().unwrap_err(),
            "UNSUPPORTED_SCHEMA"
        );
        schema["$defs"]["0"] = json!({"type": "string"});
        for i in 1..=12 {
            let child = json!({"$ref": format!("#/$defs/{}", i - 1)});
            schema["$defs"][i.to_string()] = json!({"anyOf": [child, child]});
        }
        schema["$ref"] = json!("#/$defs/12");
        assert_eq!(Schema(schema).compile().unwrap_err(), "UNSUPPORTED_SCHEMA");
    }
}
