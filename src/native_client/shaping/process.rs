//! Opt-in computation on one complete stored JSON block. No expressions, coercions
//! or partial scans: validate all input before filtering and limit only the output.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};

use super::{text_result, ProcessSource, ResultStore};

pub(super) const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_ROWS: usize = 10_000;
const MAX_COLUMNS: usize = 64;
const MAX_CELLS: usize = 200_000;
const MAX_GROUPS: usize = 1_000;
const MAX_OUTPUT: usize = 100;
const MAX_OUTPUT_BYTES: usize = 60_000;
const MAX_SAFE: i128 = (1 << 53) - 1;
const INVALID_INPUT: &str = "Expected a complete JSON array (optionally under one key) of flat objects with unique keys and safe integer, string, boolean or null values. Limits: 10000 rows, 64 columns, 200000 cells.";
const INVALID_REQUEST: &str = "Use only handle and process: {filter?: {field, op: eq|ne|lt|lte|gt|gte, value}, sort?: {field, order: asc|desc}, group_by?: field, aggregate?: {op: count|sum|min|max|avg, field?: name}, limit?: 1..100}. Only count omits field.";

impl ResultStore {
    pub async fn process(
        &self,
        args: &Map<String, Value>,
        owner_allows: impl Fn(&str) -> bool,
    ) -> Value {
        // Queue before retaining a handle or parsing. A cancelled caller must
        // not release its slot while the blocking worker is still running.
        static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let Ok(slot) = WORKERS.acquire().await else {
            return text_result("Result processing unavailable.", true);
        };
        let handle = args.get("handle").and_then(Value::as_str);
        let entry = match self.authorized(handle, &owner_allows) {
            Ok(entry) => entry,
            Err(error) => return error,
        };
        let Some(Value::Object(spec)) = args.get("process") else {
            return text_result(INVALID_REQUEST, true);
        };
        if args.len() != 2 || !bounded_request(spec) {
            return text_result(INVALID_REQUEST, true);
        }
        let Ok(request) = Request::deserialize(&args["process"]) else {
            return text_result(INVALID_REQUEST, true);
        };
        let computed = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let raw = match &entry.source {
                ProcessSource::StoredText => &entry.text[..],
                ProcessSource::Original(raw) => raw,
                ProcessSource::Unavailable(message) => return Err(*message),
            };
            request.execute(raw)
        })
        .await;
        // Eviction, expiry and ownership changes also apply during execution.
        if let Err(error) = self.authorized(handle, owner_allows) {
            return error;
        }
        match computed {
            Ok(Ok(output)) => text_result(output, false),
            Ok(Err(message)) => text_result(message, true),
            Err(_) => text_result("Result processing failed.", true),
        }
    }
}

// Bound the request before serde can buffer arbitrarily nested input or accept
// a positional tuple in place of a named operation.
fn bounded_request(spec: &Map<String, Value>) -> bool {
    spec.len() <= 5
        && spec.iter().all(|(key, value)| match key.as_str() {
            "filter" | "sort" | "aggregate" => value.as_object().is_some_and(|fields| {
                fields.len() <= 3
                    && fields.iter().all(|(name, field)| {
                        name.len() <= 16
                            && match field {
                                Value::String(text) => text.len() <= 1024,
                                Value::Number(_) | Value::Bool(_) => true,
                                _ => false,
                            }
                    })
            }),
            "group_by" => value.as_str().is_some_and(|name| name.len() <= 256),
            "limit" => value.is_u64(),
            _ => false,
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    filter: Option<Filter>,
    sort: Option<Sort>,
    group_by: Option<String>,
    aggregate: Option<Aggregate>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    field: String,
    op: Comparison,
    value: Cell,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Comparison {
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sort {
    field: String,
    order: Direction,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Direction {
    Asc,
    Desc,
}

impl Sort {
    fn apply(&self, order: Ordering) -> Ordering {
        match self.order {
            Direction::Asc => order,
            Direction::Desc => order.reverse(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Aggregate {
    Count {},
    Sum { field: String },
    Min { field: String },
    Max { field: String },
    Avg { field: String },
}

impl Aggregate {
    fn field(&self) -> Option<&str> {
        match self {
            Self::Count {} => None,
            Self::Sum { field }
            | Self::Min { field }
            | Self::Max { field }
            | Self::Avg { field } => Some(field),
        }
    }
}

#[derive(Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(untagged)]
enum Cell {
    Integer(i64),
    Text(String),
    Bool(bool),
    Null,
}

impl<'de> Deserialize<'de> for Cell {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Scalar;
        impl Visitor<'_> for Scalar {
            type Value = Cell;

            fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt.write_str("a scalar with no floating point conversion")
            }

            fn visit_i64<E: de::Error>(self, number: i64) -> Result<Cell, E> {
                if i128::from(number).abs() > MAX_SAFE {
                    return Err(E::custom(INVALID_INPUT));
                }
                Ok(Cell::Integer(number))
            }

            fn visit_u64<E: de::Error>(self, number: u64) -> Result<Cell, E> {
                self.visit_i64(i64::try_from(number).map_err(E::custom)?)
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Cell, E> {
                Ok(Cell::Bool(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Cell, E> {
                Ok(Cell::Text(value.to_owned()))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Cell, E> {
                Ok(Cell::Null)
            }
        }
        deserializer.deserialize_any(Scalar)
    }
}

type Row = BTreeMap<String, Cell>;

// Avoid serde_json::Value here: it silently keeps the last duplicate key.
struct FlatRow(Row);

impl<'de> Deserialize<'de> for FlatRow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RowVisitor;
        impl<'de> Visitor<'de> for RowVisitor {
            type Value = FlatRow;

            fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt.write_str("a flat object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FlatRow, A::Error> {
                let mut row = Row::new();
                while let Some(key) = map.next_key::<String>()? {
                    if row.len() == MAX_COLUMNS
                        || key.is_empty()
                        || key.len() > 256
                        || row.contains_key(&key)
                    {
                        return Err(de::Error::custom(INVALID_INPUT));
                    }
                    row.insert(key, map.next_value::<Cell>()?);
                }
                Ok(FlatRow(row))
            }
        }
        deserializer.deserialize_map(RowVisitor)
    }
}

struct Rows(Vec<Row>);
struct RowsVisitor;

impl<'de> Visitor<'de> for RowsVisitor {
    type Value = Rows;

    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("one array of rows")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Rows, A::Error> {
        let mut rows = Vec::new();
        let mut cells = 0;
        while let Some(FlatRow(row)) = seq.next_element()? {
            cells += row.len();
            if rows.len() == MAX_ROWS || cells > MAX_CELLS {
                return Err(de::Error::custom(INVALID_INPUT));
            }
            rows.push(row);
        }
        Ok(Rows(rows))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Rows, A::Error> {
        let Some((_, rows)) = map.next_entry::<String, Rows>()? else {
            return Err(de::Error::custom(INVALID_INPUT));
        };
        if map.next_key::<String>()?.is_some() {
            return Err(de::Error::custom(INVALID_INPUT));
        }
        Ok(rows)
    }
}

impl<'de> Deserialize<'de> for Rows {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(RowsVisitor)
    }
}

impl Request {
    fn execute(&self, raw: &str) -> Result<String, &'static str> {
        if raw.len() > MAX_BYTES {
            return Err("JSON processing is limited to 4 MiB.");
        }
        let summarized = self.group_by.is_some() || self.aggregate.is_some();
        if self
            .limit
            .is_some_and(|limit| !(1..=MAX_OUTPUT).contains(&limit))
            || (!summarized && self.filter.is_none() && self.sort.is_none())
        {
            return Err(INVALID_REQUEST);
        }
        let mut parser = serde_json::Deserializer::from_str(raw);
        let Rows(mut rows) = parser
            .deserialize_any(RowsVisitor)
            .map_err(|_| INVALID_INPUT)?;
        parser.end().map_err(|_| INVALID_INPUT)?;
        let input_rows = rows.len();
        // Check every referenced column, including rows the filter will exclude.
        let validate = |field: &str, expected: Option<&Cell>| {
            let first = rows
                .first()
                .and_then(|row| row.get(field))
                .ok_or("Unknown column or empty input.")?;
            let kind = expected.unwrap_or(first);
            if matches!(kind, Cell::Null)
                || rows.iter().any(|row| {
                    row.get(field).is_none_or(|cell| {
                        std::mem::discriminant(cell) != std::mem::discriminant(kind)
                    })
                })
            {
                return Err(
                    "Referenced columns must be present, non-null and of one matching type.",
                );
            }
            Ok(())
        };
        if let Some(field) = &self.group_by {
            validate(field, None)?;
        }
        if let Some(field) = self.aggregate.as_ref().and_then(Aggregate::field) {
            validate(field, Some(&Cell::Integer(0)))?;
        }
        if let Some(sort) = &self.sort {
            if !summarized {
                validate(&sort.field, None)?;
            } else if !(sort.field == "count"
                || sort.field == "value"
                || (sort.field == "group" && self.group_by.is_some()))
            {
                return Err("Sort summaries by group, count or value.");
            }
        }
        if let Some(filter) = &self.filter {
            validate(&filter.field, Some(&filter.value))?;
            rows.retain(|row| {
                let order = row[&filter.field].cmp(&filter.value);
                match filter.op {
                    Comparison::Eq => order.is_eq(),
                    Comparison::Ne => order.is_ne(),
                    Comparison::Lt => order.is_lt(),
                    Comparison::Lte => order.is_le(),
                    Comparison::Gt => order.is_gt(),
                    Comparison::Gte => order.is_ge(),
                }
            });
        }
        let matched_rows = rows.len();
        let (total_rows, output) = if summarized {
            self.summarize(&rows)?
        } else {
            if let Some(sort) = &self.sort {
                rows.sort_by(|left, right| sort.apply(left[&sort.field].cmp(&right[&sort.field])));
            }
            let total = rows.len();
            rows.truncate(self.output_limit(total)?);
            (total, json!(rows))
        };
        let output = json!({
            "input_rows": input_rows, "matched_rows": matched_rows, "total_rows": total_rows,
            "truncated": self.limit.is_some_and(|limit| limit < total_rows), "rows": output
        })
        .to_string();
        if output.len() > MAX_OUTPUT_BYTES {
            return Err("Output exceeds 60000 bytes. Narrow the filter or set a smaller limit.");
        }
        Ok(output)
    }

    fn output_limit(&self, total: usize) -> Result<usize, &'static str> {
        match self.limit {
            Some(limit) => Ok(limit),
            None if total <= MAX_OUTPUT => Ok(total),
            None => Err("Over 100 output rows. Set an explicit limit, filter or aggregate."),
        }
    }

    fn summarize(&self, rows: &[Row]) -> Result<(usize, Value), &'static str> {
        let aggregate = self.aggregate.as_ref().unwrap_or(&Aggregate::Count {});
        let mut groups = BTreeMap::new();
        if self.group_by.is_none() {
            groups.insert(None, (0usize, 0i128));
        }
        for row in rows {
            let key = self.group_by.as_ref().map(|field| &row[field]);
            let (count, value) = groups.entry(key).or_default();
            *count += 1;
            // 10^4 safe integers, even cross-multiplied for sorting averages,
            // fit in i128. Never convert via f64 or round a fractional mean.
            if let Some(field) = aggregate.field() {
                let Cell::Integer(number) = row[field] else {
                    return Err(INVALID_INPUT);
                };
                let number = i128::from(number);
                *value = match aggregate {
                    Aggregate::Min { .. } if *count > 1 => (*value).min(number),
                    Aggregate::Max { .. } if *count > 1 => (*value).max(number),
                    _ => *value + number,
                };
            } else {
                *value = *count as i128;
            }
            if groups.len() > MAX_GROUPS {
                return Err("More than 1000 groups.");
            }
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        if groups.iter().any(|(_, (_, value))| value.abs() > MAX_SAFE) {
            return Err("Aggregate exceeds the exact JSON integer range.");
        }
        if let Some(sort) = &self.sort {
            groups.sort_by(|(left, (lc, lv)), (right, (rc, rv))| {
                sort.apply(match sort.field.as_str() {
                    "group" => left.cmp(right),
                    "count" => lc.cmp(rc),
                    _ if matches!(aggregate, Aggregate::Avg { .. }) => {
                        (lv * *rc as i128).cmp(&(rv * *lc as i128))
                    }
                    _ => lv.cmp(rv),
                })
            });
        }
        let total = groups.len();
        groups.truncate(self.output_limit(total)?);
        let output = groups
            .into_iter()
            .map(|(group, (count, value))| {
                let value = match aggregate {
                    Aggregate::Count {} | Aggregate::Sum { .. } => json!(value),
                    _ if count == 0 => Value::Null,
                    Aggregate::Avg { .. } => json!({"numerator": value, "denominator": count}),
                    _ => json!(value),
                };
                json!({"group": group, "count": count, "value": value})
            })
            .collect();
        Ok((total, Value::Array(output)))
    }
}
