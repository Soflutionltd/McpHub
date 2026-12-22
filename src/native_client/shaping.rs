//! Result shaping, CSV/TOON formatting, terminal noise removal, and bounded handle store
//! (`read_result` / `search_result`).
//!
//! Direct port of `client/index.js` lines 715-1175.

use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

mod process;
mod views;

use super::ordered_json::{encode_toon, has_unsafe_json_number, OrderedValue};
use super::utf16::{
    find_case_insensitive_utf16, slice_utf16, truncate_utf16, utf16_len, Utf16Error,
};

pub const DEFAULT_RESULT_MAX_CHARS: usize = 60_000;
pub const RESULT_MAX_CHARS_FLOOR: usize = 1_000;
pub const STORED_RESULT_LIMIT: usize = 16;
const RESULT_TTL: Duration = Duration::from_secs(15 * 60);
pub const SHAPING_HINT_MIN_CHARS: usize = 8_000;
/// Minimum JSON size (UTF-16 chars) before a homogeneous tabular array is automatically
/// formatted as TOON when `format` is omitted.
pub const AUTO_TOON_MIN_CHARS: usize = 4_096;
const AUTO_TOON_MIN_ROWS: usize = 5;

const REPEATED_LINE_MIN: usize = 5;
const REPEATED_LINE_MIN_CHARS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Toon,
    Csv,
}

impl OutputFormat {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "json" => Some(Self::Json),
            "toon" => Some(Self::Toon),
            "csv" => Some(Self::Csv),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Toon => "toon",
            Self::Csv => "csv",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ShapingOptions {
    pub fields: Option<Vec<String>>,
    pub max_rows: Option<i64>,
    pub max_chars: Option<i64>,
    pub format: Option<OutputFormat>,
    pub raw: bool,
}

#[derive(Debug)]
enum ProcessSource {
    StoredText,
    Original(Box<str>),
    Unavailable(&'static str),
}

#[derive(Debug)]
struct StoredEntry {
    handle: String,
    text: String,
    server: String,
    source: ProcessSource,
    created: Instant,
}

/// Client-local FIFO. Opaque decimal handles must not alias after a client restart.
#[derive(Debug, Default)]
pub struct ResultStore {
    stored: Mutex<VecDeque<Arc<StoredEntry>>>,
    default_max_chars: usize,
}

impl ResultStore {
    pub fn new(default_max_chars: usize) -> Self {
        Self {
            stored: Mutex::default(),
            default_max_chars,
        }
    }

    pub fn default_max_chars(&self) -> usize {
        self.default_max_chars
    }

    #[cfg(test)]
    pub fn store(&self, text: String, server: String) -> String {
        self.insert(text, server, ProcessSource::StoredText)
            .unwrap()
    }

    fn insert(&self, text: String, server: String, source: ProcessSource) -> Option<String> {
        // Preserve the r[0-9]+ wire format without exposing sequential identifiers.
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).ok()?;
        let handle = format!("r{}", u128::from_be_bytes(nonce));
        let mut stored = self.stored.lock().unwrap_or_else(|e| e.into_inner());
        stored.retain(|entry| entry.created.elapsed() < RESULT_TTL);
        stored.push_back(Arc::new(StoredEntry {
            handle: handle.clone(),
            text,
            server,
            source,
            created: Instant::now(),
        }));
        if stored.len() > STORED_RESULT_LIMIT {
            stored.pop_front();
        }
        Some(handle)
    }

    fn authorized(
        &self,
        handle: Option<&str>,
        owner_allows: impl Fn(&str) -> bool,
    ) -> Result<Arc<StoredEntry>, Value> {
        let entry = {
            let mut stored = self.stored.lock().unwrap_or_else(|e| e.into_inner());
            stored.retain(|entry| entry.created.elapsed() < RESULT_TTL);
            stored
                .iter()
                .find(|e| Some(e.handle.as_str()) == handle)
                .cloned()
        };
        entry.filter(|entry| owner_allows(&entry.server)).ok_or_else(|| {
            text_result(
                format!("Unknown result handle: only the last {STORED_RESULT_LIMIT} cut results in this client are kept for {} minutes. Verify the outcome before retrying a write.", RESULT_TTL.as_secs() / 60),
                true,
            )
        })
    }
}

fn bounded_shaping(
    value: Option<i64>,
    floor: usize,
    name: &str,
    notes: &mut Vec<String>,
) -> Option<usize> {
    let raw = value?;
    let floor_i64 = floor as i64;
    if raw >= floor_i64 {
        Some(raw as usize)
    } else {
        notes.push(format!("{name} {raw} raised to {floor}, its minimum."));
        Some(floor)
    }
}

fn is_primitive_scalar(value: &OrderedValue) -> bool {
    !matches!(value, OrderedValue::Array(_) | OrderedValue::Object(_))
}

/// Returns `true` when `value` is (or wraps) a homogeneous tabular list of at least
/// `AUTO_TOON_MIN_ROWS` flat objects sharing the exact same keys — the shape where TOON
/// tabular encoding achieves large token savings with lossless readability.
fn is_homogeneous_tabular(value: &OrderedValue) -> bool {
    let rows: &[OrderedValue] = match value {
        OrderedValue::Array(items) => items.as_slice(),
        OrderedValue::Object(entries) => {
            let lists: Vec<&[OrderedValue]> = entries
                .iter()
                .filter_map(|(_, v)| match v {
                    OrderedValue::Array(items) if items.iter().any(is_row) => {
                        Some(items.as_slice())
                    }
                    _ => None,
                })
                .collect();
            if lists.len() != 1 {
                return false;
            }
            lists[0]
        }
        _ => return false,
    };
    if rows.len() < AUTO_TOON_MIN_ROWS {
        return false;
    }
    let Some(OrderedValue::Object(first)) = rows.first() else {
        return false;
    };
    if first.len() < 2 {
        return false;
    }
    let expected_keys: Vec<&str> = first.iter().map(|(k, _)| k.as_str()).collect();
    rows.iter().all(|row| match row {
        OrderedValue::Object(entries) if entries.len() == expected_keys.len() => entries
            .iter()
            .zip(&expected_keys)
            .all(|((k, v), exp)| k.as_str() == *exp && is_primitive_scalar(v)),
        _ => false,
    })
}

fn is_row(value: &OrderedValue) -> bool {
    matches!(value, OrderedValue::Object(_))
}

fn prune_empty(value: OrderedValue) -> OrderedValue {
    match value {
        OrderedValue::Array(items) => {
            OrderedValue::Array(items.into_iter().map(prune_empty).collect())
        }
        OrderedValue::Object(entries) => {
            let kept = entries
                .into_iter()
                .filter(|(_, child)| {
                    !matches!(child, OrderedValue::Null)
                        && !matches!(child, OrderedValue::String(s) if s.is_empty())
                })
                .map(|(key, child)| (key, prune_empty(child)))
                .collect();
            OrderedValue::Object(kept)
        }
        other => other,
    }
}

fn shape_rows(
    value: OrderedValue,
    fields: Option<&[String]>,
    max_rows: Option<usize>,
    notes: &mut Vec<String>,
) -> OrderedValue {
    let shape_array = |mut rows: Vec<OrderedValue>, label: &str, notes: &mut Vec<String>| {
        if let Some(limit) = max_rows {
            if rows.len() > limit {
                notes.push(format!(
                    "{label}: kept {limit} of {} rows (max_rows).",
                    rows.len()
                ));
                rows.truncate(limit);
            }
        }
        if let Some(wanted) = fields {
            rows = rows
                .into_iter()
                .map(|row| match row {
                    OrderedValue::Object(mut entries) => {
                        let mut projected = Vec::with_capacity(wanted.len());
                        for (index, key) in wanted.iter().enumerate() {
                            if let Some((_, val)) = entries.iter_mut().find(|(k, _)| k == key) {
                                let selected = if wanted[index + 1..].contains(key) {
                                    val.clone()
                                } else {
                                    std::mem::replace(val, OrderedValue::Null)
                                };
                                projected.push((key.clone(), selected));
                            }
                        }
                        OrderedValue::Object(projected)
                    }
                    other => other,
                })
                .collect();
        }
        OrderedValue::Array(rows)
    };

    match value {
        OrderedValue::Array(items) => shape_array(items, "result", notes),
        OrderedValue::Object(entries) => {
            let has_any_rows = entries
                .iter()
                .any(|(_, child)| matches!(child, OrderedValue::Array(a) if a.iter().any(is_row)));
            if !has_any_rows {
                notes.push(
                    "fields and max_rows ignored: no array of rows at the root of this result."
                        .to_string(),
                );
                return OrderedValue::Object(entries);
            }
            let mapped = entries
                .into_iter()
                .map(|(key, child)| match child {
                    OrderedValue::Array(items) if items.iter().any(is_row) => {
                        let shaped = shape_array(items, &key, notes);
                        (key, shaped)
                    }
                    other => (key, other),
                })
                .collect();
            OrderedValue::Object(mapped)
        }
        other => {
            notes.push(
                "fields and max_rows ignored: no array of rows at the root of this result."
                    .to_string(),
            );
            other
        }
    }
}

fn count_rows(value: &OrderedValue) -> usize {
    let rows_of = |child: &OrderedValue| match child {
        OrderedValue::Array(items) if items.iter().any(is_row) => items.len(),
        _ => 0,
    };
    match value {
        OrderedValue::Array(_) => rows_of(value),
        OrderedValue::Object(entries) => entries
            .iter()
            .map(|(_, child)| rows_of(child))
            .max()
            .unwrap_or(0),
        _ => 0,
    }
}

fn parse_json_container(text: &str) -> Option<OrderedValue> {
    let first = text.trim_start().chars().next()?;
    if first != '{' && first != '[' {
        return None;
    }
    if has_unsafe_json_number(text) {
        return None;
    }
    OrderedValue::parse(text).ok()
}

fn csv_cell(value: Option<&OrderedValue>) -> String {
    let Some(val) = value else {
        return String::new();
    };
    let text = match val {
        OrderedValue::Null => return String::new(),
        OrderedValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        OrderedValue::Int(n) => n.to_string(),
        OrderedValue::Uint(n) => n.to_string(),
        OrderedValue::Float(_) | OrderedValue::Array(_) | OrderedValue::Object(_) => {
            val.to_json_string()
        }
        OrderedValue::String(s) => s.clone(),
    };
    let needs_quote = text.contains('"')
        || text.contains(',')
        || text.contains('\n')
        || text.contains('\r')
        || text != text.trim();
    if needs_quote {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

fn encode_csv(json: &OrderedValue) -> Option<String> {
    let mut head: Vec<String> = Vec::new();
    let rows: &[OrderedValue] = match json {
        OrderedValue::Array(items) => items.as_slice(),
        OrderedValue::Object(entries) => {
            let lists: Vec<(&str, &[OrderedValue])> = entries
                .iter()
                .filter_map(|(k, v)| match v {
                    OrderedValue::Array(items) if items.iter().any(is_row) => {
                        Some((k.as_str(), items.as_slice()))
                    }
                    _ => None,
                })
                .collect();
            if lists.len() != 1 {
                return None;
            }
            let (list_key, list_rows) = lists[0];
            for (key, value) in entries {
                if key == list_key {
                    continue;
                }
                let formatted = match value {
                    OrderedValue::Array(_) | OrderedValue::Object(_) => value.to_json_string(),
                    OrderedValue::String(s) if s.contains('\n') || s.contains('\r') => {
                        value.to_json_string()
                    }
                    OrderedValue::String(s) => s.clone(),
                    OrderedValue::Null => "null".to_string(),
                    OrderedValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
                    OrderedValue::Int(n) => n.to_string(),
                    OrderedValue::Uint(n) => n.to_string(),
                    OrderedValue::Float(_) => value.to_json_string(),
                };
                head.push(format!("# {key}: {formatted}"));
            }
            head.push(format!("# {list_key}:"));
            list_rows
        }
        _ => return None,
    };

    if rows.is_empty() || !rows.iter().all(is_row) {
        return None;
    }

    let mut columns: Vec<&str> = Vec::new();
    let mut known: HashSet<&str> = HashSet::new();
    for row in rows {
        if let OrderedValue::Object(entries) = row {
            for (key, _) in entries {
                if known.insert(key.as_str()) {
                    columns.push(key.as_str());
                }
            }
        }
    }
    if columns.is_empty() {
        return None;
    }

    let mut lines = head;
    lines.push(
        columns
            .iter()
            .map(|col| csv_cell(Some(&OrderedValue::String((*col).to_string()))))
            .collect::<Vec<_>>()
            .join(","),
    );
    for row in rows {
        if let OrderedValue::Object(entries) = row {
            let line = columns
                .iter()
                .map(|col| {
                    let val = entries.iter().find(|(k, _)| k == col).map(|(_, v)| v);
                    csv_cell(val)
                })
                .collect::<Vec<_>>()
                .join(",");
            lines.push(line);
        }
    }
    Some(lines.join("\n"))
}

fn ansi_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
            .expect("valid ANSI regex")
    })
}

/// Strips ANSI escape sequences, in-place carriage-return redraws, and runs of 5+ identical
/// long lines (>= 20 trimmed UTF-16 chars). Preserves ordinary text, short repeated data lines,
/// and standard CRLF endings.
pub fn remove_terminal_noise(text: &str) -> String {
    if !text.contains('\x1b') && !text.contains('\r') && !text.contains('\n') {
        return text.to_string();
    }
    let stripped = ansi_regex().replace_all(text, "");
    let mut out: Vec<Cow<'_, str>> = Vec::new();
    let mut run = 0usize;

    let flush = |out: &mut Vec<Cow<'_, str>>, run: &mut usize| {
        if *run >= REPEATED_LINE_MIN {
            let drop_count = *run - 1;
            let new_len = out.len().saturating_sub(drop_count);
            out.truncate(new_len);
            out.push(Cow::Owned(format!(
                "[McpHub: the line above came {} times in a row]",
                *run
            )));
        }
        *run = 0;
    };

    for raw_line in stripped.split('\n') {
        let body = raw_line.trim_end_matches('\r');
        let line = if body.contains('\r') {
            body.rsplit('\r').next().unwrap_or("")
        } else {
            raw_line
        };
        if run > 0
            && out.last().map(Cow::as_ref) == Some(line)
            && utf16_len(line.trim()) >= REPEATED_LINE_MIN_CHARS
        {
            run += 1;
        } else {
            flush(&mut out, &mut run);
            run = 1;
        }
        out.push(Cow::Borrowed(line));
    }
    flush(&mut out, &mut run);
    out.join("\n")
}

#[derive(Debug)]
pub struct ShapedText {
    pub text: String,
    is_json: bool,
}

/// Applies JSON pruning, row shaping, TOON/CSV formatting, terminal noise removal, and UTF-16
/// length cutting to a single text content block.
pub fn shape_text(
    text: impl Into<String>,
    shaping: &ShapingOptions,
    notes: &mut Vec<String>,
    server: &str,
    store: &ResultStore,
    single_block: bool,
) -> ShapedText {
    let mut shaped = text.into();
    let mut source = ProcessSource::Unavailable("Expected one complete JSON list of flat objects.");
    let mut is_json = false;
    let mut total_u16;
    if let Some(parsed) = parse_json_container(&shaped) {
        // Keep exact input only for a complete, unprojected block. Formatting may
        // prune keys, round floats or replace JSON with TOON before the cut.
        source = if !single_block {
            ProcessSource::Unavailable("Cannot aggregate a result split across content blocks.")
        } else if shaping.fields.is_some() || shaping.max_rows.is_some() {
            ProcessSource::Unavailable("Repeat the original call without fields or max_rows.")
        } else if shaped.len() > process::MAX_BYTES {
            ProcessSource::Unavailable("JSON processing is limited to 4 MiB.")
        } else {
            ProcessSource::Original(std::mem::take(&mut shaped).into_boxed_str())
        };
        drop(shaped);
        let mut current = prune_empty(parsed);
        if shaping.fields.is_some() || shaping.max_rows.is_some() {
            let max_rows = bounded_shaping(shaping.max_rows, 1, "max_rows", notes);
            current = shape_rows(current, shaping.fields.as_deref(), max_rows, notes);
        }
        shaped = current.to_json_string();
        let rows = if shaping.fields.is_some() || shaping.max_rows.is_some() {
            0
        } else {
            count_rows(&current)
        };
        let shaped_u16_len = utf16_len(&shaped);
        total_u16 = shaped_u16_len;
        is_json = true;
        if rows > 1 && shaped_u16_len >= SHAPING_HINT_MIN_CHARS {
            notes.push(format!(
                "Large result: {shaped_u16_len} chars for {rows} rows. Next time pass fields (keys to keep) and max_rows to this call."
            ));
        }
        match shaping.format {
            Some(OutputFormat::Toon) => {
                shaped = encode_toon(&current);
                total_u16 = utf16_len(&shaped);
                is_json = false;
            }
            Some(OutputFormat::Csv) => match encode_csv(&current) {
                None => {
                    notes.push(
                        "csv needs a list of rows (or an object holding one): sent as JSON."
                            .to_string(),
                    );
                }
                Some(csv) => {
                    shaped = csv;
                    total_u16 = utf16_len(&shaped);
                    is_json = false;
                }
            },
            Some(OutputFormat::Json) => {}
            None => {
                if shaped_u16_len >= AUTO_TOON_MIN_CHARS && is_homogeneous_tabular(&current) {
                    let toon = encode_toon(&current);
                    let toon_u16_len = utf16_len(&toon);
                    if toon_u16_len * 100 <= shaped_u16_len * 85 {
                        let saved_pct = 100 - (toon_u16_len * 100 / shaped_u16_len);
                        notes.push(format!(
                            "Formatted as TOON (saved {saved_pct}% chars). Pass format: \"json\" or raw: true for JSON."
                        ));
                        shaped = toon;
                        total_u16 = toon_u16_len;
                        is_json = false;
                    }
                }
            }
        }
    } else if shaped.trim_start().starts_with(['{', '[']) {
        total_u16 = utf16_len(&shaped);
        if let Some(fmt) = shaping.format {
            if fmt != OutputFormat::Json {
                notes.push(format!(
                    "format {} not applied: this JSON holds a number too large to rewrite safely, or is not complete.",
                    fmt.as_str()
                ));
            }
        }
    } else {
        total_u16 = utf16_len(&shaped);
        if shaped.contains('\n') || shaped.contains('\r') || shaped.contains('\x1b') {
            let quiet = remove_terminal_noise(&shaped);
            let quiet_u16 = utf16_len(&quiet);
            if quiet_u16 < total_u16 {
                notes.push(format!(
                    "Terminal noise removed ({} chars: colour codes, progress redraws, long lines repeated in a row). raw: true gives the original.",
                    total_u16 - quiet_u16
                ));
                shaped = quiet;
                total_u16 = quiet_u16;
            }
        }
    }

    let limit = bounded_shaping(
        shaping.max_chars,
        RESULT_MAX_CHARS_FLOOR,
        "max_chars",
        notes,
    )
    .unwrap_or_else(|| store.default_max_chars());
    if total_u16 <= limit {
        return ShapedText {
            text: shaped,
            is_json,
        };
    }

    let head = truncate_utf16(&shaped, limit);
    let head_text = head.text.to_string();
    let head_u16 = head.next_utf16;
    if matches!(&source, ProcessSource::Original(raw) if **raw == shaped) {
        source = ProcessSource::StoredText;
    }
    let can_process = !matches!(source, ProcessSource::Unavailable(_));
    let Some(handle) = store.insert(shaped, server.to_string(), source) else {
        notes.push(format!(
            "Result cut at {head_u16} of {total_u16} chars and not stored: secure randomness unavailable."
        ));
        return ShapedText {
            text: head_text,
            is_json: false,
        };
    };
    notes.push(format!(
        "Result cut at {head_u16} of {total_u16} chars. To find something in the rest without reading it all: mcphub_call server \"mcphub\", tool \"search_result\", arguments {{\"handle\":\"{handle}\",\"query\":\"words to find\"}}. To read on: tool \"read_result\", arguments {{\"handle\":\"{handle}\",\"offset\":{head_u16}}}."
    ));
    if can_process {
        notes.push(
            r#"For a flat JSON list in this block, replace offset with "process":{"aggregate":{"op":"count"}}. Optional filter {field,op,value}, sort {field,order}, group_by, limit; sum/min/max/avg take an integer field."#.into(),
        );
    }
    ShapedText {
        text: head_text,
        is_json: false,
    }
}

/// Strips `structuredContent` from a tool result, promoting it into a text content block only
/// when no text content block is already present (matches `withStructuredText` in `client/index.js`).
pub fn with_structured_text(mut result: Value) -> Value {
    let Some(obj) = result.as_object_mut() else {
        return result;
    };
    let structured = obj.remove("structuredContent");
    let has_text = obj
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        });
    if !has_text {
        if let Some(sc) = structured {
            let entry = obj
                .entry("content".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = entry.as_array_mut() {
                arr.push(text_block(sc.to_string()));
            }
        }
    }
    result
}

pub struct ShapedBatchResult {
    pub batch_value: Value,
    pub notes: Vec<String>,
}

fn take_text(item: &mut Value) -> Option<String> {
    match item.get_mut("text")? {
        Value::String(text) => Some(std::mem::take(text)),
        _ => None,
    }
}

fn is_text(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("text")
}

/// Mutate only text blocks. A standalone call never needs a parsed batch value.
pub fn shape_child_result(
    mut result: Value,
    shaping: &ShapingOptions,
    server: &str,
    store: &ResultStore,
) -> Value {
    let is_err = result.get("isError").and_then(Value::as_bool) == Some(true);
    if shaping.raw || is_err {
        return result;
    }
    let Some(obj) = result.as_object_mut() else {
        return result;
    };
    let content = obj
        .entry("content")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Value::Array(items) = content else {
        *content = Value::Array(Vec::new());
        return result;
    };
    let mut notes = Vec::new();
    let single_block = items.len() == 1;
    for item in items.iter_mut().filter(|item| is_text(item)) {
        let original = take_text(item).unwrap_or_default();
        let shaped = shape_text(original, shaping, &mut notes, server, store, single_block);
        item["text"] = Value::String(shaped.text);
    }
    if !notes.is_empty() {
        items.push(text_block(format!("[McpHub] {}", notes.join(" "))));
    }
    result
}

/// A batch delivers only the text (or a single JSON container) and separate notes.
pub fn shape_batch_result(
    mut result: Value,
    shaping: &ShapingOptions,
    server: &str,
    store: &ResultStore,
) -> ShapedBatchResult {
    let bypass = shaping.raw || result.get("isError").and_then(Value::as_bool) == Some(true);
    let mut notes = Vec::new();
    let mut joined: Option<ShapedText> = None;
    let items = result.get_mut("content").and_then(Value::as_array_mut);
    let single_block = items.as_ref().is_some_and(|blocks| blocks.len() == 1);
    for item in items.into_iter().flatten().filter(|item| is_text(item)) {
        let original = take_text(item);
        let shaped = if bypass {
            let Some(text) = original else { continue };
            ShapedText {
                text,
                is_json: false,
            }
        } else {
            shape_text(
                original.unwrap_or_default(),
                shaping,
                &mut notes,
                server,
                store,
                single_block,
            )
        };
        if let Some(previous) = &mut joined {
            previous.text.push('\n');
            previous.text.push_str(&shaped.text);
            previous.is_json = false;
        } else {
            joined = Some(shaped);
        }
    }
    let batch_value = match joined {
        Some(ShapedText {
            text,
            is_json: true,
        }) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        Some(shaped) => Value::String(shaped.text),
        None => Value::String(String::new()),
    };
    ShapedBatchResult { batch_value, notes }
}

pub fn extract_text(result: &Value) -> Cow<'_, str> {
    let mut texts = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| is_text(item))
        .filter_map(|item| item.get("text").and_then(Value::as_str));
    let first = texts.next().unwrap_or("");
    let Some(second) = texts.next() else {
        return Cow::Borrowed(first);
    };
    let mut joined = String::with_capacity(first.len() + second.len() + 1);
    joined.push_str(first);
    for text in std::iter::once(second).chain(texts) {
        joined.push('\n');
        joined.push_str(text);
    }
    Cow::Owned(joined)
}

fn text_block(text: String) -> Value {
    let mut block = serde_json::Map::new();
    block.insert("type".into(), Value::String("text".into()));
    block.insert("text".into(), Value::String(text));
    Value::Object(block)
}

/// Builds a JSON MCP tool result with text content and optional `isError: true`.
pub fn text_result(message: impl Into<String>, is_error: bool) -> Value {
    let mut result = serde_json::Map::new();
    result.insert(
        "content".into(),
        Value::Array(vec![text_block(message.into())]),
    );
    if is_error {
        result.insert("isError".into(), Value::Bool(true));
    }
    Value::Object(result)
}

/// Reads a slice of a previously cut result stored in `store`.
pub fn read_stored_result(
    store: &ResultStore,
    handle: Option<&str>,
    offset: Option<i64>,
    length: Option<i64>,
    owner_allows: impl Fn(&str) -> bool,
) -> Value {
    let stored = match store.authorized(handle, owner_allows) {
        Ok(entry) => entry,
        Err(error) => return error,
    };
    let full = stored.text.as_str();

    let full_u16 = utf16_len(full);
    let offset_i64 = offset.unwrap_or(0);
    if offset_i64 < 0 || offset_i64 as usize > full_u16 {
        return text_result(
            format!("offset must be an integer between 0 and {full_u16}."),
            true,
        );
    }
    let offset_u16 = offset_i64 as usize;

    let length_u16 = match length {
        Some(len) if len < 1 => {
            return text_result("length must be a positive integer.", true);
        }
        Some(len) => len as usize,
        None => store.default_max_chars(),
    };

    let chunk = match slice_utf16(full, offset_u16, length_u16) {
        Ok(slice) => slice,
        Err(Utf16Error::InsideCharacter { offset: bad }) => {
            return text_result(
                format!(
                    "offset {bad} is inside a character: use {} or {}.",
                    bad.saturating_sub(1),
                    bad + 1
                ),
                true,
            );
        }
    };

    let next = chunk.next_utf16;
    let footer = if next < full_u16 {
        format!("[McpHub] chars {offset_u16} to {next} of {full_u16}. Next offset: {next}.")
    } else {
        format!("[McpHub] chars {offset_u16} to {next} of {full_u16}. End of result.")
    };

    json!({
        "content": [
            { "type": "text", "text": chunk.text },
            { "type": "text", "text": footer }
        ]
    })
}

/// Searches a previously cut result for one or more whitespace-separated words, returning ranked
/// excerpts with their exact UTF-16 offsets for `read_result`.
pub fn search_stored_result(
    store: &ResultStore,
    handle: Option<&str>,
    query: Option<&str>,
    context: Option<i64>,
    max_matches: Option<i64>,
    owner_allows: impl Fn(&str) -> bool,
) -> Value {
    let stored = match store.authorized(handle, owner_allows) {
        Ok(entry) => entry,
        Err(error) => return error,
    };
    let handle_display = &stored.handle;
    let full = stored.text.as_str();

    let mut seen = HashSet::new();
    let terms: Vec<String> = query
        .unwrap_or("")
        .to_lowercase()
        .split_whitespace()
        .filter(|w| !w.is_empty() && seen.insert((*w).to_string()))
        .take(12)
        .map(ToOwned::to_owned)
        .collect();
    if terms.is_empty() {
        return text_result("query must be one or more words to find.", true);
    }

    let context_i64 = context.unwrap_or(200);
    if !(20..=2000).contains(&context_i64) {
        return text_result("context must be an integer between 20 and 2000.", true);
    }
    let context_u16 = context_i64 as usize;

    let max_matches_i64 = max_matches.unwrap_or(8);
    if !(1..=50).contains(&max_matches_i64) {
        return text_result("max_matches must be an integer between 1 and 50.", true);
    }
    let max_matches_usize = max_matches_i64 as usize;

    let full_u16 = utf16_len(full);
    const HIT_LIMIT_PER_TERM: usize = 5_000;

    #[derive(Clone, Copy)]
    struct Hit {
        at: usize,
        end: usize,
        term_idx: usize,
    }

    let mut hits: Vec<Hit> = Vec::new();
    let mut capped = false;
    let mut found = vec![false; terms.len()];

    for (term_idx, term) in terms.iter().enumerate() {
        let positions = find_case_insensitive_utf16(full, term);
        if !positions.is_empty() {
            found[term_idx] = true;
        }
        for (count, (at, end)) in positions.into_iter().enumerate() {
            if count >= HIT_LIMIT_PER_TERM {
                capped = true;
                break;
            }
            hits.push(Hit { at, end, term_idx });
        }
    }

    if hits.is_empty() {
        let listed = terms
            .iter()
            .map(|t| serde_json::to_string(t).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(", ");
        return text_result(
            format!("[McpHub] No match for {listed} in the {full_u16} chars of {handle_display}."),
            false,
        );
    }

    hits.sort_by_key(|h| h.at);

    struct Passage {
        start: usize,
        end: usize,
        terms: HashSet<usize>,
    }

    let mut passages: Vec<Passage> = Vec::new();
    for hit in &hits {
        let merged = if let Some(last) = passages.last_mut() {
            if hit.at.saturating_sub(last.end) <= context_u16
                && hit.end.saturating_sub(last.start) <= context_u16 * 6
            {
                last.end = last.end.max(hit.end);
                last.terms.insert(hit.term_idx);
                true
            } else {
                false
            }
        } else {
            false
        };
        if !merged {
            let mut set = HashSet::new();
            set.insert(hit.term_idx);
            passages.push(Passage {
                start: hit.at,
                end: hit.end,
                terms: set,
            });
        }
    }

    let mut frequency = vec![0usize; terms.len()];
    for hit in &hits {
        frequency[hit.term_idx] += 1;
    }

    let mut ranked: Vec<(usize, f64, usize)> = passages
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let weight: f64 = p
                .terms
                .iter()
                .map(|&t| 1.0 / (frequency[t].max(1) as f64))
                .sum();
            (p.terms.len(), weight, idx)
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| passages[a.2].start.cmp(&passages[b.2].start))
    });
    ranked.truncate(max_matches_usize);

    const BUDGET: usize = 20_000;
    let mut chosen: Vec<(usize, String, usize)> = Vec::new();
    let mut used = 0usize;

    for (_, _, idx) in ranked {
        let passage = &passages[idx];
        let mut from = passage.start.saturating_sub(context_u16);
        // If `from` lands inside a surrogate pair, back up by 1 UTF-16 unit to the leading surrogate.
        let slice = match slice_utf16(full, from, passage.end - from + context_u16) {
            Ok(s) => s,
            Err(Utf16Error::InsideCharacter { .. }) => {
                from = from.saturating_sub(1);
                slice_utf16(full, from, passage.end - from + context_u16)
                    .expect("previous unit is always a valid leading surrogate")
            }
        };
        let excerpt_u16 = slice.next_utf16 - from;
        if !chosen.is_empty() && used + excerpt_u16 > BUDGET {
            continue;
        }
        used += excerpt_u16;
        chosen.push((from, slice.text.to_string(), slice.next_utf16));
    }

    chosen.sort_by_key(|(from, _, _)| *from);

    let mut content: Vec<Value> = chosen
        .into_iter()
        .map(|(from, excerpt, to)| {
            json!({
                "type": "text",
                "text": format!("[chars {from} to {to}]\n{excerpt}")
            })
        })
        .collect();

    let missing: Vec<String> = terms
        .iter()
        .enumerate()
        .filter(|(idx, _)| !found[*idx])
        .map(|(_, t)| serde_json::to_string(t).unwrap_or_default())
        .collect();
    let missing_note = if missing.is_empty() {
        String::new()
    } else {
        format!(" Never found: {}.", missing.join(", "))
    };
    let cap_suffix = if capped { "+" } else { "" };
    let shown = content.len();
    content.push(json!({
        "type": "text",
        "text": format!(
            "[McpHub] {shown} of {} passages shown, {}{cap_suffix} matches in {full_u16} chars.{missing_note} Read around one with read_result and its offset.",
            passages.len(),
            hits.len()
        )
    }));

    json!({ "content": content })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note_handle(notes: &[String], offset: usize) -> &str {
        let pattern = Regex::new(&format!(r#""handle":"(r[0-9]+)","offset":{offset}\}}"#)).unwrap();
        notes
            .iter()
            .find_map(|note| pattern.captures(note))
            .expect("cut note with the correct offset")
            .get(1)
            .unwrap()
            .as_str()
    }

    async fn process(store: &ResultStore, handle: &str, spec: Value) -> Value {
        let args = json!({"handle":handle, "process":spec});
        store
            .process(args.as_object().unwrap(), |server| server == "fake")
            .await
    }

    fn processed(response: Value) -> Value {
        assert_ne!(response["isError"], true, "{response}");
        serde_json::from_str(&extract_text(&response)).unwrap()
    }

    #[tokio::test]
    async fn process_all_ten_thousand_rows_before_sorting_and_limiting() {
        let store = ResultStore::new(1000);
        let rows: Vec<_> = (0..10_000)
            .map(|n| json!({"bucket":n % 2, "amount":n, "active":n >= 5000}))
            .collect();
        let cut = shape_batch_result(
            text_result(json!({"items":rows}).to_string(), false),
            &ShapingOptions::default(),
            "fake",
            &store,
        );
        assert!(cut
            .notes
            .iter()
            .any(|note| note.contains("Formatted as TOON")));
        let handle = note_handle(&cut.notes, 1000);
        let summary = processed(
            process(
                &store,
                handle,
                json!({
                    "filter":{"field":"active","op":"eq","value":true},
                    "group_by":"bucket", "aggregate":{"op":"sum","field":"amount"},
                    "sort":{"field":"value","order":"desc"}, "limit":1
                }),
            )
            .await,
        );
        assert_eq!(
            summary,
            json!({
                "input_rows":10000, "matched_rows":5000, "total_rows":2, "truncated":true,
                "rows":[{"group":1,"count":2500,"value":18_750_000}]
            })
        );
        let sorted = processed(
            process(
                &store,
                handle,
                json!({
                    "sort":{"field":"amount","order":"desc"}, "limit":2
                }),
            )
            .await,
        );
        assert_eq!(sorted["rows"], json!([rows[9999], rows[9998]]));
        assert_eq!(sorted["total_rows"], 10000);
        let sum = processed(
            process(
                &store,
                handle,
                json!({
                    "aggregate":{"op":"sum","field":"amount"}
                }),
            )
            .await,
        );
        assert_eq!(sum["rows"][0]["value"], 49_995_000);
        assert_eq!(sum["truncated"], false);
        assert!(
            read_stored_result(&store, Some(handle), None, None, |_| true)["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("items[10000]")
        );
    }

    #[tokio::test]
    async fn process_checks_ownership_session_expiry_and_fifo_for_every_mode() {
        let first = ResultStore::new(1000);
        let second = ResultStore::new(1000);
        let handle = first.store(r#"[{"n":12345}]"#.into(), "fake".into());
        let other = second.store(r#"[{"n":54321}]"#.into(), "fake".into());
        assert_ne!(handle, other);
        let spec = json!({"aggregate":{"op":"count"}});
        let args = json!({"handle":handle,"process":spec});
        let denied = first.process(args.as_object().unwrap(), |_| false).await;
        assert_eq!(denied["isError"], true);
        assert!(extract_text(&denied).contains("Unknown result handle"));
        let calls = std::cell::Cell::new(0);
        let revoked = first
            .process(args.as_object().unwrap(), |_| {
                calls.set(calls.get() + 1);
                calls.get() == 1
            })
            .await;
        assert_eq!(revoked, denied);
        for store in [&second, &first] {
            if std::ptr::eq(store, &first) {
                let mut stored = store.stored.lock().unwrap();
                Arc::get_mut(stored.front_mut().unwrap()).unwrap().created -= RESULT_TTL;
            }
            assert_eq!(process(store, &handle, spec.clone()).await, denied);
            assert_eq!(
                read_stored_result(store, Some(&handle), None, None, |_| true),
                denied
            );
            assert_eq!(
                search_stored_result(store, Some(&handle), Some("n"), None, None, |_| true),
                denied
            );
        }
        for _ in 0..STORED_RESULT_LIMIT {
            second.store("[]".into(), "fake".into());
        }
        assert_eq!(process(&second, &other, spec).await, denied);
    }

    #[tokio::test]
    async fn process_refuses_incomplete_or_transformed_sources() {
        let store = ResultStore::new(3);
        let spec = json!({"aggregate":{"op":"count"}});
        let split =
            json!({"content":[text_block(r#"[{"n":1}]"#.into()),text_block("more".into())]});
        let cut = shape_batch_result(split, &ShapingOptions::default(), "fake", &store);
        let handle = note_handle(&cut.notes, 3);
        assert_eq!(process(&store, handle, spec.clone()).await["isError"], true);
        for opts in [
            ShapingOptions {
                fields: Some(vec!["n".into()]),
                ..Default::default()
            },
            ShapingOptions {
                max_rows: Some(1),
                ..Default::default()
            },
        ] {
            let raw = r#"[{"n":1,"hidden":"private"},{"n":2}]"#;
            let cut = shape_batch_result(text_result(raw, false), &opts, "fake", &store);
            let handle = note_handle(&cut.notes, 3);
            let error = process(&store, handle, spec.clone()).await;
            assert_eq!(error["isError"], true);
            assert!(!extract_text(&error).contains("private"));
        }
        for raw in [
            r#"[{"n":1},{"n":2}"#,
            r#"[{"n":1,"n":2}]"#,
            r#"[{"n":3.0}]"#,
            r#"[{"n":1e6}]"#,
            r#"[{"n":9007199254740993}]"#,
            r#"not JSON"#,
        ] {
            let cut = shape_batch_result(
                text_result(raw, false),
                &ShapingOptions::default(),
                "fake",
                &store,
            );
            let handle = note_handle(&cut.notes, 3);
            assert_eq!(
                process(&store, handle, spec.clone()).await["isError"],
                true,
                "{raw}"
            );
        }
    }

    #[tokio::test]
    async fn process_exact_signed_aggregates_rational_order_and_stable_sort() {
        let store = ResultStore::new(1000);
        let handle = store.store(
            r#"[{"g":"a","n":-5},{"g":"b","n":-4},{"g":"a","n":-4},{"g":"a","n":-1}]"#.into(),
            "fake".into(),
        );
        for (op, expected) in [("sum", -14), ("min", -5), ("max", -1)] {
            let output = processed(
                process(&store, &handle, json!({"aggregate":{"op":op,"field":"n"}})).await,
            );
            assert_eq!(
                output["rows"],
                json!([{"group":null,"count":4,"value":expected}])
            );
        }
        let output = processed(
            process(
                &store,
                &handle,
                json!({
                    "group_by":"g","aggregate":{"op":"avg","field":"n"},
                    "sort":{"field":"value","order":"asc"}
                }),
            )
            .await,
        );
        assert_eq!(
            output["rows"],
            json!([
                {"group":"b","count":1,"value":{"numerator":-4,"denominator":1}},
                {"group":"a","count":3,"value":{"numerator":-10,"denominator":3}}
            ])
        );
        let output = processed(
            process(
                &store,
                &handle,
                json!({
                    "filter":{"field":"n","op":"gte","value":-4},
                    "sort":{"field":"n","order":"asc"}
                }),
            )
            .await,
        );
        assert_eq!(
            output["rows"],
            json!([{"g":"b","n":-4},{"g":"a","n":-4},{"g":"a","n":-1}])
        );
        let empty = processed(
            process(
                &store,
                &handle,
                json!({
                    "filter":{"field":"n","op":"gt","value":10},
                    "aggregate":{"op":"avg","field":"n"}
                }),
            )
            .await,
        );
        assert_eq!(
            empty["rows"],
            json!([{"group":null,"count":0,"value":null}])
        );
    }

    #[tokio::test]
    async fn process_rejects_invalid_requests_and_unsupported_rows_even_if_filtered_out() {
        let store = ResultStore::new(1000);
        let handle = store.store(r#"[{"n":1}]"#.into(), "fake".into());
        for spec in [
            json!({}),
            json!(null),
            json!({"group_by":null}),
            json!({"group_by":"missing"}),
            json!({"group_by":"n","limit":101}),
            json!({"group_by":"n","limit":0}),
            json!({"group_by":"n","extra":true}),
            json!({"sort":["n","asc"]}),
            json!({"sort":{"field":"n","order":"unknown"}}),
            json!({"aggregate":{"op":"count","field":"n"}}),
            json!({"aggregate":{"op":"min"}}),
            json!({"aggregate":{"op":"median","field":"n"}}),
            json!({"filter":{"field":"n","op":"eq","value":"1"}}),
            json!({"filter":{"field":"n","op":"eq","value":1.1}}),
            json!({"filter":{"field":"n","op":"eq","value":null}}),
        ] {
            assert_eq!(
                process(&store, &handle, spec.clone()).await["isError"],
                true,
                "{spec}"
            );
        }
        let conflicting = json!({"handle":handle,"query":"word","process":{"group_by":"n"}});
        assert_eq!(
            store
                .process(conflicting.as_object().unwrap(), |_| true)
                .await["isError"],
            true
        );
        for raw in [
            r#"{"rows":[{"n":1}],"more":true}"#,
            r#"{"a":[],"b":[]}"#,
            r#"{"rows":{"rows":[]}}"#,
            r#"[{"n":1},2]"#,
            r#"[{"n":1},{}]"#,
            r#"[{"n":1},{"n":null}]"#,
            r#"[{"n":1},{"n":"2"}]"#,
            r#"[{"n":1},{"n":2,"nested":[]}]"#,
            r#"[{"n":1},{"n":2,"nested":{}}]"#,
            r#"[{"n":1},{"n":2}] trailing"#,
        ] {
            let handle = store.store(raw.into(), "fake".into());
            let response = process(
                &store,
                &handle,
                json!({
                    "filter":{"field":"n","op":"eq","value":1},
                    "aggregate":{"op":"sum","field":"n"}
                }),
            )
            .await;
            assert_eq!(response["isError"], true, "{raw}: {response}");
        }
    }

    #[tokio::test]
    async fn process_rejects_excess_input_output_groups_and_numeric_overflow() {
        let store = ResultStore::new(1000);
        let count = json!({"aggregate":{"op":"count"}});
        let many: Vec<_> = (0..1001).map(|n| json!({"n":n})).collect();
        let wide: serde_json::Map<_, _> = (0..65).map(|n| (n.to_string(), json!(n))).collect();
        for (raw, spec, expected) in [
            (" ".repeat(process::MAX_BYTES + 1), count.clone(), "4 MiB"),
            (
                json!(vec![json!({}); 10_001]).to_string(),
                count.clone(),
                "10000",
            ),
            (json!([wide]).to_string(), count, "64 columns"),
            (
                json!(many).to_string(),
                json!({"group_by":"n","limit":1}),
                "1000 groups",
            ),
            (
                json!(many).to_string(),
                json!({"sort":{"field":"n","order":"asc"}}),
                "100 output",
            ),
            (
                json!([{"n":"a".repeat(60_000)}]).to_string(),
                json!({"group_by":"n"}),
                "60000 bytes",
            ),
            (
                json!(vec![json!({"n":999_999_999_999_999_i64}); 10]).to_string(),
                json!({"aggregate":{"op":"sum","field":"n"}}),
                "exact JSON integer",
            ),
        ] {
            let handle = store.store(raw, "fake".into());
            let error = process(&store, &handle, spec).await;
            assert_eq!(error["isError"], true);
            assert!(extract_text(&error).contains(expected), "{error}");
        }
    }

    fn shape_one(
        text: &str,
        shaping: ShapingOptions,
        store: &mut ResultStore,
    ) -> (String, Vec<String>) {
        let mut notes = Vec::new();
        let shaped = shape_text(text, &shaping, &mut notes, "fake", store, true);
        (shaped.text, notes)
    }

    #[test]
    fn json_pruning_unsafe_numbers_proto_and_no_rows_match_test_offline() {
        let mut store = ResultStore::new(DEFAULT_RESULT_MAX_CHARS);

        // Unsafe 21-digit float stays untouched.
        let unsafe_float = r#"{"amount":1234.12345678901234567,"note":null}"#;
        let (out, notes) = shape_one(unsafe_float, ShapingOptions::default(), &mut store);
        assert_eq!(out, unsafe_float);
        assert!(notes.is_empty());

        // `__proto__` is regular data, null fields pruned, insertion order preserved.
        let proto = r#"{"__proto__":{"x":1},"b":2,"c":null}"#;
        let (out, _) = shape_one(proto, ShapingOptions::default(), &mut store);
        assert_eq!(out, r#"{"__proto__":{"x":1},"b":2}"#);

        // `fields` on object without rows array adds note.
        let (out, notes) = shape_one(
            r#"{"id":1,"name":"alpha"}"#,
            ShapingOptions {
                fields: Some(vec!["id".to_string()]),
                ..Default::default()
            },
            &mut store,
        );
        assert_eq!(out, r#"{"id":1,"name":"alpha"}"#);
        assert!(notes
            .iter()
            .any(|n| n.contains("fields and max_rows ignored")));
    }

    #[test]
    fn csv_and_toon_formatting_match_test_offline() {
        let mut store = ResultStore::new(DEFAULT_RESULT_MAX_CHARS);

        let people = r#"[{"id":1,"name":"Ann, Lee","tags":["a","b"]},{"id":2,"name":"Bob \"B\"","city":"Paris"}]"#;
        let (csv, _) = shape_one(
            people,
            ShapingOptions {
                format: Some(OutputFormat::Csv),
                ..Default::default()
            },
            &mut store,
        );
        assert_eq!(
            csv,
            "id,name,tags,city\n1,\"Ann, Lee\",\"[\"\"a\"\",\"\"b\"\"]\",\n2,\"Bob \"\"B\"\"\",,Paris"
        );

        let wrapped = r#"{"total":2,"rows":[{"id":1},{"id":2}]}"#;
        let (csv, _) = shape_one(
            wrapped,
            ShapingOptions {
                format: Some(OutputFormat::Csv),
                fields: Some(vec!["id".to_string()]),
                ..Default::default()
            },
            &mut store,
        );
        assert_eq!(csv, "# total: 2\n# rows:\nid\n1\n2");

        let multiline = r#"{"note":"two\nlines","rows":[{"id":1}]}"#;
        let (csv, _) = shape_one(
            multiline,
            ShapingOptions {
                format: Some(OutputFormat::Csv),
                ..Default::default()
            },
            &mut store,
        );
        assert_eq!(csv, "# note: \"two\\nlines\"\n# rows:\nid\n1");

        let (toon, _) = shape_one(
            r#"{"rows":[{"id":1,"name":"alpha"},{"id":2,"name":"beta"},{"id":3,"name":"gamma"}],"tags":[]}"#,
            ShapingOptions {
                format: Some(OutputFormat::Toon),
                fields: Some(vec!["id".to_string(), "name".to_string()]),
                ..Default::default()
            },
            &mut store,
        );
        assert_eq!(
            toon,
            "rows[3]{id,name}:\n  1,alpha\n  2,beta\n  3,gamma\ntags: []"
        );

        // Unsafe 17-digit ID skips format csv with note.
        let big = r#"[{"id":12345678901234567},{"id":2}]"#;
        let (out, notes) = shape_one(
            big,
            ShapingOptions {
                format: Some(OutputFormat::Csv),
                ..Default::default()
            },
            &mut store,
        );
        assert_eq!(out, big);
        assert!(notes.iter().any(|n| n.contains("format csv not applied")));
    }

    #[test]
    fn terminal_noise_stripping_matches_test_offline() {
        let mut store = ResultStore::new(DEFAULT_RESULT_MAX_CHARS);
        let noisy = format!(
            "\x1b[32mPASS\x1b[0m suite one\ndownloading 10%\rdownloading 55%\rdownloading 100%\n{}\ndone",
            ["warning: deprecated call"; 7].join("\n")
        );
        let (quiet, notes) = shape_one(&noisy, ShapingOptions::default(), &mut store);
        assert_eq!(
            quiet,
            "PASS suite one\ndownloading 100%\nwarning: deprecated call\n[McpHub: the line above came 7 times in a row]\ndone"
        );
        assert!(notes.iter().any(|n| n.contains("Terminal noise removed")));

        for plain in [
            "one\ntwo\n\n\nthree",
            "if (a) {\n}\n}\n}\n}\nend",
            "line one\r\nline two\r\n",
            "a,b\n1,2",
            "0\n0\n0\n0\n0\n0",
            "---\n---\n---\n---\n---",
            "x\r\r\ny",
        ] {
            let (same, notes) = shape_one(plain, ShapingOptions::default(), &mut store);
            assert_eq!(same, plain, "plain={plain:?}");
            assert!(notes.is_empty(), "notes={notes:?}");
        }
    }

    #[test]
    fn emoji_cut_read_result_and_search_result_match_test_offline() {
        let mut store = ResultStore::new(DEFAULT_RESULT_MAX_CHARS);
        let emoji_text = format!("{}{}{}", "a".repeat(999), "😀", "b".repeat(10));
        let (head, notes) = shape_one(
            &emoji_text,
            ShapingOptions {
                max_chars: Some(1000),
                ..Default::default()
            },
            &mut store,
        );
        assert_eq!(head, "a".repeat(999));
        let handle = note_handle(&notes, 999);

        let one = read_stored_result(&store, Some(handle), Some(999), Some(1), |_| true);
        assert_eq!(one["content"][0]["text"], json!("😀"));
        assert!(one["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("Next offset: 1001."));

        let inside = read_stored_result(&store, Some(handle), Some(1000), None, |_| true);
        assert_eq!(inside["isError"], json!(true));
        assert!(inside["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("inside a character"));

        // Expanding lowercase ('İ') + surrogate pairs ('😀') + context search.
        let tricky = format!(
            "{} {}needle {}",
            "İ".repeat(40),
            "😀".repeat(60),
            "z".repeat(1200)
        );
        let (_, notes) = shape_one(
            &tricky,
            ShapingOptions {
                max_chars: Some(1000),
                ..Default::default()
            },
            &mut store,
        );
        let handle = note_handle(&notes, 1000);
        let found =
            search_stored_result(&store, Some(handle), Some("NEEDLE"), Some(21), None, |_| {
                true
            });
        let first = found["content"][0]["text"].as_str().unwrap();
        assert!(first.contains("needle"));
        let from: usize = first
            .strip_prefix("[chars ")
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let reread =
            read_stored_result(&store, Some(handle), Some(from as i64), Some(60), |_| true);
        assert_ne!(reread["isError"], json!(true));
        assert!(reread["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("needle"));

        // Rare term not hidden by 9000 occurrences of common word.
        let log = format!("{}one error at the end\n", "the quick line\n".repeat(9000));
        let (_, notes) = shape_one(
            &log,
            ShapingOptions {
                max_chars: Some(1000),
                ..Default::default()
            },
            &mut store,
        );
        let rare = search_stored_result(
            &store,
            Some(note_handle(&notes, 1000)),
            Some("the error"),
            Some(2000),
            Some(50),
            |_| true,
        );
        let blocks = rare["content"].as_array().unwrap();
        assert!(blocks
            .iter()
            .any(|b| b["text"].as_str().unwrap().contains("one error at the end")));
        let summary = blocks.last().unwrap()["text"].as_str().unwrap();
        assert!(!summary.contains("Never found"));
        assert!(summary.contains("5001+ matches"));

        // OutputFormat::parse + with_structured_text + shape_child_result (raw & structured).
        assert_eq!(OutputFormat::parse("json"), Some(OutputFormat::Json));
        assert_eq!(OutputFormat::parse("toon"), Some(OutputFormat::Toon));
        assert_eq!(OutputFormat::parse("csv"), Some(OutputFormat::Csv));
        assert_eq!(OutputFormat::parse("xml"), None);

        let with_sc = with_structured_text(json!({
            "content": [],
            "structuredContent": { "id": 1, "empty": null }
        }));
        let shaped = shape_batch_result(with_sc, &ShapingOptions::default(), "fake", &store);
        assert_eq!(shaped.batch_value, json!({ "id": 1 }));
        assert!(shaped.notes.is_empty());

        let raw_kept = shape_child_result(
            json!({ "content": [{ "type": "text", "text": "{\"a\":null}" }] }),
            &ShapingOptions {
                raw: true,
                ..Default::default()
            },
            "fake",
            &store,
        );
        assert_eq!(raw_kept["content"][0]["text"], json!("{\"a\":null}"));
    }

    #[test]
    fn single_and_batch_keep_distinct_content_and_notes() {
        let store = ResultStore::new(DEFAULT_RESULT_MAX_CHARS);
        let source = json!({
            "_meta":{"mcphub":{"status":"ok"}},
            "structuredContent":{"unchanged":true},
            "content":[
                {"type":"image","data":"x".repeat(100_000),"mimeType":"image/png"},
                {"type":"text","text":"[{\"id\":1,\"empty\":null},{\"id\":2}]","annotations":{"priority":0.5}},
                {"type":"text","text":"tail"}
            ]
        });
        let opts = ShapingOptions {
            max_rows: Some(1),
            ..Default::default()
        };
        let mut expected = source.clone();
        expected["content"][1]["text"] = json!("[{\"id\":1}]");
        expected["content"].as_array_mut().unwrap().push(json!({
            "type":"text","text":"[McpHub] result: kept 1 of 2 rows (max_rows)."
        }));
        let batch = shape_batch_result(with_structured_text(source.clone()), &opts, "fake", &store);
        assert_eq!(batch.batch_value, json!("[{\"id\":1}]\ntail"));
        assert_eq!(batch.notes, ["result: kept 1 of 2 rows (max_rows)."]);
        let image_ptr = source["content"][0]["data"].as_str().unwrap().as_ptr();
        let shaped = shape_child_result(source, &opts, "fake", &store);
        assert_eq!(shaped, expected);
        assert_eq!(
            shaped["content"][0]["data"].as_str().unwrap().as_ptr(),
            image_ptr
        );
    }

    #[test]
    fn batch_preserves_raw_errors_unsafe_json_and_cut_handles() {
        let store = ResultStore::new(6);
        for is_error in [true, false] {
            let opts = ShapingOptions {
                raw: !is_error,
                ..Default::default()
            };
            let input = json!({"isError":is_error,"content":[
                {"type":"text","text":"{\"key\":null}"},{"type":"text"},{"type":"text","text":"end"}
            ]});
            assert_eq!(
                shape_child_result(input.clone(), &opts, "fake", &store),
                input
            );
            let batch = shape_batch_result(input, &opts, "fake", &store);
            assert_eq!(batch.batch_value, json!("{\"key\":null}\nend"));
            assert!(batch.notes.is_empty());
        }
        let opts = ShapingOptions::default();
        let full = r#"{"a":"😀123"}"#;
        let cut = shape_batch_result(text_result(full, false), &opts, "fake", &store);
        assert_eq!(cut.batch_value, json!("{\"a\":\""));
        let handle = note_handle(&cut.notes, 6);
        assert_eq!(
            read_stored_result(&store, Some(handle), Some(6), Some(20), |s| s == "fake")["content"]
                [0]["text"],
            json!("😀123\"}")
        );
        let denied = read_stored_result(&store, Some(handle), None, None, |_| false);
        assert_eq!(denied["isError"], true);
        assert!(!extract_text(&denied).contains("123"));
        let unsafe_json = "[12345678901234567]";
        let store = ResultStore::new(DEFAULT_RESULT_MAX_CHARS);
        let batch = shape_batch_result(text_result(unsafe_json, false), &opts, "fake", &store);
        assert_eq!(batch.batch_value, json!(unsafe_json));
    }

    #[test]
    fn auto_toon_formats_large_homogeneous_tables_only() {
        let store = ResultStore::new(DEFAULT_RESULT_MAX_CHARS);
        let rows: Vec<Value> = (0..120)
            .map(|i| {
                json!({
                    "id": i,
                    "status": "active",
                    "owner": "alice",
                    "email": format!("user{i}@example.com")
                })
            })
            .collect();
        let large = json!({ "items": rows }).to_string();
        assert!(large.len() >= AUTO_TOON_MIN_CHARS);

        // Default format (None) auto-formats homogeneous large tables as TOON.
        let mut notes = Vec::new();
        let auto = shape_text(
            &large,
            &ShapingOptions::default(),
            &mut notes,
            "fake",
            &store,
            true,
        );
        assert!(
            auto.text.starts_with("items[120]{email,id,owner,status}:"),
            "unexpected TOON header: {}",
            &auto.text[..auto.text.len().min(80)]
        );
        assert!(auto.text.len() < large.len());
        assert!(notes.iter().any(|n| n.contains("Formatted as TOON")));

        // Explicit format: "json" preserves JSON verbatim.
        let mut notes_json = Vec::new();
        let explicit = shape_text(
            &large,
            &ShapingOptions {
                format: Some(OutputFormat::Json),
                ..Default::default()
            },
            &mut notes_json,
            "fake",
            &store,
            true,
        );
        assert_eq!(explicit.text, large);
        assert!(!notes_json.iter().any(|n| n.contains("Formatted as TOON")));

        // Small tables (< 4 KB) stay JSON.
        let small =
            json!({ "items": (0..6).map(|i| json!({"id": i, "name": "a"})).collect::<Vec<_>>() })
                .to_string();
        let mut notes_small = Vec::new();
        let kept = shape_text(
            &small,
            &ShapingOptions::default(),
            &mut notes_small,
            "fake",
            &store,
            true,
        );
        assert_eq!(kept.text, small);
        assert!(notes_small.is_empty());

        // Nested / non-flat objects stay JSON.
        let nested = json!({
            "items": (0..100).map(|i| json!({"id": i, "meta": {"a": 1, "b": 2}, "label": "x".repeat(30)})).collect::<Vec<_>>()
        })
        .to_string();
        let mut notes_nested = Vec::new();
        let kept_nested = shape_text(
            &nested,
            &ShapingOptions::default(),
            &mut notes_nested,
            "fake",
            &store,
            true,
        );
        assert_eq!(kept_nested.text, nested);
    }
}
