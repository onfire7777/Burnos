//! Closed Draft 2020-12 subset: fail on unsupported constraints, never ignore them.
use crate::adapters::core::AdapterError;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

type Result<T> = std::result::Result<T, AdapterError>;
fn invalid() -> AdapterError {
    AdapterError::SchemaViolation {
        field: "schema or value".into(),
        reason: "Unsupported schema or value outside the reviewed bounds".into(),
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Object,
    Array,
    String,
    Integer,
    Number,
    Boolean,
    Null,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonSchemaSpec {
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    properties: BTreeMap<String, Self>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    required: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    additional_properties: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items: Option<Box<Self>>,
    #[serde(rename = "enum", skip_serializing_if = "Vec::is_empty")]
    choices: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimum: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    maximum: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_items: Option<usize>,
}

/// Count before cloning/serializing caller-owned trees (including open properties).
pub(super) fn bounded(v: &Value, depth: usize, budget: &mut usize) -> Result<()> {
    if depth == 0
        || v.as_array().is_some_and(|a| a.len() > 256)
        || v.as_object().is_some_and(|o| o.len() > 128)
        || v.as_str()
            .is_some_and(|t| t.len() > 65536 && t.chars().count() > 65536)
    {
        return Err(invalid());
    }
    let cost = match v {
        Value::String(s) => s.len() + 2,
        Value::Array(a) => a.len(),
        Value::Object(o) => o.len(),
        _ => 16,
    };
    *budget = budget.checked_sub(cost + 1).ok_or_else(invalid)?;
    match v {
        Value::Array(a) => {
            for child in a {
                bounded(child, depth - 1, budget)?
            }
        }
        Value::Object(o) => {
            for (k, c) in o {
                if k.len() > 256 || k.chars().any(char::is_control) {
                    return Err(invalid());
                }
                *budget = budget.checked_sub(k.len() + 3).ok_or_else(invalid)?;
                bounded(c, depth - 1, budget)?
            }
        }
        _ => (),
    }
    Ok(())
}
fn number(v: &Value) -> Result<f64> {
    v.as_f64()
        .filter(|n| n.abs() <= 9_007_199_254_740_991.)
        .ok_or_else(invalid)
}
impl JsonSchemaSpec {
    pub fn parse(v: &Value) -> Result<Self> {
        bounded(v, 22, &mut (64 * 1024))?;
        let s = Self::node(v, 0)?;
        if !matches!(s.kind, Kind::Object) {
            return Err(invalid());
        }
        Ok(s)
    }
    fn node(v: &Value, d: u8) -> Result<Self> {
        if d > 8 {
            return Err(invalid());
        }
        let map = v.as_object().ok_or_else(invalid)?;
        let kind = match v["type"].as_str() {
            Some("object") => Kind::Object,
            Some("array") => Kind::Array,
            Some("string") => Kind::String,
            Some("integer") => Kind::Integer,
            Some("number") => Kind::Number,
            Some("boolean") => Kind::Boolean,
            Some("null") => Kind::Null,
            _ => return Err(invalid()),
        };
        for (key, x) in map {
            let allowed = match key.as_str() {
                "type" | "enum" => true,
                "description" | "title" => x.as_str().is_some_and(|s| s.len() <= 4096),
                "$schema" => d == 0 && x == "https://json-schema.org/draft/2020-12/schema",
                "properties" | "additionalProperties" | "required" => matches!(kind, Kind::Object),
                "items" | "maxItems" => matches!(kind, Kind::Array),
                "minLength" | "maxLength" => matches!(kind, Kind::String),
                "minimum" | "maximum" => matches!(kind, Kind::Integer | Kind::Number),
                _ => false,
            };
            if !allowed {
                return Err(invalid());
            }
        }
        let mut properties = BTreeMap::new();
        let mut required = BTreeSet::new();
        if let Some(p) = map.get("properties") {
            for (k, val) in p.as_object().ok_or_else(invalid)? {
                if k.is_empty() || properties.len() >= 128 {
                    return Err(invalid());
                }
                properties.insert(k.clone(), Self::node(val, d + 1)?);
            }
        }
        if let Some(r) = map.get("required") {
            for key in r.as_array().ok_or_else(invalid)? {
                let k = key.as_str().ok_or_else(invalid)?;
                if !properties.contains_key(k) || !required.insert(k.to_owned()) {
                    return Err(invalid());
                }
            }
        }
        let count = |k: &str, cap: u64| {
            map.get(k)
                .map(|x| {
                    x.as_u64()
                        .filter(|&i| i <= cap)
                        .map(|i| i as usize)
                        .ok_or_else(invalid)
                })
                .transpose()
        };
        let additional_properties = if matches!(kind, Kind::Object) {
            Some(
                map.get("additionalProperties")
                    .map(|v| v.as_bool().ok_or_else(invalid))
                    .transpose()?
                    .unwrap_or(false),
            )
        } else {
            None
        };
        let mut s = Self {
            kind,
            properties,
            required,
            additional_properties,
            items: map
                .get("items")
                .map(|v| Self::node(v, d + 1).map(Box::new))
                .transpose()?,
            choices: vec![],
            minimum: map.get("minimum").map(number).transpose()?,
            maximum: map.get("maximum").map(number).transpose()?,
            min_length: count("minLength", 65536)?,
            max_length: count("maxLength", 65536)?,
            max_items: count("maxItems", 256)?,
        };
        if s.minimum.zip(s.maximum).is_some_and(|(a, b)| a > b)
            || s.min_length.zip(s.max_length).is_some_and(|(a, b)| a > b)
            || matches!(s.kind, Kind::Array) && s.items.is_none()
        {
            return Err(invalid());
        }
        if let Some(e) = map.get("enum") {
            let choices = e
                .as_array()
                .filter(|a| (1..=64).contains(&a.len()))
                .ok_or_else(invalid)?;
            for (i, x) in choices.iter().enumerate() {
                if choices[..i].contains(x) {
                    return Err(invalid());
                }
                s.check(x)?;
            }
            s.choices = choices.clone();
        }
        Ok(s)
    }
    fn check(&self, v: &Value) -> Result<()> {
        if !self.choices.is_empty() && !self.choices.contains(v) {
            return Err(invalid());
        }
        let valid = match self.kind {
            Kind::Object => {
                let o = v.as_object().ok_or_else(invalid)?;
                for (k, x) in o {
                    if let Some(s) = self.properties.get(k) {
                        s.check(x)?
                    } else if self.additional_properties != Some(true) {
                        return Err(invalid());
                    }
                }
                o.len() <= 128 && self.required.iter().all(|k| o.contains_key(k))
            }
            Kind::Array => {
                let a = v.as_array().ok_or_else(invalid)?;
                if a.len() > self.max_items.unwrap_or(256) {
                    return Err(invalid());
                }
                for x in a {
                    self.items.as_ref().ok_or_else(invalid)?.check(x)?
                }
                true
            }
            Kind::Integer | Kind::Number => {
                let n = number(v)?;
                (!matches!(self.kind, Kind::Integer) || n.fract() == 0.)
                    && self.minimum.is_none_or(|m| n >= m)
                    && self.maximum.is_none_or(|m| n <= m)
            }
            Kind::String => v.as_str().is_some_and(|t| {
                (self.min_length.unwrap_or(0)..=self.max_length.unwrap_or(65536))
                    .contains(&t.chars().count())
            }),
            Kind::Boolean => v.is_boolean(),
            Kind::Null => v.is_null(),
        };
        if !valid {
            return Err(invalid());
        }
        Ok(())
    }
}
pub fn validate_arguments(s: &JsonSchemaSpec, args: &Value) -> Result<()> {
    bounded(args, 9, &mut (512 * 1024))?;
    s.check(args)
}
