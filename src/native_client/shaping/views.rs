//! Optional views over client-local handles. Never contact a server or replace a stored value.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{process, text_result, truncate_utf16, utf16_len, ResultStore, StoredEntry};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Focus {
    handles: Vec<String>,
    query: String,
    max_chars: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Diff {
    before: String,
    after: String,
    max_chars: Option<usize>,
}

type Reply = Result<Value, Value>;

fn error(message: &str) -> Value {
    text_result(message, true)
}

fn budget(requested: Option<usize>, default: usize) -> Result<usize, Value> {
    let count = requested.unwrap_or(default);
    (1000..=60000)
        .contains(&count)
        .then_some(count)
        .ok_or_else(|| error("max_chars must be an integer from 1000 to 60000."))
}

impl ResultStore {
    pub async fn view(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        allows: impl Fn(&str) -> bool,
    ) -> Value {
        let work = self.prepare_view(tool, args, allows);
        let work = match work {
            Ok(work) => work,
            Err(reason) => return reason,
        };
        match tokio::task::spawn_blocking(move || work.render()).await {
            Ok(Ok(reply)) => text_result(reply.to_string(), false),
            Ok(Err(reason)) => reason,
            Err(_) => error("Could not compute the view. Original handles are unchanged."),
        }
    }

    fn prepare_view(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        allows: impl Fn(&str) -> bool,
    ) -> Result<View, Value> {
        let args = Value::Object(args.clone());
        let view = if tool == "focus_result" {
            let focus: Focus = serde_json::from_value(args)
                .map_err(|_| error("Expected handles, query and optional max_chars."))?;
            if !(1..=8).contains(&focus.handles.len())
                || focus.handles.iter().collect::<HashSet<_>>().len() != focus.handles.len()
            {
                return Err(error("Provide 1 to 8 distinct handles."));
            }
            if focus.query.trim().is_empty() || focus.query.chars().count() > 256 {
                return Err(error("Provide 1 to 256 characters of search text."));
            }
            let mut seen = HashSet::new();
            let words: Vec<String> = focus
                .query
                .split_whitespace()
                .filter(|w| seen.insert(w.to_lowercase()))
                .map(str::to_owned)
                .collect();
            if words.len() > 16 {
                return Err(error("Use at most 16 distinct words."));
            }
            let limit = budget(focus.max_chars, (2000 + 1000 * words.len()).min(10000))?;
            let entries = focus
                .handles
                .iter()
                .map(|h| self.authorized(Some(h), &allows))
                .collect::<Result<Vec<_>, _>>()?;
            View::Focus {
                entries,
                words,
                limit,
            }
        } else {
            let diff: Diff = serde_json::from_value(args)
                .map_err(|_| error("Expected before, after and optional max_chars."))?;
            let before = self.authorized(Some(&diff.before), &allows)?;
            let after = self.authorized(Some(&diff.after), &allows)?;
            if before.server != after.server {
                return Err(error("Compare results from the same server."));
            }
            View::Diff {
                before,
                after,
                limit: budget(diff.max_chars, 8000)?,
            }
        };
        Ok(view)
    }
}

enum View {
    Focus {
        entries: Vec<Arc<StoredEntry>>,
        words: Vec<String>,
        limit: usize,
    },
    Diff {
        before: Arc<StoredEntry>,
        after: Arc<StoredEntry>,
        limit: usize,
    },
}

impl View {
    fn render(&self) -> Reply {
        let entries: &[Arc<StoredEntry>] = match self {
            Self::Focus { entries, .. } => entries,
            Self::Diff { before, after, .. } => &[before.clone(), after.clone()],
        };
        if entries.iter().map(|e| e.text.len()).sum::<usize>() > process::MAX_BYTES
            || entries
                .iter()
                .map(|e| e.text.split_inclusive('\n').count())
                .sum::<usize>()
                > 50_000
        {
            return Err(error("View exceeds 4 MiB or 50000 lines. Use read_result or search_result on each handle."));
        }
        match self {
            Self::Focus { words, limit, .. } => focus(entries, words, *limit),
            Self::Diff {
                before,
                after,
                limit,
            } => Ok(diff(before, after, *limit)),
        }
    }
}

#[derive(Clone, Copy)]
struct Line<'a> {
    text: &'a str,
    offset: usize,
    handle: &'a str,
}

fn lines(entry: &StoredEntry) -> impl Iterator<Item = Line<'_>> {
    entry.text.split_inclusive('\n').scan(0, |offset, text| {
        let line = Line {
            text,
            offset: *offset,
            handle: &entry.handle,
        };
        *offset += utf16_len(text);
        Some(line)
    })
}

// UTF-16 offsets reopen the exact passage, even when case folding or emoji change lengths.
fn excerpt(line: Line<'_>, at: usize, width: usize) -> Value {
    let start = line.text[..at]
        .char_indices()
        .rev()
        .nth(width / 6)
        .map_or(0, |(index, _)| index);
    let slice = truncate_utf16(&line.text[start..], width);
    json!({"handle":line.handle,"offset":line.offset+utf16_len(&line.text[..start]),
        "text":slice.text,"partial":start>0 || slice.text.len()<line.text.len()})
}

struct Passage<'a> {
    line: Line<'a>,
    score: usize,
    at: usize,
    occurrences: usize,
}

fn focus(entries: &[Arc<StoredEntry>], words: &[String], limit: usize) -> Reply {
    let terms = words
        .iter()
        .map(|word| {
            RegexBuilder::new(&regex::escape(word))
                .case_insensitive(true)
                .build()
        })
        .collect::<Result<Vec<Regex>, _>>()
        .map_err(|_| error("Could not match query."))?;
    let mut ranked: Vec<Passage<'_>> = Vec::new();
    let mut positions = HashMap::<&str, usize>::new();
    for line in entries.iter().flat_map(|entry| lines(entry)) {
        let text = line.text.strip_suffix('\n').unwrap_or(line.text);
        if let Some(&index) = positions.get(text) {
            ranked[index].occurrences += 1;
            continue;
        }
        let mut score = 0;
        let mut at = usize::MAX;
        for term in &terms {
            if let Some(found) = term.find(text) {
                at = at.min(found.start());
                score += 1;
            }
        }
        if score > 0 {
            positions.insert(text, ranked.len());
            ranked.push(Passage {
                line: Line { text, ..line },
                score,
                at,
                occurrences: 1,
            });
        }
    }
    ranked.sort_by_key(|passage| std::cmp::Reverse(passage.score));
    let occurrences: usize = ranked.iter().map(|p| p.occurrences).sum();
    let mut shown = Vec::new();
    let mut remaining = limit - 256;
    for passage in &ranked {
        if remaining < 160 {
            break;
        }
        let mut width = remaining.min(1200);
        loop {
            let mut item = excerpt(passage.line, passage.at, width);
            item["matched_terms"] = json!(passage.score);
            item["occurrences"] = json!(passage.occurrences);
            let cost = utf16_len(&item.to_string()) + 1;
            if cost <= remaining {
                remaining -= cost;
                shown.push(item);
                break;
            }
            if width <= 64 {
                break;
            }
            width /= 2;
        }
    }
    Ok(
        json!({"passages":shown,"unique":ranked.len(),"occurrences":occurrences,
        "omitted":ranked.len()-shown.len(),"source":"Stored text. Use read_result with the original handle and offset."}),
    )
}

// Compare exact lines including their terminators. Consume duplicates one at a time.
fn unmatched<'a>(from: &'a StoredEntry, other: &StoredEntry) -> Vec<Line<'a>> {
    let mut counts = HashMap::new();
    for line in lines(other) {
        *counts.entry(line.text).or_insert(0usize) += 1;
    }
    lines(from)
        .filter(|line| match counts.get_mut(line.text) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .collect()
}

fn diff(before: &StoredEntry, after: &StoredEntry, limit: usize) -> Value {
    let removed = unmatched(before, after);
    let added = unmatched(after, before);
    let side = |changes: &[Line<'_>], opposite: &[Line<'_>]| {
        let mut room = (limit - 256) / if opposite.is_empty() { 1 } else { 2 };
        let mut shown = Vec::new();
        for (index, line) in changes.iter().enumerate() {
            if room < 128 {
                break;
            }
            let at = opposite.get(index).map_or(0, |other| {
                line.text
                    .chars()
                    .zip(other.text.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(ch, _)| ch.len_utf8())
                    .sum()
            });
            let mut width = room.min(1200);
            loop {
                let item = excerpt(*line, at, width);
                let cost = utf16_len(&item.to_string()) + 1;
                if cost <= room {
                    room -= cost;
                    shown.push(item);
                    break;
                }
                if width <= 32 {
                    break;
                }
                width /= 2;
            }
        }
        shown
    };
    json!({"identical":before.text==after.text,
        "reordered_only":before.text!=after.text && added.is_empty() && removed.is_empty(),
        "added_count":added.len(),"removed_count":removed.len(),
        "added":side(&added,&removed),"removed":side(&removed,&added),
        "source":"Stored lines. Compare counts to array sizes. Use read_result for full text."})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_client::shaping::{extract_text, read_stored_result};

    async fn run(store: &ResultStore, name: &str, args: Value) -> Value {
        let reply = store.view(name, args.as_object().unwrap(), |_| true).await;
        assert_ne!(reply["isError"], true, "{reply}");
        serde_json::from_str(&extract_text(&reply)).unwrap()
    }

    #[tokio::test]
    async fn distinct_coverage_ranks_first_and_reopens_original_unicode_text() {
        let store = ResultStore::new(super::super::DEFAULT_RESULT_MAX_CHARS);
        let data = "🍎\niPhone iPhone\npiloter iPhone réel\n";
        let a = store.store(data.into(), "MemoryPilot".into());
        let b = store.store("piloter iPhone réel".into(), "deepcrawl".into());
        let reply = run(
            &store,
            "focus_result",
            json!({"handles":[a,b],"query":"réel RÉEL iphone"}),
        )
        .await;
        let hit = &reply["passages"][0];
        assert_eq!(hit["occurrences"], 2);
        assert_eq!(hit["matched_terms"], 2);
        assert_eq!(hit["offset"], 17);
        assert_eq!(reply["unique"], 2);
        assert_eq!(reply["occurrences"], 3);
        let full = read_stored_result(&store, Some(&a), hit["offset"].as_i64(), None, |_| true);
        assert_eq!(full["content"][0]["text"], "piloter iPhone réel\n");
        assert_eq!(store.authorized(Some(&a), |_| true).unwrap().text, data);
        let none = run(
            &store,
            "focus_result",
            json!({"handles":[b],"query":"unknown"}),
        )
        .await;
        assert_eq!(none["unique"], 0);
    }

    #[tokio::test]
    async fn views_reject_hidden_evicted_or_invalid_handles_without_partial_results() {
        let store = ResultStore::new(super::super::DEFAULT_RESULT_MAX_CHARS);
        let a = store.store("one".into(), "public".into());
        let b = store.store("two".into(), "private".into());
        for (tool, args) in [
            ("focus_result", json!({"handles":[a,b],"query":"one"})),
            ("focus_result", json!({"handles":[a,a],"query":"one"})),
            ("focus_result", json!({"handles":[a],"query":" "})),
            (
                "focus_result",
                json!({"handles":[a],"query":"one","max_chars":999}),
            ),
            (
                "focus_result",
                json!({"handles":[a],"query":"one","raw":true}),
            ),
            ("diff_result", json!({"before":b,"after":a})),
            ("diff_result", json!({"before":a,"after":"missing"})),
        ] {
            let response = store
                .view(tool, args.as_object().unwrap(), |server| server == "public")
                .await;
            assert_eq!(response["isError"], true);
            assert!(!extract_text(&response).contains("two"));
        }
        let cross = json!({"before":a,"after":b});
        assert_eq!(
            store
                .view("diff_result", cross.as_object().unwrap(), |_| true)
                .await["isError"],
            true
        );
        store.stored.lock().unwrap().clear();
        let expired = json!({"handles":[a],"query":"one"});
        assert_eq!(
            store
                .view("focus_result", expired.as_object().unwrap(), |_| true)
                .await["isError"],
            true
        );
    }

    #[tokio::test]
    async fn differences_preserve_multiplicity_removals_and_order_only_changes() {
        let store = ResultStore::new(super::super::DEFAULT_RESULT_MAX_CHARS);
        let save = |text: &str| store.store(text.into(), "docs".into());
        let a = save("a\nb\nb\n");
        let b = save("b\na\nz\n");
        let c = save("b\nb\na\n");
        let reply = run(&store, "diff_result", json!({"before":a,"after":b})).await;
        assert_eq!(reply["removed"][0]["text"], "b\n");
        assert_eq!(reply["added"][0]["text"], "z\n");
        assert_eq!(reply["removed_count"], 1);
        assert_eq!(reply["added_count"], 1);
        let order = run(&store, "diff_result", json!({"before":a,"after":c})).await;
        assert_eq!(order["reordered_only"], true);
        let same = run(&store, "diff_result", json!({"before":a,"after":a})).await;
        assert_eq!(same["identical"], true);
        assert_eq!(same["reordered_only"], false);
    }

    #[tokio::test]
    async fn long_lines_center_changes_and_bound_serialized_views() {
        let store = ResultStore::new(super::super::DEFAULT_RESULT_MAX_CHARS);
        let long = "😀\t\"".repeat(9000);
        let a = store.store(
            format!("{long}needle\n{}", "needle\n".repeat(90)),
            "docs".into(),
        );
        let b = store.store(format!("{long}changed\n"), "docs".into());
        let diff = run(
            &store,
            "diff_result",
            json!({"before":a,"after":b,"max_chars":1000}),
        )
        .await;
        assert!(utf16_len(&diff.to_string()) <= 1000);
        assert!(diff["added"][0]["text"]
            .as_str()
            .unwrap()
            .contains("changed"));
        assert_eq!(diff["removed_count"], 91);
        let focus = run(
            &store,
            "focus_result",
            json!({"handles":[a],"query":"needle","max_chars":1000}),
        )
        .await;
        assert!(utf16_len(&focus.to_string()) <= 1000);
        assert!(focus["passages"][0]["text"]
            .as_str()
            .unwrap()
            .contains("needle"));
        assert_eq!(focus["passages"][0]["partial"], true);
    }
}
