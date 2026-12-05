//! Insertion-order-preserving JSON value and custom TOON 4.4 encoder (Option A).
//!
//! Keeps `serde_json` free of the workspace-wide `preserve_order` feature (which would alter
//! `serde_json::Map` across the daemon) while giving `shaping.rs` exact JavaScript key insertion
//! order for JSON rewriting, CSV headers, and TOON 4.4 tabular formatting.

use std::fmt;

use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

/// JSON value whose object entries retain their exact parsed key insertion order.
#[derive(Debug, Clone, PartialEq)]
pub enum OrderedValue {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    String(String),
    Array(Vec<OrderedValue>),
    Object(Vec<(String, OrderedValue)>),
}

impl OrderedValue {
    /// Parses a JSON string while preserving object key insertion order.
    pub fn parse(input: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(input)
    }

    pub fn is_primitive(&self) -> bool {
        matches!(
            self,
            Self::Null
                | Self::Bool(_)
                | Self::Int(_)
                | Self::Uint(_)
                | Self::Float(_)
                | Self::String(_)
        )
    }

    pub fn as_object(&self) -> Option<&[(String, OrderedValue)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[OrderedValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(n) => Some(*n as f64),
            Self::Uint(n) => Some(*n as f64),
            Self::Float(n) => Some(*n),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&OrderedValue> {
        self.as_object()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn from_value(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else if let Some(u) = n.as_u64() {
                    Self::Uint(u)
                } else {
                    Self::Float(n.as_f64().unwrap_or(0.0))
                }
            }
            serde_json::Value::String(s) => Self::String(s.clone()),
            serde_json::Value::Array(arr) => {
                Self::Array(arr.iter().map(Self::from_value).collect())
            }
            serde_json::Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_value(v)))
                    .collect(),
            ),
        }
    }

    /// Compact JSON serialization preserving exact key insertion order.
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Int(n) => out.push_str(&n.to_string()),
            Self::Uint(n) => out.push_str(&n.to_string()),
            Self::Float(f) => {
                if !f.is_finite() {
                    out.push_str("null");
                } else {
                    out.push_str(&format_js_float(*f));
                }
            }
            Self::String(s) => {
                if let Ok(encoded) = serde_json::to_string(s) {
                    out.push_str(&encoded);
                }
            }
            Self::Array(items) => {
                out.push('[');
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Object(entries) => {
                out.push('{');
                for (idx, (key, val)) in entries.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    if let Ok(encoded) = serde_json::to_string(key) {
                        out.push_str(&encoded);
                    }
                    out.push(':');
                    val.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

impl<'de> Deserialize<'de> for OrderedValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OrderedVisitor;

        impl<'de> Visitor<'de> for OrderedVisitor {
            type Value = OrderedValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(OrderedValue::Bool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OrderedValue::Int(v))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OrderedValue::Uint(v))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(OrderedValue::Float(v))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(OrderedValue::String(v.to_string()))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(OrderedValue::String(v))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OrderedValue::Null)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OrderedValue::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(OrderedValue::Array(items))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                // Preserve exact order, updating in place if a duplicate key occurs (JS semantics).
                let mut entries: Vec<(String, OrderedValue)> = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, OrderedValue>()? {
                    if let Some(existing) = entries.iter_mut().find(|(k, _)| k == &key) {
                        existing.1 = value;
                    } else {
                        entries.push((key, value));
                    }
                }
                Ok(OrderedValue::Object(entries))
            }
        }

        deserializer.deserialize_any(OrderedVisitor)
    }
}

/// Checks whether a raw JSON string contains any numeric literal that JS IEEE-754 double parsing
/// could not safely round-trip without precision loss: >= 16 integer digits, > 17 significant
/// digits, or any scientific exponent (`e`/`E`). Exact port of `hasUnsafeNumber` in
/// `client/index.js`.
pub fn has_unsafe_json_number(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut in_string = false;
    let mut in_number = false;
    let mut integer_digits = 0usize;
    let mut significant = 0usize;
    let mut in_fraction = false;
    let mut idx = 0usize;
    while idx < bytes.len() {
        let code = bytes[idx];
        if in_string {
            if code == b'\\' {
                idx += 2;
                continue;
            }
            if code == b'"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        if code.is_ascii_digit() {
            if !in_number {
                in_number = true;
                integer_digits = 0;
                significant = 0;
                in_fraction = false;
            }
            if !in_fraction {
                integer_digits += 1;
            }
            if significant > 0 || code != b'0' {
                significant += 1;
            }
            if integer_digits >= 16 || significant > 17 {
                return true;
            }
        } else if code == b'.' && in_number && !in_fraction {
            in_fraction = true;
        } else if (code == b'e' || code == b'E') && in_number {
            return true;
        } else {
            in_number = false;
            if code == b'"' {
                in_string = true;
            }
        }
        idx += 1;
    }
    false
}

fn format_js_float(f: f64) -> String {
    if f == 0.0 {
        return "0".to_string();
    }
    if f.fract() == 0.0 && f.abs() < 1e21 {
        return format!("{f:.0}");
    }
    serde_json::to_string(&f).unwrap_or_else(|_| f.to_string())
}

// ---------------------------------------------------------------------------
// Custom TOON 4.4 encoder (Option A, matches @toon-format/toon 4.4.0 output)
// ---------------------------------------------------------------------------

/// Encodes an `OrderedValue` into TOON 4.4 format (2-space indent, comma delimiter).
pub fn encode_toon(value: &OrderedValue) -> String {
    let mut lines: Vec<String> = Vec::new();
    match value {
        OrderedValue::Object(entries) => {
            if entries.is_empty() {
                return String::new();
            }
            encode_object_entries(entries, 0, &mut lines);
        }
        OrderedValue::Array(items) => {
            if items.is_empty() {
                return "[]".to_string();
            }
            encode_array(None, items, 0, &mut lines);
        }
        primitive => return format_toon_primitive(primitive),
    }
    lines.join("\n")
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
}

fn encode_object_entries(
    entries: &[(String, OrderedValue)],
    depth: usize,
    lines: &mut Vec<String>,
) {
    let pad = indent(depth);
    for (key, value) in entries {
        let encoded_key = format_toon_key(key);
        match value {
            OrderedValue::Object(child) => {
                lines.push(format!("{pad}{encoded_key}:"));
                if !child.is_empty() {
                    encode_object_entries(child, depth + 1, lines);
                }
            }
            OrderedValue::Array(items) => {
                if items.is_empty() {
                    lines.push(format!("{pad}{encoded_key}: []"));
                } else {
                    encode_array(Some(&encoded_key), items, depth, lines);
                }
            }
            primitive => {
                lines.push(format!(
                    "{pad}{encoded_key}: {}",
                    format_toon_primitive(primitive)
                ));
            }
        }
    }
}

fn encode_array(key: Option<&str>, items: &[OrderedValue], depth: usize, lines: &mut Vec<String>) {
    let pad = indent(depth);
    let prefix = key.unwrap_or("");
    let len = items.len();

    // Case 1: Array of primitives -> inline `key[N]: v1,v2,...`
    if items.iter().all(OrderedValue::is_primitive) {
        let rendered = items
            .iter()
            .map(format_toon_primitive)
            .collect::<Vec<_>>()
            .join(",");
        lines.push(format!("{pad}{prefix}[{len}]: {rendered}"));
        return;
    }

    // Case 2: Uniform array of objects with identical primitive-only keys -> tabular header.
    if let Some(fields) = tabular_fields(items) {
        let header_fields = fields
            .iter()
            .map(|f| format_toon_key(f))
            .collect::<Vec<_>>()
            .join(",");
        lines.push(format!("{pad}{prefix}[{len}]{{{header_fields}}}:"));
        let row_pad = indent(depth + 1);
        for item in items {
            if let OrderedValue::Object(entries) = item {
                let row = fields
                    .iter()
                    .map(|field| {
                        entries
                            .iter()
                            .find(|(k, _)| k == field)
                            .map(|(_, v)| format_toon_primitive(v))
                            .unwrap_or_else(|| "null".to_string())
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                lines.push(format!("{row_pad}{row}"));
            }
        }
        return;
    }

    // Case 3: General list items (`- ...`).
    lines.push(format!("{pad}{prefix}[{len}]:"));
    let item_pad = indent(depth + 1);
    for item in items {
        match item {
            OrderedValue::Object(entries) if !entries.is_empty() => {
                let (first_key, first_val) = &entries[0];
                let fk = format_toon_key(first_key);
                match first_val {
                    OrderedValue::Object(child) => {
                        lines.push(format!("{item_pad}- {fk}:"));
                        if !child.is_empty() {
                            encode_object_entries(child, depth + 3, lines);
                        }
                    }
                    OrderedValue::Array(arr) if arr.is_empty() => {
                        lines.push(format!("{item_pad}- {fk}: []"));
                    }
                    OrderedValue::Array(arr) => {
                        let mut sub = Vec::new();
                        encode_array(Some(&fk), arr, 0, &mut sub);
                        if let Some((first_line, rest)) = sub.split_first() {
                            lines.push(format!("{item_pad}- {first_line}"));
                            let cont_pad = indent(depth + 2);
                            for r in rest {
                                lines.push(format!("{cont_pad}{r}"));
                            }
                        }
                    }
                    prim => {
                        lines.push(format!("{item_pad}- {fk}: {}", format_toon_primitive(prim)));
                    }
                }
                if entries.len() > 1 {
                    encode_object_entries(&entries[1..], depth + 2, lines);
                }
            }
            OrderedValue::Object(_) => {
                lines.push(format!("{item_pad}- {{}}"));
            }
            OrderedValue::Array(arr) if arr.is_empty() => {
                lines.push(format!("{item_pad}- []"));
            }
            OrderedValue::Array(arr) => {
                let mut sub = Vec::new();
                encode_array(None, arr, 0, &mut sub);
                if let Some((first_line, rest)) = sub.split_first() {
                    lines.push(format!("{item_pad}- {first_line}"));
                    let cont_pad = indent(depth + 2);
                    for r in rest {
                        lines.push(format!("{cont_pad}{r}"));
                    }
                }
            }
            prim => {
                lines.push(format!("{item_pad}- {}", format_toon_primitive(prim)));
            }
        }
    }
}

/// Returns the shared field list if every element is an Object with the exact same non-empty set
/// of keys (in the first row's order) and all values are primitives.
fn tabular_fields(items: &[OrderedValue]) -> Option<Vec<&str>> {
    let first = items.first()?.as_object()?;
    if first.is_empty() {
        return None;
    }
    let fields: Vec<&str> = first.iter().map(|(k, _)| k.as_str()).collect();
    for item in items {
        let entries = item.as_object()?;
        if entries.len() != fields.len() {
            return None;
        }
        for (key, val) in entries {
            if !val.is_primitive() || !fields.contains(&key.as_str()) {
                return None;
            }
        }
    }
    Some(fields)
}

fn format_toon_key(key: &str) -> String {
    if is_bare_toon_key(key) {
        key.to_string()
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    }
}

fn is_bare_toon_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

fn format_toon_primitive(value: &OrderedValue) -> String {
    match value {
        OrderedValue::Null => "null".to_string(),
        OrderedValue::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        OrderedValue::Int(n) => n.to_string(),
        OrderedValue::Uint(n) => n.to_string(),
        OrderedValue::Float(f) => {
            if !f.is_finite() {
                "null".to_string()
            } else {
                format_js_float(*f)
            }
        }
        OrderedValue::String(s) => format_toon_string(s),
        OrderedValue::Array(_) | OrderedValue::Object(_) => "null".to_string(),
    }
}

fn format_toon_string(s: &str) -> String {
    if needs_toon_quoting(s) {
        serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
    } else {
        s.to_string()
    }
}

fn needs_toon_quoting(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace) {
        return true;
    }
    if matches!(s, "true" | "false" | "null") {
        return true;
    }
    if s.starts_with('-') {
        return true;
    }
    if looks_like_number(s) {
        return true;
    }
    s.chars().any(|c| {
        matches!(
            c,
            ':' | '"' | '\\' | '[' | ']' | '{' | '}' | ',' | '\n' | '\r' | '\t'
        ) || c.is_control()
    })
}

fn looks_like_number(s: &str) -> bool {
    // Matches standard JSON/numeric forms (including leading zeros like "05").
    if s.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    s.parse::<f64>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toon_encoder_matches_official_toon_4_4_outputs() {
        let cases = [
            (
                r#"{"rows":[{"id":1,"name":"alpha"},{"id":2,"name":"beta"}],"tags":[]}"#,
                "rows[2]{id,name}:\n  1,alpha\n  2,beta\ntags: []",
            ),
            (
                r#"[{"id":1,"name":"a,b"},{"id":2,"name":"c:d"}]"#,
                "[2]{id,name}:\n  1,\"a,b\"\n  2,\"c:d\"",
            ),
            (
                r#"{"a":[1,2,3],"b":["x","true","42",""," lead","-dash"]}"#,
                "a[3]: 1,2,3\nb[6]: x,\"true\",\"42\",\"\",\" lead\",\"-dash\"",
            ),
            (
                r#"{"nested":{"x":1,"y":{"z":true}},"emptyObj":{}}"#,
                "nested:\n  x: 1\n  y:\n    z: true\nemptyObj:",
            ),
            (
                r#"{"mixed":[{"a":1},{"b":2}]}"#,
                "mixed[2]:\n  - a: 1\n  - b: 2",
            ),
            (
                r#"{"listOfObj":[{"id":1,"tags":["a","b"]},{"id":2,"tags":[]}]}"#,
                "listOfObj[2]:\n  - id: 1\n    tags[2]: a,b\n  - id: 2\n    tags: []",
            ),
            (r#"[]"#, "[]"),
            (r#"{}"#, ""),
            (r#""hello""#, "hello"),
        ];
        for (input, expected) in cases {
            let parsed = OrderedValue::parse(input).expect("valid JSON");
            assert_eq!(encode_toon(&parsed), expected, "input={input}");
        }
    }

    #[test]
    fn ordered_value_preserves_insertion_order_and_detects_unsafe_numbers() {
        let raw = r#"{"__proto__":{"x":1},"b":2,"a":3}"#;
        let parsed = OrderedValue::parse(raw).unwrap();
        assert_eq!(parsed.to_json_string(), raw);
        let arr = OrderedValue::parse("[1,2]").unwrap();
        assert_eq!(arr.as_array().map(|a| a.len()), Some(2));

        assert!(has_unsafe_json_number(
            r#"{"amount":1234.12345678901234567,"note":null}"#
        ));
        assert!(has_unsafe_json_number(r#"[{"id":12345678901234567}]"#));
        assert!(!has_unsafe_json_number(r#"{"id":12345,"price":19.99}"#));
        assert!(!has_unsafe_json_number(
            r#"{"text":"12345678901234567890"}"#
        ));
    }
}
