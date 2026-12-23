//! Typed input/output schemas and validation helpers for registered tools and skills.
//!
//! Uses Rust standard library + `serde`/`serde_json` only. Schemas default to
//! closed objects (`additional_properties: false`) to prevent silent unknown-key
//! acceptance, matching `docs/v2/HERMES.md` and Hermes closed-argument validation.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Maximum nesting depth permitted in a schema definition or validated payload.
pub const MAX_SCHEMA_DEPTH: usize = 16;
/// Maximum number of direct properties on a single object schema.
pub const MAX_SCHEMA_PROPERTIES: usize = 64;
/// Maximum number of explicit enum values allowed on a single schema node.
pub const MAX_ENUM_VALUES: usize = 64;
/// Maximum byte length for a schema description or spoken prompt.
pub const MAX_SCHEMA_TEXT_LEN: usize = 1024;

/// Primitive or composite JSON-Schema-aligned data type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaType {
    Null,
    Boolean,
    Integer,
    Number,
    String,
    Array,
    Object,
    Any,
}

impl SchemaType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Boolean => "boolean",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::String => "string",
            Self::Array => "array",
            Self::Object => "object",
            Self::Any => "any",
        }
    }

    /// Returns whether `value` matches this schema type.
    pub fn matches_value(self, value: &Value) -> bool {
        match (self, value) {
            (Self::Any, _) => true,
            (Self::Null, Value::Null) => true,
            (Self::Boolean, Value::Bool(_)) => true,
            (Self::Integer, Value::Number(n)) => n.is_i64() || n.is_u64(),
            (Self::Number, Value::Number(n)) => n.as_f64().is_some_and(f64::is_finite),
            (Self::String, Value::String(_)) => true,
            (Self::Array, Value::Array(_)) => true,
            (Self::Object, Value::Object(_)) => true,
            _ => false,
        }
    }
}

impl fmt::Display for SchemaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deterministic, JSON-Schema-compatible schema node with optional voice-first hints.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Schema {
    pub schema_type: SchemaType,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, Schema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
    #[serde(default)]
    pub additional_properties: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<Schema>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enum_values: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_items: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// Marks protected/credential fields so voice and transcript layers never dictate or echo them.
    #[serde(default)]
    pub sensitive: bool,
    /// Optional concise spoken question used by voice-first parameter prompting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoken_prompt: Option<String>,
}

impl Schema {
    fn of(schema_type: SchemaType) -> Self {
        Self {
            schema_type,
            description: String::new(),
            properties: BTreeMap::new(),
            required: Vec::new(),
            additional_properties: false,
            items: None,
            enum_values: Vec::new(),
            min_length: None,
            max_length: None,
            minimum: None,
            maximum: None,
            min_items: None,
            max_items: None,
            default: None,
            sensitive: false,
            spoken_prompt: None,
        }
    }

    pub fn null() -> Self {
        Self::of(SchemaType::Null)
    }

    pub fn boolean() -> Self {
        Self::of(SchemaType::Boolean)
    }

    pub fn integer() -> Self {
        Self::of(SchemaType::Integer)
    }

    pub fn number() -> Self {
        Self::of(SchemaType::Number)
    }

    pub fn string() -> Self {
        Self::of(SchemaType::String)
    }

    pub fn string_enum<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut s = Self::string();
        s.enum_values = values.into_iter().map(|v| Value::String(v.into())).collect();
        s
    }

    pub fn array(items: Schema) -> Self {
        let mut s = Self::of(SchemaType::Array);
        s.items = Some(Box::new(items));
        s
    }

    /// Creates a closed object schema (`additional_properties = false`).
    pub fn object() -> Self {
        Self::of(SchemaType::Object)
    }

    /// Creates an open object schema (`additional_properties = true`).
    pub fn open_object() -> Self {
        let mut s = Self::of(SchemaType::Object);
        s.additional_properties = true;
        s
    }

    pub fn any() -> Self {
        Self::of(SchemaType::Any)
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_spoken_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.spoken_prompt = Some(prompt.into());
        self
    }

    pub fn with_sensitive(mut self, sensitive: bool) -> Self {
        self.sensitive = sensitive;
        self
    }

    pub fn allow_additional_properties(mut self, allow: bool) -> Self {
        self.additional_properties = allow;
        self
    }

    pub fn property(mut self, name: impl Into<String>, schema: Schema) -> Self {
        self.properties.insert(name.into(), schema);
        self
    }

    pub fn required_property(mut self, name: impl Into<String>, schema: Schema) -> Self {
        let name = name.into();
        if !self.required.contains(&name) {
            self.required.push(name.clone());
        }
        self.properties.insert(name, schema);
        self
    }

    pub fn with_enum(mut self, values: Vec<Value>) -> Self {
        self.enum_values = values;
        self
    }

    pub fn with_length_bounds(mut self, min: Option<usize>, max: Option<usize>) -> Self {
        self.min_length = min;
        self.max_length = max;
        self
    }

    pub fn with_numeric_bounds(mut self, min: Option<f64>, max: Option<f64>) -> Self {
        self.minimum = min;
        self.maximum = max;
        self
    }

    pub fn with_item_bounds(mut self, min: Option<usize>, max: Option<usize>) -> Self {
        self.min_items = min;
        self.max_items = max;
        self
    }

    pub fn with_default(mut self, value: Value) -> Self {
        self.default = Some(value);
        self
    }

    /// Validates that this schema definition is well-formed and bounded.
    pub fn validate_definition(&self) -> Result<(), Vec<SchemaIssue>> {
        let mut issues = Vec::new();
        self.validate_definition_inner("$", 0, &mut issues);
        if issues.is_empty() {
            Ok(())
        } else {
            Err(issues)
        }
    }

    fn validate_definition_inner(&self, path: &str, depth: usize, issues: &mut Vec<SchemaIssue>) {
        if depth > MAX_SCHEMA_DEPTH {
            issues.push(SchemaIssue {
                path: path.to_owned(),
                kind: SchemaIssueKind::DepthExceeded {
                    max_depth: MAX_SCHEMA_DEPTH,
                },
            });
            return;
        }
        if self.description.len() > MAX_SCHEMA_TEXT_LEN {
            issues.push(SchemaIssue {
                path: path.to_owned(),
                kind: SchemaIssueKind::TextTooLong {
                    field: "description".to_owned(),
                    len: self.description.len(),
                    max: MAX_SCHEMA_TEXT_LEN,
                },
            });
        }
        if self.description.chars().any(is_disallowed_control) {
            issues.push(SchemaIssue {
                path: path.to_owned(),
                kind: SchemaIssueKind::ControlCharacters {
                    field: "description".to_owned(),
                },
            });
        }
        if let Some(prompt) = &self.spoken_prompt {
            if prompt.trim().is_empty() {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::EmptySpokenPrompt,
                });
            } else if prompt.len() > MAX_SCHEMA_TEXT_LEN {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::TextTooLong {
                        field: "spoken_prompt".to_owned(),
                        len: prompt.len(),
                        max: MAX_SCHEMA_TEXT_LEN,
                    },
                });
            } else if prompt.chars().any(is_disallowed_control) {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::ControlCharacters {
                        field: "spoken_prompt".to_owned(),
                    },
                });
            }
        }

        if self.enum_values.len() > MAX_ENUM_VALUES {
            issues.push(SchemaIssue {
                path: path.to_owned(),
                kind: SchemaIssueKind::TooManyEnumValues {
                    count: self.enum_values.len(),
                    max: MAX_ENUM_VALUES,
                },
            });
        }
        for (index, val) in self.enum_values.iter().enumerate() {
            if !self.schema_type.matches_value(val) {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::EnumValueTypeMismatch {
                        index,
                        expected: self.schema_type,
                    },
                });
            }
        }

        if self.schema_type != SchemaType::Object {
            if !self.properties.is_empty() {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::PropertiesOnNonObject,
                });
            }
            if !self.required.is_empty() {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::RequiredOnNonObject,
                });
            }
        } else {
            if self.properties.len() > MAX_SCHEMA_PROPERTIES {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::TooManyProperties {
                        count: self.properties.len(),
                        max: MAX_SCHEMA_PROPERTIES,
                    },
                });
            }
            for (name, child) in &self.properties {
                if name.trim().is_empty() {
                    issues.push(SchemaIssue {
                        path: path.to_owned(),
                        kind: SchemaIssueKind::EmptyPropertyName,
                    });
                } else if name.chars().any(|c| c.is_control() || c == '\0') {
                    issues.push(SchemaIssue {
                        path: path.to_owned(),
                        kind: SchemaIssueKind::InvalidPropertyName { name: name.clone() },
                    });
                }
                let child_path = format!("{path}.{name}");
                child.validate_definition_inner(&child_path, depth + 1, issues);
            }
            let mut seen_required = BTreeSet::new();
            for req in &self.required {
                if !seen_required.insert(req.as_str()) {
                    issues.push(SchemaIssue {
                        path: path.to_owned(),
                        kind: SchemaIssueKind::DuplicateRequiredField { field: req.clone() },
                    });
                }
                if !self.properties.contains_key(req) {
                    issues.push(SchemaIssue {
                        path: path.to_owned(),
                        kind: SchemaIssueKind::RequiredFieldUndeclared { field: req.clone() },
                    });
                }
            }
        }

        if self.schema_type != SchemaType::Array {
            if self.items.is_some() {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::ItemsOnNonArray,
                });
            }
            if self.min_items.is_some() || self.max_items.is_some() {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::ArrayBoundsOnNonArray,
                });
            }
        } else {
            if let (Some(min), Some(max)) = (self.min_items, self.max_items)
                && min > max
            {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::InvalidItemBounds { min, max },
                });
            }
            if let Some(items) = &self.items {
                let item_path = format!("{path}[]");
                items.validate_definition_inner(&item_path, depth + 1, issues);
            }
        }

        if self.schema_type != SchemaType::String
            && (self.min_length.is_some() || self.max_length.is_some())
        {
            issues.push(SchemaIssue {
                path: path.to_owned(),
                kind: SchemaIssueKind::StringBoundsOnNonString,
            });
        } else if let (Some(min), Some(max)) = (self.min_length, self.max_length)
            && min > max
        {
            issues.push(SchemaIssue {
                path: path.to_owned(),
                kind: SchemaIssueKind::InvalidLengthBounds { min, max },
            });
        }

        if !matches!(self.schema_type, SchemaType::Integer | SchemaType::Number)
            && (self.minimum.is_some() || self.maximum.is_some())
        {
            issues.push(SchemaIssue {
                path: path.to_owned(),
                kind: SchemaIssueKind::NumericBoundsOnNonNumeric,
            });
        } else {
            if self.minimum.is_some_and(|v| !v.is_finite())
                || self.maximum.is_some_and(|v| !v.is_finite())
            {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::NonFiniteNumericBound,
                });
            } else if let (Some(min), Some(max)) = (self.minimum, self.maximum)
                && min > max
            {
                issues.push(SchemaIssue {
                    path: path.to_owned(),
                    kind: SchemaIssueKind::InvalidNumericBounds { min, max },
                });
            }
        }

        if let Some(default_val) = &self.default
            && let Err(errs) = self.validate_value(default_val)
        {
            let reason = errs
                .into_iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            issues.push(SchemaIssue {
                path: path.to_owned(),
                kind: SchemaIssueKind::DefaultValueInvalid { reason },
            });
        }
    }

    /// Validates a JSON value against this schema.
    pub fn validate_value(&self, value: &Value) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        self.validate_value_inner(value, "$", 0, &mut errors);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn validate_value_inner(
        &self,
        value: &Value,
        path: &str,
        depth: usize,
        errors: &mut Vec<ValidationError>,
    ) {
        if depth > MAX_SCHEMA_DEPTH {
            errors.push(ValidationError {
                path: path.to_owned(),
                kind: ValidationErrorKind::DepthExceeded {
                    max_depth: MAX_SCHEMA_DEPTH,
                },
            });
            return;
        }
        if !self.schema_type.matches_value(value) {
            errors.push(ValidationError {
                path: path.to_owned(),
                kind: ValidationErrorKind::TypeMismatch {
                    expected: self.schema_type,
                    actual: json_type_name(value),
                },
            });
            return;
        }
        if !self.enum_values.is_empty() && !self.enum_values.iter().any(|allowed| allowed == value)
        {
            errors.push(ValidationError {
                path: path.to_owned(),
                kind: ValidationErrorKind::EnumMismatch {
                    allowed: self.enum_values.clone(),
                },
            });
        }
        match value {
            Value::String(text) => {
                let char_len = text.chars().count();
                if let Some(min) = self.min_length
                    && char_len < min
                {
                    errors.push(ValidationError {
                        path: path.to_owned(),
                        kind: ValidationErrorKind::StringTooShort {
                            min,
                            actual: char_len,
                        },
                    });
                }
                if let Some(max) = self.max_length
                    && char_len > max
                {
                    errors.push(ValidationError {
                        path: path.to_owned(),
                        kind: ValidationErrorKind::StringTooLong {
                            max,
                            actual: char_len,
                        },
                    });
                }
            }
            Value::Number(num) => {
                if let Some(actual) = num.as_f64() {
                    if let Some(min) = self.minimum
                        && actual < min
                    {
                        errors.push(ValidationError {
                            path: path.to_owned(),
                            kind: ValidationErrorKind::NumberTooSmall { min, actual },
                        });
                    }
                    if let Some(max) = self.maximum
                        && actual > max
                    {
                        errors.push(ValidationError {
                            path: path.to_owned(),
                            kind: ValidationErrorKind::NumberTooLarge { max, actual },
                        });
                    }
                }
            }
            Value::Array(items) => {
                if let Some(min) = self.min_items
                    && items.len() < min
                {
                    errors.push(ValidationError {
                        path: path.to_owned(),
                        kind: ValidationErrorKind::ArrayTooShort {
                            min,
                            actual: items.len(),
                        },
                    });
                }
                if let Some(max) = self.max_items
                    && items.len() > max
                {
                    errors.push(ValidationError {
                        path: path.to_owned(),
                        kind: ValidationErrorKind::ArrayTooLong {
                            max,
                            actual: items.len(),
                        },
                    });
                }
                if let Some(item_schema) = &self.items {
                    for (idx, item) in items.iter().enumerate() {
                        let item_path = format!("{path}[{idx}]");
                        item_schema.validate_value_inner(item, &item_path, depth + 1, errors);
                    }
                }
            }
            Value::Object(map) => {
                for req in &self.required {
                    if !map.contains_key(req) {
                        errors.push(ValidationError {
                            path: format!("{path}.{req}"),
                            kind: ValidationErrorKind::MissingRequired { field: req.clone() },
                        });
                    }
                }
                for (key, val) in map {
                    if let Some(prop_schema) = self.properties.get(key) {
                        let child_path = format!("{path}.{key}");
                        prop_schema.validate_value_inner(val, &child_path, depth + 1, errors);
                    } else if !self.additional_properties {
                        errors.push(ValidationError {
                            path: format!("{path}.{key}"),
                            kind: ValidationErrorKind::UnknownProperty {
                                field: key.clone(),
                                allowed: self.properties.keys().cloned().collect(),
                            },
                        });
                    }
                }
            }
            _ => {}
        }
    }

    /// Returns metadata for required top-level object properties missing from `value`.
    ///
    /// Used by both router preflight checks and voice-first parameter prompting.
    pub fn missing_required_fields(&self, value: &Value) -> Vec<MissingField> {
        if self.schema_type != SchemaType::Object {
            return Vec::new();
        }
        let provided = value.as_object();
        self.required
            .iter()
            .filter(|name| provided.is_none_or(|map| !map.contains_key(*name)))
            .map(|name| {
                let prop = self.properties.get(name);
                MissingField {
                    name: name.clone(),
                    schema_type: prop.map_or(SchemaType::Any, |p| p.schema_type),
                    description: prop.map(|p| p.description.clone()).unwrap_or_default(),
                    spoken_prompt: prop.and_then(|p| p.spoken_prompt.clone()),
                    enum_values: prop.map(|p| p.enum_values.clone()).unwrap_or_default(),
                    sensitive: prop.is_some_and(|p| p.sensitive),
                }
            })
            .collect()
    }

    /// Returns deterministic JSON paths of every property marked `sensitive = true`.
    pub fn sensitive_field_paths(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_sensitive("$", 0, &mut out);
        out
    }

    fn collect_sensitive(&self, path: &str, depth: usize, out: &mut Vec<String>) {
        if depth > MAX_SCHEMA_DEPTH {
            return;
        }
        if self.sensitive {
            out.push(path.to_owned());
        }
        for (name, prop) in &self.properties {
            prop.collect_sensitive(&format!("{path}.{name}"), depth + 1, out);
        }
        if let Some(items) = &self.items {
            items.collect_sensitive(&format!("{path}[]"), depth + 1, out);
        }
    }

    /// Converts this typed schema into a standard JSON Schema `Value` suitable
    /// for Hermes/OpenAI tool parameter catalogs.
    pub fn to_json_schema(&self) -> Value {
        let mut map = Map::new();
        if self.schema_type != SchemaType::Any {
            map.insert(
                "type".into(),
                Value::String(self.schema_type.as_str().into()),
            );
        }
        if !self.description.is_empty() {
            map.insert("description".into(), Value::String(self.description.clone()));
        }
        if !self.enum_values.is_empty() {
            map.insert("enum".into(), Value::Array(self.enum_values.clone()));
        }
        if let Some(default) = &self.default {
            map.insert("default".into(), default.clone());
        }
        if self.schema_type == SchemaType::String {
            if let Some(min) = self.min_length {
                map.insert("minLength".into(), Value::from(min));
            }
            if let Some(max) = self.max_length {
                map.insert("maxLength".into(), Value::from(max));
            }
        }
        if matches!(self.schema_type, SchemaType::Integer | SchemaType::Number) {
            if let Some(min) = self.minimum
                && let Some(n) = serde_json::Number::from_f64(min)
            {
                map.insert("minimum".into(), Value::Number(n));
            }
            if let Some(max) = self.maximum
                && let Some(n) = serde_json::Number::from_f64(max)
            {
                map.insert("maximum".into(), Value::Number(n));
            }
        }
        if self.schema_type == SchemaType::Array {
            if let Some(items) = &self.items {
                map.insert("items".into(), items.to_json_schema());
            }
            if let Some(min) = self.min_items {
                map.insert("minItems".into(), Value::from(min));
            }
            if let Some(max) = self.max_items {
                map.insert("maxItems".into(), Value::from(max));
            }
        }
        if self.schema_type == SchemaType::Object {
            let mut props = Map::new();
            for (k, v) in &self.properties {
                props.insert(k.clone(), v.to_json_schema());
            }
            map.insert("properties".into(), Value::Object(props));
            if !self.required.is_empty() {
                map.insert(
                    "required".into(),
                    Value::Array(
                        self.required
                            .iter()
                            .map(|r| Value::String(r.clone()))
                            .collect(),
                    ),
                );
            }
            map.insert(
                "additionalProperties".into(),
                Value::Bool(self.additional_properties),
            );
        }
        Value::Object(map)
    }
}

/// Structural defect detected while validating a `Schema` definition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SchemaIssue {
    pub path: String,
    pub kind: SchemaIssueKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SchemaIssueKind {
    DepthExceeded {
        max_depth: usize,
    },
    TooManyProperties {
        count: usize,
        max: usize,
    },
    TooManyEnumValues {
        count: usize,
        max: usize,
    },
    TextTooLong {
        field: String,
        len: usize,
        max: usize,
    },
    ControlCharacters {
        field: String,
    },
    EmptySpokenPrompt,
    EmptyPropertyName,
    InvalidPropertyName {
        name: String,
    },
    DuplicateRequiredField {
        field: String,
    },
    RequiredFieldUndeclared {
        field: String,
    },
    PropertiesOnNonObject,
    RequiredOnNonObject,
    ItemsOnNonArray,
    StringBoundsOnNonString,
    NumericBoundsOnNonNumeric,
    ArrayBoundsOnNonArray,
    InvalidLengthBounds {
        min: usize,
        max: usize,
    },
    InvalidNumericBounds {
        min: f64,
        max: f64,
    },
    NonFiniteNumericBound,
    InvalidItemBounds {
        min: usize,
        max: usize,
    },
    EnumValueTypeMismatch {
        index: usize,
        expected: SchemaType,
    },
    DefaultValueInvalid {
        reason: String,
    },
}

impl fmt::Display for SchemaIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {:?}", self.path, self.kind)
    }
}

/// Payload defect detected while validating a `serde_json::Value` against a `Schema`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValidationError {
    pub path: String,
    pub kind: ValidationErrorKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ValidationErrorKind {
    TypeMismatch {
        expected: SchemaType,
        actual: String,
    },
    MissingRequired {
        field: String,
    },
    UnknownProperty {
        field: String,
        allowed: Vec<String>,
    },
    EnumMismatch {
        allowed: Vec<Value>,
    },
    StringTooShort {
        min: usize,
        actual: usize,
    },
    StringTooLong {
        max: usize,
        actual: usize,
    },
    NumberTooSmall {
        min: f64,
        actual: f64,
    },
    NumberTooLarge {
        max: f64,
        actual: f64,
    },
    ArrayTooShort {
        min: usize,
        actual: usize,
    },
    ArrayTooLong {
        max: usize,
        actual: usize,
    },
    DepthExceeded {
        max_depth: usize,
    },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ValidationErrorKind::TypeMismatch { expected, actual } => {
                write!(f, "{}: expected {expected}, got {actual}", self.path)
            }
            ValidationErrorKind::MissingRequired { field } => {
                write!(f, "{}: missing required property `{field}`", self.path)
            }
            ValidationErrorKind::UnknownProperty { field, allowed } => {
                write!(
                    f,
                    "{}: unknown property `{field}` (allowed: {})",
                    self.path,
                    if allowed.is_empty() {
                        "none".to_owned()
                    } else {
                        allowed.join(", ")
                    }
                )
            }
            ValidationErrorKind::EnumMismatch { .. } => {
                write!(f, "{}: value is not one of the allowed choices", self.path)
            }
            ValidationErrorKind::StringTooShort { min, actual } => {
                write!(
                    f,
                    "{}: string length {actual} is shorter than minimum {min}",
                    self.path
                )
            }
            ValidationErrorKind::StringTooLong { max, actual } => {
                write!(
                    f,
                    "{}: string length {actual} exceeds maximum {max}",
                    self.path
                )
            }
            ValidationErrorKind::NumberTooSmall { min, actual } => {
                write!(f, "{}: value {actual} is below minimum {min}", self.path)
            }
            ValidationErrorKind::NumberTooLarge { max, actual } => {
                write!(f, "{}: value {actual} exceeds maximum {max}", self.path)
            }
            ValidationErrorKind::ArrayTooShort { min, actual } => {
                write!(
                    f,
                    "{}: array length {actual} is shorter than minimum {min}",
                    self.path
                )
            }
            ValidationErrorKind::ArrayTooLong { max, actual } => {
                write!(
                    f,
                    "{}: array length {actual} exceeds maximum {max}",
                    self.path
                )
            }
            ValidationErrorKind::DepthExceeded { max_depth } => {
                write!(f, "{}: payload exceeds max depth {max_depth}", self.path)
            }
        }
    }
}

/// Summary of a missing required input parameter for voice prompting or preflight diagnostics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MissingField {
    pub name: String,
    pub schema_type: SchemaType,
    pub description: String,
    pub spoken_prompt: Option<String>,
    pub enum_values: Vec<Value>,
    pub sensitive: bool,
}

fn json_type_name(value: &Value) -> String {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
    .to_owned()
}

fn is_disallowed_control(c: char) -> bool {
    c == '\0' || (c.is_control() && !matches!(c, '\n' | '\t'))
}
