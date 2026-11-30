//! The JSON Schemas `tools/list` carries, generated from the Rust types and
//! then reduced to what every consumer accepts.
//!
//! A tool's input schema is read by more than JSON Schema validators: it is
//! handed to model providers, several of which accept only a subset
//! (no `oneOf`, no `type` arrays, no unknown `format`), and it is paid for
//! in tokens in every conversation. So one clean-up, [`tidy`], runs over
//! every schema:
//!
//! - `format` values outside the JSON Schema standard set are dropped
//!   (`uint32`, `double`: generator artefacts that validators warn about);
//! - nullable becomes optional: `type: [T, "null"]` is `type: T`,
//!   `anyOf: [T, null]` is `T`, and an `enum` loses its `null` member.
//!   Inputs still accept `null`; outputs omit absent fields instead of
//!   sending `null` (see [`drop_nulls`]);
//! - a `oneOf` of string constants becomes a plain `enum`, with the notes
//!   of the variants folded into the description;
//! - descriptions are one line each.
//!
//! Output schemas are for validators, not for models (the text block is
//! what a model reads), so they also lose their descriptions and numeric
//! bounds. That is most of the size of `tools/list`.

use std::sync::Arc;

use rmcp::model::JsonObject;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};

/// The `format` values JSON Schema 2020-12 defines.
const STANDARD_FORMATS: [&str; 19] = [
    "date-time",
    "date",
    "time",
    "duration",
    "email",
    "idn-email",
    "hostname",
    "idn-hostname",
    "ipv4",
    "ipv6",
    "uri",
    "uri-reference",
    "iri",
    "iri-reference",
    "uuid",
    "uri-template",
    "json-pointer",
    "relative-json-pointer",
    "regex",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Audience {
    /// A model reads it: descriptions and bounds stay.
    Model,
    /// A validator reads it: shape only.
    Validator,
}

/// JSON Schema of a tool input.
///
/// Subschemas are inlined rather than referenced through `$defs`: several
/// model providers flatten or drop `$ref` in tool schemas, and the inputs
/// are small enough that inlining costs little.
pub(crate) fn input<I: JsonSchema>() -> Arc<JsonObject> {
    let settings = SchemaSettings::draft2020_12().with(|s| s.inline_subschemas = true);
    let mut object = root::<I>(settings);
    // The Rust type's doc comment is noise to a model.
    object.remove("description");
    let mut schema = Value::Object(object);
    tidy(&mut schema, Audience::Model);
    Arc::new(into_object(schema))
}

/// JSON Schema of a tool's structured output.
pub(crate) fn output<O: JsonSchema>() -> Arc<JsonObject> {
    let mut schema = Value::Object(root::<O>(SchemaSettings::draft2020_12()));
    tidy(&mut schema, Audience::Validator);
    Arc::new(into_object(schema))
}

fn root<T: JsonSchema>(settings: SchemaSettings) -> JsonObject {
    let schema = settings.into_generator().into_root_schema_for::<T>();
    let mut object = match serde_json::to_value(schema) {
        Ok(Value::Object(object)) => object,
        // Inputs and outputs are structs, whose schemas are always objects.
        _ => JsonObject::new(),
    };
    // The Rust type name means nothing on the wire. The dialect is the
    // one MCP assumes when a schema names none.
    object.remove("title");
    object.remove("$schema");
    object
}

fn into_object(value: Value) -> JsonObject {
    match value {
        Value::Object(object) => object,
        _ => JsonObject::new(),
    }
}

/// Applies the clean-up to a schema and every schema inside it.
fn tidy(schema: &mut Value, audience: Audience) {
    let Value::Object(node) = schema else {
        return;
    };
    for (keyword, child) in node.iter_mut() {
        match keyword.as_str() {
            // Maps from a name to a schema: the keys are not keywords.
            "properties" | "$defs" | "patternProperties" => {
                if let Value::Object(members) = child {
                    members
                        .values_mut()
                        .for_each(|member| tidy(member, audience));
                }
            }
            "oneOf" | "anyOf" | "allOf" | "prefixItems" => {
                if let Value::Array(branches) = child {
                    branches
                        .iter_mut()
                        .for_each(|branch| tidy(branch, audience));
                }
            }
            "items" | "additionalProperties" | "not" => tidy(child, audience),
            _ => {}
        }
    }
    drop_foreign_format(node);
    drop_null_type(node);
    drop_null_member(node);
    unwrap_nullable(node);
    collapse_constants(node);
    match audience {
        Audience::Model => one_line_description(node),
        Audience::Validator => {
            for keyword in ["description", "minimum", "maximum", "pattern"] {
                node.remove(keyword);
            }
        }
    }
}

fn drop_foreign_format(node: &mut Map<String, Value>) {
    let foreign = node.get("format").is_some_and(|format| {
        !format
            .as_str()
            .is_some_and(|f| STANDARD_FORMATS.contains(&f))
    });
    if foreign {
        node.remove("format");
    }
}

/// `type: [T, "null"]` becomes `type: T`.
fn drop_null_type(node: &mut Map<String, Value>) {
    let Some(Value::Array(types)) = node.get_mut("type") else {
        return;
    };
    types.retain(|name| name != "null");
    if let [only] = types.as_slice() {
        let only = only.clone();
        node.insert("type".to_owned(), only);
    }
}

/// `enum: [.., null]` loses the `null`. The generator writes an optional
/// enum that way, next to `type: [T, "null"]`; with the type reduced to
/// `T`, a `null` member contradicts it, and strict consumers reject the
/// schema. The field stays optional.
fn drop_null_member(node: &mut Map<String, Value>) {
    let Some(Value::Array(members)) = node.get_mut("enum") else {
        return;
    };
    if members.iter().any(|member| !member.is_null()) {
        members.retain(|member| !member.is_null());
    }
}

fn is_null_schema(schema: &Value) -> bool {
    schema.get("type").is_some_and(|name| name == "null")
        || schema.get("const").is_some_and(Value::is_null)
}

/// `anyOf: [T, null]` becomes `T`. What the outer schema says (the field's
/// own description) wins over what `T` says about itself.
fn unwrap_nullable(node: &mut Map<String, Value>) {
    let Some(Value::Array(branches)) = node.get_mut("anyOf") else {
        return;
    };
    branches.retain(|branch| !is_null_schema(branch));
    if branches.len() != 1 {
        return;
    }
    let Some(Value::Object(inner)) = branches.pop() else {
        return;
    };
    node.remove("anyOf");
    for (keyword, value) in inner {
        node.entry(keyword).or_insert(value);
    }
}

/// The string constants of one `oneOf` branch, with the note of the
/// branch if it has one. `None` when the branch is anything else.
fn constants(branch: &Value) -> Option<(Vec<&str>, Option<&str>)> {
    let branch = branch.as_object()?;
    let allowed = ["const", "enum", "type", "description"];
    if !branch
        .keys()
        .all(|keyword| allowed.contains(&keyword.as_str()))
    {
        return None;
    }
    let values = match (branch.get("const"), branch.get("enum")) {
        (Some(Value::String(value)), None) => vec![value.as_str()],
        (None, Some(Value::Array(values))) => {
            values.iter().map(Value::as_str).collect::<Option<_>>()?
        }
        _ => return None,
    };
    Some((values, branch.get("description").and_then(Value::as_str)))
}

/// A `oneOf` whose branches are all string constants becomes an `enum`.
/// schemars writes a unit enum that way as soon as one variant has a doc
/// comment; the comments move into the description.
fn collapse_constants(node: &mut Map<String, Value>) {
    let Some(Value::Array(branches)) = node.get("oneOf") else {
        return;
    };
    let Some(parsed) = branches.iter().map(constants).collect::<Option<Vec<_>>>() else {
        return;
    };
    let mut values = Vec::new();
    let mut notes = Vec::new();
    for (branch_values, note) in parsed {
        if let (Some(note), [value]) = (note, branch_values.as_slice()) {
            notes.push(format!("{value}: {}", one_line(note)));
        }
        values.extend(
            branch_values
                .into_iter()
                .map(|v| Value::String(v.to_owned())),
        );
    }
    let description = [
        node.get("description")
            .and_then(Value::as_str)
            .map(one_line)
            .unwrap_or_default(),
        notes.join(" "),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    node.remove("oneOf");
    node.insert("type".to_owned(), "string".into());
    node.insert("enum".to_owned(), Value::Array(values));
    if !description.is_empty() {
        node.insert("description".to_owned(), description.into());
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn one_line_description(node: &mut Map<String, Value>) {
    if let Some(Value::String(description)) = node.get_mut("description") {
        *description = one_line(description);
    }
}

/// Removes object members that are `null`, at any depth.
///
/// The output schemas declare an absent value as an optional property, not
/// as a nullable one, so structured output must not carry `null`. It is
/// also shorter that way.
pub(crate) fn drop_nulls(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|_, field| !field.is_null());
            fields.values_mut().for_each(drop_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_nulls),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tidied(mut schema: Value, audience: Audience) -> Value {
        tidy(&mut schema, audience);
        schema
    }

    #[test]
    fn nullable_becomes_optional() {
        assert_eq!(
            tidied(
                json!({ "type": ["integer", "null"], "format": "uint32", "minimum": 1 }),
                Audience::Model
            ),
            json!({ "type": "integer", "minimum": 1 })
        );
        assert_eq!(
            tidied(
                json!({
                    "description": "The field.",
                    "anyOf": [
                        { "description": "The type.", "type": "object", "properties": {} },
                        { "type": "null" }
                    ]
                }),
                Audience::Model
            ),
            json!({ "description": "The field.", "type": "object", "properties": {} })
        );
        // A union of two real alternatives is left alone.
        let union = json!({ "anyOf": [{ "type": "string" }, { "type": "integer" }] });
        assert_eq!(tidied(union.clone(), Audience::Model), union);
    }

    /// An optional enum: the generator writes `null` into both the type
    /// and the members. Neither may stay.
    #[test]
    fn an_optional_enum_has_no_null_member() {
        for audience in [Audience::Model, Audience::Validator] {
            assert_eq!(
                tidied(
                    json!({ "type": ["string", "null"], "enum": ["playtime", "name", null] }),
                    audience
                ),
                json!({ "type": "string", "enum": ["playtime", "name"] })
            );
            // Also when the type was already plain.
            assert_eq!(
                tidied(json!({ "type": "string", "enum": ["a", null] }), audience),
                json!({ "type": "string", "enum": ["a"] })
            );
        }
        #[derive(JsonSchema)]
        #[allow(dead_code)]
        enum Sort {
            Playtime,
            Name,
        }
        #[derive(JsonSchema)]
        #[allow(dead_code)]
        struct Args {
            /// How to sort.
            sort: Option<Sort>,
        }
        let schema = input::<Args>();
        assert_eq!(
            schema["properties"]["sort"],
            json!({ "description": "How to sort.", "type": "string", "enum": ["Playtime", "Name"] })
        );
        assert!(schema.get("required").is_none(), "the field stays optional");
    }

    #[test]
    fn standard_formats_stay() {
        assert_eq!(
            tidied(
                json!({ "type": "string", "format": "uri" }),
                Audience::Model
            ),
            json!({ "type": "string", "format": "uri" })
        );
        assert_eq!(
            tidied(
                json!({ "type": "number", "format": "double" }),
                Audience::Model
            ),
            json!({ "type": "number" })
        );
    }

    #[test]
    fn constant_unions_become_enums_with_their_notes() {
        let schema = json!({
            "description": "How strongly.\n\nSecond paragraph.",
            "oneOf": [
                { "enum": ["windows", "mac"], "type": "string" },
                { "const": "deck_verified", "description": "Steam Deck\nrated Verified.", "type": "string" }
            ]
        });
        assert_eq!(
            tidied(schema.clone(), Audience::Model),
            json!({
                "type": "string",
                "enum": ["windows", "mac", "deck_verified"],
                "description": "How strongly. Second paragraph. deck_verified: Steam Deck rated Verified."
            })
        );
        assert_eq!(
            tidied(schema, Audience::Validator),
            json!({ "type": "string", "enum": ["windows", "mac", "deck_verified"] })
        );
        // A union of objects is not a set of constants.
        let objects = json!({ "oneOf": [{ "type": "object", "properties": { "const": { "type": "string" } } }] });
        assert_eq!(tidied(objects.clone(), Audience::Model), objects);
    }

    #[test]
    fn property_names_are_not_keywords() {
        let schema = json!({
            "type": "object",
            "properties": {
                "format": { "type": ["string", "null"], "description": "kept" },
                "description": { "type": "integer", "format": "int64", "minimum": 0 }
            }
        });
        assert_eq!(
            tidied(schema, Audience::Validator),
            json!({
                "type": "object",
                "properties": {
                    "format": { "type": "string" },
                    "description": { "type": "integer" }
                }
            })
        );
    }

    #[test]
    fn nulls_are_dropped_from_objects_only() {
        let mut value =
            json!({ "a": null, "b": { "c": null, "d": 1 }, "e": [null, { "f": null }] });
        drop_nulls(&mut value);
        assert_eq!(value, json!({ "b": { "d": 1 }, "e": [null, {}] }));
    }
}
