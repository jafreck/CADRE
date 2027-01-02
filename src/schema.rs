//! Portable JSON and the common, reference-free JSON Schema Draft 7 subset.
use jsonschema::Validator;
use schemars::JsonSchema;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, fmt};

/// Object schemas support `type` (including unions), `const`, `enum`, `properties`,
/// `required`, boolean `additionalProperties`, one `items` schema, and inclusive
/// bounds for numbers, string lengths and array sizes.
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
        check_keywords(&self.0)?;
        jsonschema::draft7::options()
            .offline()
            .build(&self.0)
            .map_err(|_| "INVALID_SCHEMA")
    }
}

// Draft 7 ignores unknown keywords. Allow only these, descending into schemas
// but not property names or literal data inside enum and const.
fn check_keywords(schema: &Value) -> Result<(), &'static str> {
    for (keyword, value) in schema.as_object().ok_or("INVALID_SCHEMA")? {
        match keyword.as_str() {
            "type" | "required" | "const" | "minimum" | "maximum" | "minLength" | "maxLength"
            | "minItems" | "maxItems" => {}
            "enum" => {
                if !value.as_array().is_some_and(|items| !items.is_empty()) {
                    return Err("INVALID_SCHEMA");
                }
            }
            "properties" => {
                for child in value.as_object().ok_or("INVALID_SCHEMA")?.values() {
                    check_keywords(child)?;
                }
            }
            "items" => check_keywords(value)?,
            "additionalProperties" if value.is_boolean() => {}
            _ => return Err("UNSUPPORTED_SCHEMA"),
        }
    }
    Ok(())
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
