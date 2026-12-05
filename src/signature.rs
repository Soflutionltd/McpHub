//! One-line signatures of a tool's arguments, and the few safe type fixes applied to the
//! arguments an agent sends through `mcphub_call`.
//!
//! A signature reads like a function call: `add_memories(memories: [{content: str, source?: str}])`.
//! Optional arguments carry `?`, short enums are listed, nested objects are shown one level deep.
//! It costs a fraction of the JSON schema and is enough to write a correct first call.

use serde_json::Value;

/// Top-level arguments shown before the list ends with `...`.
const MAX_ARGUMENTS: usize = 12;
/// Fields shown for an object nested in an argument.
const MAX_FIELDS: usize = 6;
/// Enum values listed in full; a longer enum shows its base type.
const MAX_ENUM_VALUES: usize = 6;
/// Characters an enum may take before it shows its base type instead.
const MAX_ENUM_CHARS: usize = 60;

/// `tool(a: str, b?: num)`: the arguments of `tool` as its input schema declares them,
/// required ones first.
pub fn compact(tool: &str, schema: &Value) -> String {
    format!("{}({})", tool, fields(schema, 0, MAX_ARGUMENTS))
}

/// `server.tool(a: str, b?: num)`: the same, with the server, for a message that stands alone.
pub fn qualified(server: &str, tool: &str, schema: &Value) -> String {
    format!("{}.{}", server, compact(tool, schema))
}

/// `a: str, b?: num` for an object schema; the required fields first, each group in name order.
/// Past `max` fields, the optional ones left out are written `...`.
fn fields(schema: &Value, depth: usize, max: usize) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return String::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut ordered: Vec<(&String, &Value, bool)> = properties
        .iter()
        .map(|(name, field)| (name, field, required.contains(&name.as_str())))
        .collect();
    ordered.sort_by_key(|(_, _, is_required)| !is_required);
    // Every required field is shown: only optional ones are ever cut.
    let shown = ordered
        .iter()
        .filter(|(_, _, is_required)| *is_required)
        .count()
        .max(max);
    let mut parts: Vec<String> = ordered
        .iter()
        .take(shown)
        .map(|(name, field, is_required)| {
            format!(
                "{}{}: {}",
                name,
                if *is_required { "" } else { "?" },
                type_of(field, depth)
            )
        })
        .collect();
    if ordered.len() > shown {
        parts.push("...".into());
    }
    parts.join(", ")
}

/// The short type of one value: `str`, `num`, `"a"|"b"`, `[str]`, `{k: str}` (one level deep).
fn type_of(schema: &Value, depth: usize) -> String {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        if let Some(listed) = enum_list(values) {
            return listed;
        }
    }
    if let Some(constant) = schema.get("const") {
        return constant.to_string();
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(variants) = schema.get(key).and_then(Value::as_array) {
            return union(variants.iter().map(|variant| type_of(variant, depth)));
        }
    }
    match schema.get("type") {
        Some(Value::String(name)) => named_type(name, schema, depth),
        Some(Value::Array(names)) => union(
            names
                .iter()
                .filter_map(Value::as_str)
                .map(|name| named_type(name, schema, depth)),
        ),
        _ if schema.get("properties").is_some() => named_type("object", schema, depth),
        _ => "any".into(),
    }
}

fn named_type(name: &str, schema: &Value, depth: usize) -> String {
    match name {
        "string" => "str".into(),
        "integer" => "int".into(),
        "number" => "num".into(),
        "boolean" => "bool".into(),
        "null" => "null".into(),
        "array" => match schema.get("items") {
            Some(items) if items.is_object() => format!("[{}]", type_of(items, depth)),
            _ => "[any]".into(),
        },
        "object" => {
            let has_fields = schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| !properties.is_empty());
            if !has_fields {
                "obj".into()
            } else if depth >= 1 {
                "{...}".into()
            } else {
                format!("{{{}}}", fields(schema, depth + 1, MAX_FIELDS))
            }
        }
        _ => "any".into(),
    }
}

/// `"a"|"b"` for a short enum of strings or numbers; `None` when it would be too long.
fn enum_list(values: &[Value]) -> Option<String> {
    if values.is_empty() || values.len() > MAX_ENUM_VALUES {
        return None;
    }
    let listed = values
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("|");
    (listed.chars().count() <= MAX_ENUM_CHARS).then_some(listed)
}

/// The variants of a union, `null` dropped (an optional `?` already says a value may be absent).
fn union(variants: impl Iterator<Item = String>) -> String {
    let mut seen: Vec<String> = Vec::new();
    for variant in variants {
        if variant != "null" && !seen.contains(&variant) {
            seen.push(variant);
        }
    }
    if seen.is_empty() {
        "null".into()
    } else {
        seen.join("|")
    }
}

/// One argument fixed by `coerce`: its path (`memories[0].importance`), and what was read.
#[derive(Debug, Clone, PartialEq)]
pub struct Coerced {
    pub argument: String,
    pub detail: String,
}

/// Fixes the safe type mistakes in `arguments` against the tool's schema, and says which:
/// a number or a boolean sent as text (`"15000"`, `"true"`), and a single value where the
/// schema wants a list. Only an argument whose schema names exactly one type is touched;
/// nothing else is ever converted.
pub fn coerce(schema: &Value, arguments: &mut Value) -> Vec<Coerced> {
    let mut changes = Vec::new();
    coerce_object(schema, arguments, "", &mut changes);
    changes
}

fn coerce_object(schema: &Value, value: &mut Value, path: &str, changes: &mut Vec<Coerced>) {
    let (Some(properties), Some(object)) = (
        schema.get("properties").and_then(Value::as_object),
        value.as_object_mut(),
    ) else {
        return;
    };
    for (name, field) in object.iter_mut() {
        if let Some(field_schema) = properties.get(name) {
            let field_path = if path.is_empty() {
                name.clone()
            } else {
                format!("{}.{}", path, name)
            };
            coerce_value(field_schema, field, &field_path, changes);
        }
    }
}

fn coerce_value(schema: &Value, value: &mut Value, path: &str, changes: &mut Vec<Coerced>) {
    let Some(expected) = single_type(schema) else {
        return;
    };
    match (expected, &*value) {
        ("integer", Value::String(text)) => {
            if let Ok(number) = text.trim().parse::<i64>() {
                changes.push(coerced(path, format!("\"{}\" read as {}", text, number)));
                *value = Value::from(number);
            }
        }
        ("number", Value::String(text)) => {
            let parsed = text.trim().parse::<f64>().ok().filter(|n| n.is_finite());
            if let Some(number) = parsed.and_then(serde_json::Number::from_f64) {
                let number = text
                    .trim()
                    .parse::<i64>()
                    .map(Value::from)
                    .unwrap_or(Value::Number(number));
                changes.push(coerced(path, format!("\"{}\" read as {}", text, number)));
                *value = number;
            }
        }
        ("boolean", Value::String(text)) if text == "true" || text == "false" => {
            changes.push(coerced(path, format!("\"{}\" read as {}", text, text)));
            *value = Value::Bool(text == "true");
        }
        ("array", Value::Array(_)) => {
            if let (Some(items), Value::Array(elements)) = (schema.get("items"), value) {
                for (index, element) in elements.iter_mut().enumerate() {
                    coerce_value(items, element, &format!("{}[{}]", path, index), changes);
                }
            }
        }
        ("array", Value::Null) => {}
        // A list sent as JSON text stays as it is: wrapping it would hide the real mistake.
        ("array", Value::String(text)) if text.trim_start().starts_with('[') => {}
        ("array", _) => {
            let single = value.take();
            changes.push(coerced(path, "single value read as a list of one".into()));
            let mut element = single;
            if let Some(items) = schema.get("items") {
                coerce_value(items, &mut element, &format!("{}[0]", path), changes);
            }
            *value = Value::Array(vec![element]);
        }
        ("object", Value::Object(_)) => coerce_object(schema, value, path, changes),
        _ => {}
    }
}

fn coerced(path: &str, detail: String) -> Coerced {
    Coerced {
        argument: path.to_string(),
        detail,
    }
}

/// The one type a schema declares (`null` aside), or `None` for a union, an enum or no type.
/// Recognizes both JSON Schema `"type": ["integer", "null"]` and Pydantic/Zod nullable unions
/// `"anyOf": [{"type": "integer"}, {"type": "null"}]` (and `oneOf`).
fn single_type(schema: &Value) -> Option<&str> {
    if schema.get("enum").is_some() || schema.get("const").is_some() {
        return None;
    }
    if let Some(ty) = schema.get("type") {
        return match ty {
            Value::String(name) => Some(name.as_str()),
            Value::Array(names) => {
                let named: Vec<&str> = names
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|name| *name != "null")
                    .collect();
                match named.as_slice() {
                    [only] => Some(only),
                    _ => None,
                }
            }
            _ => None,
        };
    }
    for combiner in ["anyOf", "oneOf"] {
        if let Some(variants) = schema.get(combiner).and_then(Value::as_array) {
            let mut non_null: Vec<&Value> = Vec::new();
            for variant in variants {
                if variant.get("type").and_then(Value::as_str) == Some("null") {
                    continue;
                }
                non_null.push(variant);
            }
            if let [only] = non_null.as_slice() {
                return single_type(only);
            }
        }
    }
    None
}

/// Note added to a result whose arguments were fixed.
pub fn coerce_note(changes: &[Coerced]) -> String {
    let parts: Vec<String> = changes
        .iter()
        .map(|change| format!("'{}' {}", change.argument, change.detail))
        .collect();
    format!(
        "Note: {}. Send the declared types next time.",
        parts.join("; ")
    )
}

/// Tools of one server whose name is the asked one written differently: case, `-` or `_`.
/// Exactly one: it is the asked tool. Two or more: ambiguous.
pub fn same_name<'a>(asked: &str, names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let wanted = normalize(asked);
    names.filter(|name| normalize(name) == wanted).collect()
}

/// Tools of one server whose name is close to the asked one (at most two typos, or one name
/// containing the other), closest first. Only ever suggested: never called in its place.
pub fn close_names<'a>(asked: &str, names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let wanted = normalize(asked);
    let typos = if wanted.chars().count() < 4 { 0 } else { 2 };
    let mut close: Vec<(usize, &str)> = names
        .filter_map(|name| {
            let candidate = normalize(name);
            let distance = crate::child::edit_distance(&wanted, &candidate);
            let contained = wanted.chars().count().min(candidate.chars().count()) >= 4
                && (candidate.contains(&wanted) || wanted.contains(&candidate));
            (distance <= typos || contained).then_some((distance, name))
        })
        .collect();
    close.sort();
    close.into_iter().map(|(_, name)| name).collect()
}

fn normalize(name: &str) -> String {
    name.to_lowercase().replace(['-', '_'], "")
}

/// `server` and `tool` from a `tool` written `server.tool` or `server/tool`, for a call that
/// gives no `server`. `None` when the name has no separator or an empty side.
pub fn split_qualified(tool: &str) -> Option<(&str, &str)> {
    let (server, name) = tool.split_once('/').or_else(|| tool.split_once('.'))?;
    (!server.is_empty() && !name.is_empty()).then_some((server, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn signature_lists_required_first_and_marks_optional() {
        let schema = json!({
            "type": "object",
            "properties": {
                "shell": {"type": "string"},
                "command": {"type": "string"},
                "timeout_ms": {"type": "number"},
                "origin": {"type": "string", "enum": ["ui", "llm"]}
            },
            "required": ["command", "timeout_ms"]
        });
        assert_eq!(
            qualified("kilnshell", "start_process", &schema),
            "kilnshell.start_process(command: str, timeout_ms: num, origin?: \"ui\"|\"llm\", shell?: str)"
        );
    }

    #[test]
    fn signature_shows_nested_objects_one_level_deep() {
        let schema = json!({
            "type": "object",
            "properties": {
                "memories": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string"},
                            "source": {"type": "string"},
                            "meta": {"type": "object", "properties": {"a": {"type": "string"}}}
                        },
                        "required": ["content"]
                    }
                }
            },
            "required": ["memories"]
        });
        assert_eq!(
            compact("add_memories", &schema),
            "add_memories(memories: [{content: str, meta?: {...}, source?: str}])"
        );
    }

    #[test]
    fn signature_handles_unions_long_enums_and_missing_schemas() {
        let schema = json!({
            "properties": {
                "id": {"type": ["string", "null"]},
                "value": {"anyOf": [{"type": "string"}, {"type": "number"}]},
                "level": {"type": "string", "enum": ["a", "b", "c", "d", "e", "f", "g"]},
                "free": {},
                "list": {"type": "array"},
                "bag": {"type": "object"}
            }
        });
        assert_eq!(
            compact("t", &schema),
            "t(bag?: obj, free?: any, id?: str, level?: str, list?: [any], value?: str|num)"
        );
        assert_eq!(compact("t", &json!({})), "t()");
        assert_eq!(compact("t", &json!({"type": "object"})), "t()");
    }

    #[test]
    fn signature_cuts_a_long_argument_list() {
        let properties: serde_json::Map<String, Value> = (0..20)
            .map(|i| (format!("a{:02}", i), json!({"type": "string"})))
            .collect();
        let signature = compact("t", &json!({"properties": properties}));
        assert!(signature.ends_with(", ...)"));
        assert_eq!(signature.matches("?: str").count(), MAX_ARGUMENTS);
        let required: Vec<String> = (0..15).map(|i| format!("a{:02}", i)).collect();
        let signature = compact(
            "t",
            &json!({"properties": properties, "required": required}),
        );
        assert_eq!(signature.matches(": str").count(), 15);
        assert_eq!(signature.matches("?: str").count(), 0);
        assert!(signature.ends_with("a14: str, ...)"));
    }

    #[test]
    fn coerce_reads_numbers_and_booleans_sent_as_text() {
        let schema = json!({"properties": {
            "timeout_ms": {"type": "number"},
            "count": {"type": "integer"},
            "ratio": {"type": "number"},
            "force": {"type": "boolean"},
            "name": {"type": "string"}
        }});
        let mut arguments = json!({
            "timeout_ms": "15000", "count": " 3 ", "ratio": "0.5", "force": "true", "name": "42"
        });
        let changes = coerce(&schema, &mut arguments);
        assert_eq!(
            arguments,
            json!({"timeout_ms": 15000, "count": 3, "ratio": 0.5, "force": true, "name": "42"})
        );
        assert_eq!(changes.len(), 4);
    }

    #[test]
    fn coerce_wraps_a_single_value_in_a_list() {
        let schema = json!({"properties": {
            "memories": {"type": "array", "items": {
                "type": "object",
                "properties": {"content": {"type": "string"}, "importance": {"type": "integer"}}
            }},
            "tags": {"type": "array", "items": {"type": "string"}}
        }});
        let mut arguments = json!({
            "memories": {"content": "x", "importance": "5"},
            "tags": "a"
        });
        let changes = coerce(&schema, &mut arguments);
        assert_eq!(
            arguments,
            json!({"memories": [{"content": "x", "importance": 5}], "tags": ["a"]})
        );
        let paths: Vec<&str> = changes.iter().map(|c| c.argument.as_str()).collect();
        assert_eq!(paths, vec!["memories", "memories[0].importance", "tags"]);
        assert_eq!(
            coerce_note(&changes[1..2]),
            "Note: 'memories[0].importance' \"5\" read as 5. Send the declared types next time."
        );
    }

    #[test]
    fn coerce_handles_nullable_anyof_and_oneof_schemas() {
        let schema = json!({"properties": {
            "limit": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
            "dry_run": {"oneOf": [{"type": "boolean"}, {"type": "null"}]},
            "ambiguous": {"anyOf": [{"type": "string"}, {"type": "integer"}, {"type": "null"}]}
        }});
        let mut arguments = json!({
            "limit": "25",
            "dry_run": "false",
            "ambiguous": "10"
        });
        let changes = coerce(&schema, &mut arguments);
        assert_eq!(
            arguments,
            json!({"limit": 25, "dry_run": false, "ambiguous": "10"})
        );
        assert_eq!(changes.len(), 2);
    }

    #[test]
    fn coerce_leaves_everything_else_alone() {
        let schema = json!({"properties": {
            "n": {"type": "number"},
            "flag": {"type": "boolean"},
            "either": {"type": ["string", "number"]},
            "level": {"type": "integer", "enum": [1, 2]},
            "list": {"type": "array", "items": {"type": "string"}},
            "absent": {"type": "array"}
        }});
        let mut arguments = json!({
            "n": "twelve", "flag": "yes", "either": "3", "level": "1",
            "list": "[\"a\"]", "absent": null, "other": "1"
        });
        let before = arguments.clone();
        assert!(coerce(&schema, &mut arguments).is_empty());
        assert_eq!(arguments, before);
        assert!(coerce(&json!({}), &mut json!({"a": "1"})).is_empty());
        assert!(coerce(&schema, &mut json!("not an object")).is_empty());
    }

    #[test]
    fn same_name_ignores_case_dashes_and_underscores() {
        let names = ["list_tables", "execute_sql", "list-projects"];
        assert_eq!(
            same_name("List-Tables", names.into_iter()),
            vec!["list_tables"]
        );
        assert_eq!(
            same_name("listprojects", names.into_iter()),
            vec!["list-projects"]
        );
        assert!(same_name("list_table", names.into_iter()).is_empty());
        let twins = ["get_item", "get-item"];
        assert_eq!(same_name("getitem", twins.into_iter()).len(), 2);
    }

    #[test]
    fn close_names_are_suggested_closest_first() {
        let names = ["add_memory", "add_memories", "search_memory", "recall"];
        assert_eq!(
            close_names("add_memorie", names.into_iter()),
            vec!["add_memories", "add_memory"]
        );
        assert_eq!(close_names("recal", names.into_iter()), vec!["recall"]);
        assert!(close_names("deploy", names.into_iter()).is_empty());
        assert!(close_names("ad", ["ab"].into_iter()).is_empty());
    }

    #[test]
    fn split_qualified_reads_both_separators() {
        assert_eq!(
            split_qualified("supabase.execute_sql"),
            Some(("supabase", "execute_sql"))
        );
        assert_eq!(
            split_qualified("MemoryPilot/recall"),
            Some(("MemoryPilot", "recall"))
        );
        assert_eq!(split_qualified("execute_sql"), None);
        assert_eq!(split_qualified(".x"), None);
        assert_eq!(split_qualified("x/"), None);
    }
}
