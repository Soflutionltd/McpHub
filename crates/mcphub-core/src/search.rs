//! In-memory BM25 discovery and direct lookups over the same catalog.
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::description_compressor;
use crate::protocol::ToolDef;
use crate::untrusted;

const K1: f64 = 1.2;
/// Share of the best relevance a tool must reach for its usage to count in its rank.
const USAGE_BAND: f64 = 0.5;
/// Share of the best relevance a server's tool must reach to count as tied with it.
const TIE_BAND: f64 = 0.9;
const B: f64 = 0.75;

#[derive(Debug, Clone)]
pub struct IndexedTool {
    pub name: String,          // prefixed: "server__tool"
    pub original_name: String, // just "tool"
    pub server_name: String,
    pub description: String,
    pub tool_def: ToolDef,
    /// True when the tool's output is likely to contain externally controlled content
    /// (e.g. raw SQL queries, web fetches). Set at index time by `untrusted::is_untrusted`.
    pub untrusted_output: bool,
}

/// A server that answers a query, through its best tool (`SearchEngine::server_hits`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ServerHit {
    pub server: String,
    pub tool: String,
    /// BM25 relevance of `tool`, usage left out.
    pub relevance: f64,
    /// Share of the query's words found in `tool`'s indexed text (name, description, the
    /// server's intent and search words), from 0 to 1.
    pub coverage: f64,
}

struct DocEntry {
    tool_idx: usize,
    lower_name: String,
    title: Vec<String>,
    tf: HashMap<String, f64>,
    length: f64,
}

#[derive(Default)]
struct ServerIndex {
    ordered: Vec<usize>,
    exact: HashMap<String, usize>,
    folded: HashMap<String, usize>,
}

#[derive(Default)]
pub struct SearchEngine {
    tools: Vec<IndexedTool>,
    servers: HashMap<String, ServerIndex>,
    // None means the normalized name is ambiguous across servers.
    owners: HashMap<String, Option<usize>>,
    terms_changed: bool,
    docs: Vec<DocEntry>,
    idf: HashMap<String, f64>,
    avg_doc_length: f64,
    /// Mots de recherche que la config ajoute à un outil (`searchAliases`), par serveur puis
    /// par outil : indexés avec son nom et sa description, jamais montrés.
    aliases: HashMap<String, HashMap<String, String>>,
    /// What each server is for, by server (`intent` in the config): indexed with every tool of
    /// that server, never shown, so a tool whose own name and description leave out what the
    /// server does ("A JPEG of the screen") is found by the task's words ("iOS simulator").
    intents: HashMap<String, String>,
}

impl SearchEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Remplace les mots de recherche de la config (serveur, puis outil). Ils comptent à la
    /// construction suivante de l'index.
    pub fn set_aliases(&mut self, aliases: HashMap<String, HashMap<String, String>>) {
        self.terms_changed |= self.aliases != aliases;
        self.aliases = aliases;
    }

    /// Replaces the servers' intents. They count from the next index build.
    pub fn set_intents(&mut self, intents: HashMap<String, String>) {
        self.terms_changed |= self.intents != intents;
        self.intents = intents;
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    /// Build the BM25 index from a list of tools.
    /// Typically <0.5ms for 200 tools in release mode.
    /// Compresses descriptions and tags untrusted tools at index time so callers always see
    /// the canonicalized form.
    pub fn build_index(&mut self, tools: Vec<IndexedTool>) {
        let start = Instant::now();
        self.index(tools);
        let elapsed = start.elapsed();
        eprintln!(
            "[McpHub][INFO] Search index built: {} tools in {:.2}ms",
            self.tools.len(),
            elapsed.as_secs_f64() * 1000.0
        );
    }

    fn index(&mut self, mut tools: Vec<IndexedTool>) {
        // Canonicalize: compress descriptions + tag untrusted tools.
        for t in tools.iter_mut() {
            t.description = description_compressor::compress(&t.description);
            t.tool_def.description = t.description.clone();
            t.untrusted_output = untrusted::is_untrusted(&t.original_name, &t.description);
        }

        // New schemas and annotations always replace the old ones, including
        // when nothing searchable changed. Never derive permissions from BM25.
        let previous = std::mem::replace(&mut self.tools, tools);
        let terms_changed = std::mem::take(&mut self.terms_changed);
        let same_text = |old: &IndexedTool, new: &IndexedTool| {
            old.name == new.name
                && old.original_name == new.original_name
                && old.server_name == new.server_name
                && old.description == new.description
        };
        if !terms_changed
            && previous.len() == self.tools.len()
            && previous
                .iter()
                .zip(&self.tools)
                .all(|(old, new)| same_text(old, new))
        {
            return;
        }
        let old_servers = std::mem::take(&mut self.servers);
        let mut old_docs: Vec<_> = std::mem::take(&mut self.docs)
            .into_iter()
            .map(Some)
            .collect();
        self.docs.reserve(self.tools.len());
        self.owners.clear();
        self.idf.clear();

        let mut df: HashMap<String, usize> = HashMap::new();
        let mut total_length: f64 = 0.0;

        // Phase 1: tokenize and compute term frequencies
        for (idx, tool) in self.tools.iter().enumerate() {
            let server = self.servers.entry(tool.server_name.clone()).or_default();
            server.ordered.push(idx);
            server
                .exact
                .entry(tool.original_name.clone())
                .or_insert(idx);
            server
                .folded
                .entry(tool.original_name.to_ascii_lowercase())
                .or_insert(idx);
            let normalized = normalize_identifier(&tool.original_name);
            if normalized.len() >= 3 {
                self.owners
                    .entry(normalized)
                    .and_modify(|owner| {
                        if owner
                            .is_some_and(|other| self.tools[other].server_name != tool.server_name)
                        {
                            *owner = None;
                        }
                    })
                    .or_insert(Some(idx));
            }
            // A list_changed notification usually affects just one server.
            // Reuse unchanged token maps, but recompute global IDF and lengths.
            if !terms_changed {
                if let Some(mut doc) = old_servers
                    .get(&tool.server_name)
                    .and_then(|s| s.exact.get(&tool.original_name))
                    .filter(|&&old| same_text(&previous[old], tool))
                    .and_then(|&old| old_docs[old].take())
                {
                    doc.tool_idx = idx;
                    for term in doc.tf.keys() {
                        *df.entry(term.clone()).or_default() += 1;
                    }
                    total_length += doc.length;
                    self.docs.push(doc);
                    continue;
                }
            }
            // Pas de minuscules ici : tokenize découpe le camelCase avant de les appliquer.
            let aliases = self
                .aliases
                .get(&tool.server_name)
                .and_then(|tools| tools.get(&tool.original_name))
                .map_or("", String::as_str);
            let intent = self
                .intents
                .get(&tool.server_name)
                .map_or("", String::as_str);
            let text = format!(
                "{} {} {} {} {}",
                tool.original_name, tool.name, tool.description, aliases, intent
            );

            let terms = tokenize(&text);
            let mut tf: HashMap<String, f64> = HashMap::new();

            for term in &terms {
                *tf.entry(term.clone()).or_default() += 1.0;
            }

            let title = concepts(&discovery_tokens(&tool.original_name));
            let mut searchable = if has_combining_marks(&text) {
                concepts(&discovery_tokens(&text))
            } else {
                concepts(&terms)
            };
            // A browser tab describes the context of an operation, not a new tool name.
            if searchable.iter().any(|w| w == "tab" || w == "onglet")
                && searchable
                    .iter()
                    .any(|w| matches!(w.as_str(), "screenshot" | "dom" | "url" | "html"))
            {
                searchable.push("browser".into());
            }
            // Package audit tools may name only the package managers they support.
            if searchable.iter().any(|w| w == "audit")
                && searchable.iter().any(|w| w == "vulnerabilities")
                && searchable.iter().any(|w| {
                    matches!(
                        w.as_str(),
                        "npm" | "yarn" | "pnpm" | "pip" | "cargo" | "composer"
                    )
                })
            {
                searchable.push("dependency".into());
            }
            // Index alternate spellings separately so even document frequency
            // and coverage in the strict routing index remain unchanged.
            for word in searchable {
                // Most words already have a literal entry. Store only new
                // concepts, never a second copy of the complete vocabulary.
                if !tf.contains_key(&word) {
                    *tf.entry(format!("~{word}")).or_default() += 1.0;
                }
            }
            // Document frequency
            for term in tf.keys() {
                *df.entry(term.clone()).or_default() += 1;
            }

            let length = terms.len() as f64;
            total_length += length;

            self.docs.push(DocEntry {
                tool_idx: idx,
                title,
                lower_name: tool.original_name.to_lowercase(),
                tf,
                length,
            });
        }

        // Phase 2: compute IDF
        let n = self.docs.len() as f64;
        self.avg_doc_length = if n > 0.0 { total_length / n } else { 0.0 };

        for (term, freq) in &df {
            // A document contributes either a literal or its alias, never both.
            let literals = term
                .strip_prefix('~')
                .and_then(|word| df.get(word))
                .copied()
                .unwrap_or(0);
            let f = (*freq + literals) as f64;
            let idf = ((n - f + 0.5) / (f + 0.5) + 1.0).ln();
            self.idf.insert(term.clone(), idf);
        }
    }

    /// Search tools by natural language query.
    /// Returns top-K results sorted by BM25 relevance.
    /// Typically <0.05ms for 200 tools in release mode.
    pub fn search(&self, query: &str, top_k: usize) -> Vec<&IndexedTool> {
        self.search_filtered(query, top_k, None)
    }

    pub fn search_filtered(
        &self,
        query: &str,
        top_k: usize,
        allowed_servers: Option<&HashSet<String>>,
    ) -> Vec<&IndexedTool> {
        let empty: HashMap<String, u64> = HashMap::new();
        self.search_filtered_with_usage(query, top_k, allowed_servers, &empty)
    }

    /// Like `search_filtered` but applies a per-tool usage boost so frequently-used tools
    /// surface first. Boost = `1.5 * ln(call_count + 1)` (additive on the BM25 score).
    /// Calling 0 times = 0 boost. 5 calls ≈ +2.7. 50 calls ≈ +5.9. 500 calls ≈ +9.3.
    pub fn search_filtered_with_usage(
        &self,
        query: &str,
        top_k: usize,
        allowed_servers: Option<&HashSet<String>>,
        usage_boost: &HashMap<String, u64>,
    ) -> Vec<&IndexedTool> {
        self.search_scored(query, allowed_servers, usage_boost)
            .into_iter()
            .take(top_k)
            .map(|(_, tool)| tool)
            .collect()
    }

    /// Tous les outils qui répondent à `query`, du meilleur score au moins bon, chacun avec son
    /// score : de quoi y classer des documents qui ne sont pas dans l'index (`rank_documents`).
    /// Une demande sans mot utile rend tous les outils dans l'ordre de l'index, au score 0.
    pub fn search_scored(
        &self,
        query: &str,
        allowed_servers: Option<&HashSet<String>>,
        usage_boost: &HashMap<String, u64>,
    ) -> Vec<(f64, &IndexedTool)> {
        self.ranked(query, allowed_servers, usage_boost, true)
            .into_iter()
            .map(|(score, idx)| (score, &self.tools[idx]))
            .collect()
    }

    /// Operational alternatives use the literal scoring rules of the router.
    pub fn literal_alternatives(
        &self,
        query: &str,
        allowed_servers: &HashSet<String>,
        usage_boost: &HashMap<String, u64>,
    ) -> Vec<(f64, &IndexedTool)> {
        self.ranked(query, Some(allowed_servers), usage_boost, false)
            .into_iter()
            .map(|(score, idx)| (score, &self.tools[idx]))
            .collect()
    }

    /// Score et position dans l'index de chaque outil qui répond à `query`, du meilleur au
    /// moins bon.
    fn ranked(
        &self,
        query: &str,
        allowed_servers: Option<&HashSet<String>>,
        usage_boost: &HashMap<String, u64>,
        discovery: bool,
    ) -> Vec<(f64, usize)> {
        if self.docs.is_empty() {
            return Vec::new();
        }

        let words = if discovery {
            discovery_query(query)
        } else {
            tokenize(query)
        };
        let query_terms: Vec<_> = words
            .iter()
            .map(|term| {
                let alternative = discovery
                    .then(|| format!("~{term}"))
                    .filter(|key| self.idf.contains_key(key));
                let weight = self
                    .idf
                    .get(alternative.as_ref().unwrap_or(term))
                    .copied()
                    .unwrap_or(0.0);
                (term, alternative, weight)
            })
            .collect();
        if query_terms.is_empty() {
            return self
                .tools
                .iter()
                .enumerate()
                .filter(|(_, tool)| {
                    allowed_servers
                        .map(|servers| servers.contains(&tool.server_name))
                        .unwrap_or(true)
                })
                .map(|(idx, _)| (0.0, idx))
                .collect();
        }

        let mut scores: Vec<(f64, usize)> = Vec::with_capacity(self.docs.len());
        // Relevance alone (no usage), by tool index: what decides which servers are tied.
        let mut relevance: HashMap<usize, f64> = HashMap::new();
        let query_lower = query.to_lowercase();

        for doc in &self.docs {
            if let Some(allowed_servers) = allowed_servers {
                let server_name = &self.tools[doc.tool_idx].server_name;
                if !allowed_servers.contains(server_name) {
                    continue;
                }
            }

            let mut score = 0.0_f64;

            let mut matched = 0;
            for (term, alternative, idf) in &query_terms {
                let Some(&term_freq) = doc
                    .tf
                    .get(*term)
                    .or_else(|| alternative.as_ref().and_then(|key| doc.tf.get(key)))
                else {
                    continue;
                };
                matched += 1;
                let numerator = term_freq * (K1 + 1.0);
                let denominator =
                    term_freq + K1 * (1.0 - B + B * (doc.length / self.avg_doc_length));
                score += idf * (numerator / denominator);
            }

            if discovery && score > 0.0 {
                let overlap = words.iter().filter(|term| doc.title.contains(term)).count();
                let full = matched == query_terms.len();
                if full && words.len() > 1 {
                    score += 6.0;
                }
                let document = self.tools[doc.tool_idx].server_name.is_empty();
                // A short opening sentence about the whole task is a stronger
                // signal than unrelated mentions in a list of capabilities.
                if document
                    && full
                    && (2..=4).contains(&words.len())
                    && doc.lower_name != query_lower
                {
                    let description = &self.tools[doc.tool_idx].description;
                    let intro = concepts(&discovery_tokens(description));
                    if intro.iter().take(12).enumerate().any(|(start, term)| {
                        words.contains(term)
                            && words.iter().all(|word| {
                                intro[start..]
                                    .iter()
                                    .take(words.len() + 1)
                                    .any(|w| w == word)
                            })
                    }) {
                        score += 6.0;
                    }
                }
                // An entire operation name inside a longer request carries
                // more information than the same words scattered in the body.
                if !document && overlap >= 2 && overlap == doc.title.len() && overlap < words.len()
                {
                    score += 4.0;
                }
                if overlap > 0 && document {
                    score += 4.0 * overlap as f64 / words.len() as f64;
                    if overlap == doc.title.len() && (doc.title.len() > 1 || words.len() <= 2) {
                        score += 9.0;
                    }
                }
            }
            if doc.lower_name == query_lower {
                score += 10.0;
            } else if doc.lower_name.contains(&query_lower) {
                score += 5.0;
            }

            if score > 0.0 {
                relevance.insert(doc.tool_idx, score);
                scores.push((score, doc.tool_idx));
            }
        }

        // Usage-based boost: tools called frequently rank higher, within their relevance band
        // only. A much-used tool that barely answers the query (a memory `recall` for "web
        // search") gets nothing, or its thousands of calls would put it ahead of the tool asked
        // for.
        if !usage_boost.is_empty() {
            let top = scores.iter().map(|(score, _)| *score).fold(0.0, f64::max);
            for (score, idx) in scores.iter_mut() {
                if *score < top * USAGE_BAND {
                    continue;
                }
                if let Some(&calls) = usage_boost.get(&self.tools[*idx].name) {
                    if calls > 0 {
                        let bonus = 1.5 * (calls as f64 + 1.0).ln();
                        // Popularity must not outweigh covering the whole request.
                        *score += if !discovery {
                            bonus
                        } else if self.docs[*idx]
                            .title
                            .iter()
                            .any(|term| words.contains(term))
                        {
                            bonus.min(6.0)
                        } else {
                            bonus.min(2.0)
                        };
                    }
                }
            }
        }

        scores.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

        self.lead_with_the_server_in_use(&mut scores, &relevance, usage_boost);
        scores
    }

    /// When several servers answer the query about as well as each other (two servers doing the
    /// same job), the one whose calls have succeeded most often leads: what the user actually
    /// relies on, rather than whichever describes itself with more of the query's words. Only
    /// the tools of that tie move; every other result keeps its place.
    fn lead_with_the_server_in_use(
        &self,
        scores: &mut Vec<(f64, usize)>,
        relevance: &HashMap<usize, f64>,
        successful_calls: &HashMap<String, u64>,
    ) {
        let Some(top) = relevance.values().copied().reduce(f64::max) else {
            return;
        };
        let tied = |idx: &usize| relevance.get(idx).is_some_and(|r| *r >= top * TIE_BAND);
        let mut successes: HashMap<&str, u64> = HashMap::new();
        for (_, idx) in scores.iter().filter(|(_, idx)| tied(idx)) {
            successes
                .entry(self.tools[*idx].server_name.as_str())
                .or_default();
        }
        if successes.len() < 2 {
            return;
        }
        for tool in &self.tools {
            if let Some(count) = successes.get_mut(tool.server_name.as_str()) {
                *count += successful_calls.get(&tool.name).copied().unwrap_or(0);
            }
        }
        // The first result's server wins a tie in successes, so nothing moves without a reason.
        let first = self.tools[scores[0].1].server_name.as_str();
        let leader = successes
            .iter()
            .max_by_key(|(server, count)| (**count, **server == first, std::cmp::Reverse(**server)))
            .map(|(server, _)| server.to_string())
            .expect("two servers at least");
        if leader == first {
            return;
        }
        let (mut front, back): (Vec<_>, Vec<_>) = scores
            .drain(..)
            .partition(|(_, idx)| tied(idx) && self.tools[*idx].server_name == leader);
        front.extend(back);
        *scores = front;
    }

    /// The servers that answer `query`, best first, each with its best tool: that tool's
    /// relevance (usage left out) and the share of the query's words its indexed text holds.
    /// What the route guard needs to tell a sure match (every word, well ahead of the next
    /// server) from a lead worth mentioning only.
    pub fn server_hits(
        &self,
        query: &str,
        allowed_servers: Option<&HashSet<String>>,
        successful_calls: &HashMap<String, u64>,
    ) -> Vec<ServerHit> {
        let terms: HashSet<String> = tokenize(query).into_iter().collect();
        if terms.is_empty() {
            return Vec::new();
        }
        let plain = HashMap::new();
        let relevance: HashMap<usize, f64> = self
            .ranked(query, allowed_servers, &plain, false)
            .into_iter()
            .map(|(score, idx)| (idx, score))
            .collect();
        let mut seen = HashSet::new();
        self.ranked(query, allowed_servers, successful_calls, false)
            .into_iter()
            .filter(|(_, idx)| seen.insert(self.tools[*idx].server_name.clone()))
            .map(|(_, idx)| {
                let held = terms
                    .iter()
                    .filter(|term| self.docs[idx].tf.contains_key(*term))
                    .count();
                ServerHit {
                    server: self.tools[idx].server_name.clone(),
                    tool: self.tools[idx].original_name.clone(),
                    relevance: relevance.get(&idx).copied().unwrap_or(0.0),
                    coverage: held as f64 / terms.len() as f64,
                }
            })
            .collect()
    }

    /// Return all indexed tools belonging to a specific server.
    /// Used by mcphub_call to suggest available tools on argument errors.
    pub fn tools_on_server(&self, server: &str) -> Vec<&IndexedTool> {
        self.servers
            .get(server)
            .into_iter()
            .flat_map(|s| &s.ordered)
            .map(|&idx| &self.tools[idx])
            .collect()
    }

    /// Get catalog of all indexed tools (name + short description).
    pub fn get_catalog(&self) -> Vec<CatalogEntry> {
        self.tools
            .iter()
            .map(|t| CatalogEntry {
                name: t.original_name.clone(),
                server: t.server_name.clone(),
                description: t.description.chars().take(120).collect(),
            })
            .collect()
    }

    /// Find a tool by prefixed name (exact match).
    pub fn find_by_name(&self, prefixed_name: &str) -> Option<&IndexedTool> {
        self.tools.iter().find(|t| t.name == prefixed_name)
    }

    /// Find a tool by original name on a specific server.
    pub fn find_tool(&self, server: &str, tool: &str) -> Option<&IndexedTool> {
        let idx = self.servers.get(server)?.exact.get(tool)?;
        self.tools.get(*idx)
    }

    pub fn find_tool_case_insensitive(&self, server: &str, tool: &str) -> Option<&IndexedTool> {
        let idx = self
            .servers
            .get(server)?
            .folded
            .get(&tool.to_ascii_lowercase())?;
        self.tools.get(*idx)
    }

    pub fn has_server(&self, server: &str) -> bool {
        self.servers.contains_key(server)
    }

    /// The server of the tool whose name the whole query is (`execute_sql`, `search cloudflare
    /// documentation`), when exactly one server has a tool of that name. A query that only
    /// contains a tool name aims at no server: `screenshot` in "iOS simulator screenshot" or
    /// `click` in "browser click page" are words of the task, and locking the search on the one
    /// server whose tool is named that way hides the servers that fit the task better.
    pub fn server_of_tool_named(&self, query: &str) -> Option<String> {
        let normalized_query = normalize_identifier(query);
        if normalized_query.len() < 3 {
            return None;
        }
        let idx = self.owners.get(&normalized_query).copied().flatten()?;
        Some(self.tools[idx].server_name.clone())
    }
}

/// Classe des documents qui ne sont pas des outils (les skills de l'utilisateur : nom et
/// description) avec la formule des outils, pour les ranger parmi eux par score. Rend la
/// position et le score des `limit` meilleurs. Une description de skill est longue et répond
/// à beaucoup de mots courants : un document n'est gardé que si la demande le nomme (tous les
/// mots de son nom) ou s'il porte au moins la moitié des mots de la demande.
pub fn rank_documents(
    documents: &[(String, String)],
    query: &str,
    limit: usize,
) -> Vec<(f64, usize)> {
    DocumentIndex::new(documents).rank(query, limit)
}

pub struct DocumentIndex {
    source: Vec<(String, String)>,
    engine: SearchEngine,
}
impl DocumentIndex {
    fn new(documents: &[(String, String)]) -> Self {
        let mut engine = SearchEngine::new();
        engine.index(
            documents
                .iter()
                .map(|(name, description)| IndexedTool {
                    name: name.clone(),
                    original_name: name.clone(),
                    server_name: String::new(),
                    description: description.clone(),
                    tool_def: ToolDef::default(),
                    untrusted_output: false,
                })
                .collect(),
        );
        Self {
            engine,
            source: documents.to_vec(),
        }
    }
    fn rank(&self, query: &str, limit: usize) -> Vec<(f64, usize)> {
        let engine = &self.engine;
        let query_terms = discovery_query(query);
        if query_terms.is_empty() || self.source.is_empty() {
            return Vec::new();
        }
        let mut ranked: Vec<(f64, usize)> = engine
            .ranked(query, None, &HashMap::new(), true)
            .into_iter()
            .filter(|(_, idx)| {
                let name_terms = &engine.docs[*idx].title;
                let named = !name_terms.is_empty()
                    && name_terms.iter().all(|term| query_terms.contains(term));
                let carried = query_terms
                    .iter()
                    .filter(|term| {
                        engine.docs[*idx].tf.contains_key(*term)
                            || engine.docs[*idx].tf.contains_key(&format!("~{term}"))
                    })
                    .count();
                named || carried * 2 >= query_terms.len()
            })
            .collect();
        ranked.truncate(limit);
        ranked
    }
}

// One immutable snapshot per proxy. Visibility must be evaluated before this lookup.
// Positions refer to the current caller's list, never a cached permission or response.
#[derive(Default)]
pub struct DocumentCache(std::sync::Mutex<Option<std::sync::Arc<DocumentIndex>>>);
impl DocumentCache {
    pub fn rank(
        &self,
        visible: &[(String, String)],
        query: &str,
        limit: usize,
    ) -> Vec<(f64, usize)> {
        if visible.is_empty() || query.trim().is_empty() {
            return Vec::new();
        }
        let hit = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|snapshot| snapshot.source == visible)
            .cloned();
        let snapshot = hit.unwrap_or_else(|| {
            let fresh = std::sync::Arc::new(DocumentIndex::new(visible));
            *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fresh.clone());
            fresh
        });
        snapshot.rank(query, limit)
    }
}
#[test]
fn discovery_tracks_visible_documents_and_reordering() {
    let cache = DocumentCache::default();
    let mut docs = vec![
        ("license_review".into(), "dependency licenses".into()),
        ("updates".into(), "dependency updates".into()),
    ];
    for query in ["licences des dépendances", "dependency licenses"] {
        assert_eq!(cache.rank(&docs, query, 1)[0].1, 0);
    }
    docs.swap(0, 1);
    assert_eq!(cache.rank(&docs, "licences", 1)[0].1, 1);
    assert!(cache.rank(&docs[..1], "licences", 1).is_empty());
    docs[0].1 = "license".into();
    assert_eq!(cache.rank(&docs[..1], "licences", 1)[0].1, 0);
}

#[derive(Debug, serde::Serialize)]
pub struct CatalogEntry {
    pub name: String,
    pub server: String,
    pub description: String,
}

// ─── Tokenizer ───────────────────────────────────────────────

// The same vocabulary is embedded in the dashboard. Only discovery uses it.
// Route enforcement, identity checks and direct calls keep literal identifiers.
pub const VOCABULARY: &str = include_str!("discovery.txt");

fn concepts(tokens: &[String]) -> Vec<String> {
    static TERMS: std::sync::LazyLock<HashMap<&str, &str>> = std::sync::LazyLock::new(|| {
        let mut terms = HashMap::new();
        for line in VOCABULARY.lines() {
            if let Some(head) = line.split_whitespace().next() {
                for word in line.split_whitespace() {
                    terms.insert(word, head);
                }
            }
        }
        terms
    });
    let mut words = Vec::with_capacity(tokens.len());
    for token in tokens {
        let folded;
        let normalized = if token.is_ascii() {
            token.as_str()
        } else {
            folded = token
                .replace(['é', 'è', 'ê', 'ë'], "e")
                .replace(['â', 'à', 'ä'], "a")
                .replace(['î', 'ï'], "i")
                .replace(['ô', 'ö'], "o")
                .replace(['ù', 'û', 'ü'], "u")
                .replace('ç', "c");
            folded.as_str()
        };
        let word = TERMS.get(normalized).copied().unwrap_or(normalized);
        if matches!(
            word,
            "le" | "la"
                | "les"
                | "des"
                | "du"
                | "de"
                | "dans"
                | "pour"
                | "un"
                | "une"
                | "avec"
                | "sur"
                | "au"
                | "aux"
                | "et"
                | "ou"
                | "en"
                | "par"
                | "mon"
                | "mes"
                | "ma"
                | "ce"
                | "ces"
                | "que"
                | "qui"
        ) {
            continue;
        }
        if word == "browser" && words.last().is_some_and(|last: &String| last == "web") {
            words.pop();
        }
        let previous = words.last().map(String::as_str);
        let replacement = match (previous, word) {
            (Some("drive"), "browser") => Some("control"),
            (Some("run" | "lancer"), "query" | "sql") => Some("execute"),
            (Some("depth" | "profondeur"), "research") => Some("deep"),
            _ => None,
        };
        if let Some(replacement) = replacement {
            words.pop();
            words.push(replacement.to_owned());
            words.push(word.to_owned());
            continue;
        }
        let pair = match (previous, word) {
            (Some("research"), "depth" | "profondeur") => {
                words.push("deep".to_owned());
                continue;
            }
            (Some("capture" | "screen"), "screen" | "capture")
                if words.last().is_some_and(|last| last != word) =>
            {
                Some("screenshot")
            }
            (Some("open"), "ai") => Some("openai"),
            (Some("mettre"), "ligne") => Some("deploy"),
            (Some("take" | "faire"), "screenshot") => Some("screenshot"),
            (Some("garde"), "fou" | "fous") => Some("guardrail"),
            _ => None,
        };
        if let Some(merged) = pair {
            words.pop();
            if merged == "screenshot"
                && words
                    .last()
                    .is_some_and(|last| matches!(last.as_str(), "faire" | "take"))
            {
                words.pop();
            }
            words.push(merged.to_owned());
        } else {
            words.push(word.to_owned());
        }
    }
    words
}

fn combining_mark(ch: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&ch)
}
fn has_combining_marks(text: &str) -> bool {
    !text.is_ascii() && text.contains(combining_mark)
}

// Decomposed French accents must not become word boundaries on macOS.
fn discovery_tokens(text: &str) -> Vec<String> {
    if has_combining_marks(text) {
        tokenize(&text.replace(combining_mark, ""))
    } else {
        tokenize(text)
    }
}

/// Ordered discovery terms for short-lived feedback. Keep identifiers,
/// negations and punctuation literal, including one-character arguments.
pub fn feedback_terms(query: &str) -> Vec<String> {
    let query = query.trim();
    if query.split_whitespace().count() < 2
        || query
            .chars()
            .any(|c| !(c.is_alphabetic() || c.is_whitespace() || combining_mark(c)))
        || query.split_whitespace().any(|s| {
            matches!(
                s.to_lowercase().as_str(),
                "no" | "not" | "without" | "never" | "ne" | "pas" | "sans" | "non" | "jamais"
            ) || (s.len() == 1 && !s.eq_ignore_ascii_case("a"))
        })
    {
        return vec![query.to_owned()];
    }
    let terms = concepts(&discovery_tokens(query));
    if terms.len() < 2 {
        vec![query.to_owned()]
    } else {
        terms
    }
}

fn discovery_query(query: &str) -> Vec<String> {
    let literal = discovery_tokens(query);
    let mut words = concepts(&literal);
    if words.is_empty() {
        return literal;
    }
    words.sort_unstable();
    words.dedup();
    words
}

fn tokenize(text: &str) -> Vec<String> {
    // Split camelCase: "readFile" -> "read File"
    let mut expanded = String::with_capacity(text.len() + 16);
    let chars: Vec<char> = text.chars().collect();

    for i in 0..chars.len() {
        if i > 0 && chars[i].is_uppercase() && chars[i - 1].is_lowercase() {
            expanded.push(' ');
        }
        expanded.push(chars[i]);
    }

    // Split on non-alphanumeric
    expanded
        .split(|c: char| !c.is_alphanumeric())
        .map(|s| s.to_lowercase())
        .filter(|s| s.len() > 1 && !STOPWORDS.contains(s.as_str()))
        .collect()
}

fn normalize_identifier(text: &str) -> String {
    text.chars()
        .filter(|char| char.is_ascii_alphanumeric())
        .flat_map(|char| char.to_lowercase())
        .collect()
}

static STOPWORDS: std::sync::LazyLock<HashSet<&'static str>> = std::sync::LazyLock::new(|| {
    [
        "a", "an", "the", "is", "are", "was", "were", "be", "been", "being", "have", "has", "had",
        "do", "does", "did", "will", "would", "could", "should", "may", "might", "can", "shall",
        "to", "of", "in", "for", "on", "with", "at", "by", "from", "as", "into", "through",
        "during", "before", "after", "above", "below", "between", "under", "again", "further",
        "then", "once", "here", "there", "when", "where", "why", "how", "all", "each", "every",
        "both", "few", "more", "most", "other", "some", "such", "no", "nor", "not", "only", "own",
        "same", "so", "than", "too", "very", "just", "or", "and", "but", "if", "it", "its", "this",
        "that", "these", "those", "me", "my", "we", "our", "you", "your", "he", "him", "his",
        "she", "her", "they", "them", "their", "what", "which", "who", "whom",
    ]
    .iter()
    .copied()
    .collect()
});

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool_on(server: &str, name: &str, description: &str) -> IndexedTool {
        IndexedTool {
            name: format!("{}__{}", server, name),
            original_name: name.to_string(),
            server_name: server.to_string(),
            description: description.to_string(),
            tool_def: ToolDef {
                name: name.to_string(),
                description: description.to_string(),
                input_schema: json!({"type": "object"}),
                ..Default::default()
            },
            untrusted_output: false,
        }
    }

    fn first_server(engine: &SearchEngine, query: &str, usage: &HashMap<String, u64>) -> String {
        engine.search_scored(query, None, usage)[0]
            .1
            .server_name
            .clone()
    }

    #[test]
    fn direct_index_tracks_replacement_order_collisions_and_schema_only_changes() {
        let mut engine = SearchEngine::new();
        let mut tool = tool_on("a__b", "Read_File", "catalog");
        let second = tool_on("a__b", "read_file", "other");
        engine.build_index(vec![
            tool.clone(),
            second.clone(),
            tool_on("a", "read-file", "extra"),
        ]);
        assert_eq!(
            engine.find_tool("a__b", "read_file").unwrap().description,
            "other"
        );
        assert_eq!(
            engine
                .find_tool_case_insensitive("a__b", "READ_FILE")
                .unwrap()
                .description,
            "catalog"
        );
        assert_eq!(engine.tools_on_server("a__b").len(), 2);
        assert_eq!(engine.server_of_tool_named("read-file"), None);

        engine.build_index(vec![second.clone(), tool.clone()]);
        assert!(!engine.has_server("a"));
        assert_eq!(
            engine.server_of_tool_named("readFile").as_deref(),
            Some("a__b")
        );
        assert_eq!(
            engine
                .find_tool_case_insensitive("a__b", "READ_FILE")
                .unwrap()
                .description,
            "other"
        );
        tool.tool_def.annotations = Some(json!({"readOnlyHint": false}));
        tool.tool_def.input_schema = json!({"required": ["path"]});
        engine.build_index(vec![second, tool]);
        let updated = &engine.find_tool("a__b", "Read_File").unwrap().tool_def;
        assert_eq!(updated.read_only_hint(), Some(false));
        assert_eq!(updated.input_schema["required"][0], "path");
        assert_eq!(engine.search("catalog", 1)[0].original_name, "Read_File");
        engine.build_index(vec![]);
        assert!(engine.find_tool("a__b", "Read_File").is_none());
        assert!(engine.server_of_tool_named("read_file").is_none());
    }

    #[test]
    fn a_server_intent_finds_tools_that_do_not_say_it() {
        let tools = || {
            vec![
                tool_on("phone", "sim_screenshot", "A JPEG of the screen"),
                tool_on("xcode", "screenshot", "Capture a simulator screenshot"),
            ]
        };
        let mut engine = SearchEngine::new();
        engine.build_index(tools());
        let none = HashMap::new();
        assert_eq!(
            first_server(&engine, "iOS simulator screenshot", &none),
            "xcode"
        );

        engine.set_intents(HashMap::from([(
            "phone".to_string(),
            "iOS Simulator, iPhone, Android: tap, screenshot, record".to_string(),
        )]));
        engine.build_index(tools());
        assert_eq!(
            first_server(&engine, "iOS simulator screenshot", &none),
            "phone"
        );
        // Indexed, never shown.
        let shown = engine
            .find_tool("phone", "sim_screenshot")
            .expect("indexed");
        assert!(!shown.description.contains("iPhone"));
    }

    #[test]
    fn the_server_in_use_leads_a_tie_and_only_a_tie() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            tool_on("searcher", "web_search", "Search the web"),
            tool_on("crawler", "crawl_search", "Search the web and read pages"),
            tool_on("memory", "recall", "Recall saved notes about the web"),
        ]);
        let none = HashMap::new();
        let leader = first_server(&engine, "web search", &none);
        let other = if leader == "searcher" {
            "crawler"
        } else {
            "searcher"
        };

        // Two servers doing the same job: the one whose calls succeed leads.
        let used = HashMap::from([(
            format!(
                "{other}__{}",
                if other == "searcher" {
                    "web_search"
                } else {
                    "crawl_search"
                }
            ),
            40,
        )]);
        assert_eq!(first_server(&engine, "web search", &used), other);

        // A much-used server that answers the query far less well does not jump ahead.
        let memory = HashMap::from([("memory__recall".to_string(), 5000)]);
        let ranked = engine.search_scored("web search", None, &memory);
        let position = ranked.iter().position(|(_, t)| t.server_name == "memory");
        assert!(position.is_none_or(|p| p > 0), "{ranked:?}");
    }

    fn mock_tool(name: &str, desc: &str) -> IndexedTool {
        IndexedTool {
            name: format!("test__{}", name),
            original_name: name.to_string(),
            server_name: "test".to_string(),
            description: desc.to_string(),
            tool_def: ToolDef {
                name: name.to_string(),
                description: desc.to_string(),
                input_schema: json!({"type": "object"}),
                ..Default::default()
            },
            untrusted_output: false,
        }
    }

    #[test]
    fn multilingual_discovery_preserves_scope_and_literal_routing() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            tool_on("mobile", "screenshot", "Screenshot of a device"),
            tool_on("web", "save_screenshot", "Screenshot of a tab"),
            tool_on("files", "open_file", "Open local files"),
        ]);
        for query in [
            "capture d'écran du navigateur",
            "capture ecran navigateur",
            "browser screenshot",
        ] {
            assert_eq!(engine.search(query, 1)[0].server_name, "web");
            let allowed = HashSet::from(["mobile".to_owned()]);
            let results = engine.search_filtered(query, 5, Some(&allowed));
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].server_name, "mobile");
        }
        assert!(engine
            .server_hits("navigateur", None, &HashMap::new())
            .is_empty());
        let enabled = HashSet::from(["web".to_owned()]);
        assert!(engine
            .literal_alternatives("navigateur", &enabled, &HashMap::new())
            .is_empty());
        assert_eq!(engine.search("open_file", 1)[0].server_name, "files");
    }

    #[test]
    fn discovery_across_languages_uses_titles_and_descriptions() {
        let items: Vec<_> = [
            ("studio", "Refondre une interface"),
            ("translation", "Check internationalization"),
            ("deploy-service", "Deploy a website"),
            ("safety", "Audit des dépendances"),
            ("research-notes", "Research reports"),
        ]
        .into_iter()
        .map(|(name, desc)| (name.to_owned(), desc.to_owned()))
        .collect();
        for (index, queries) in [
            ["redesign an interface", "refonte interface"],
            ["vérifier les traductions", "check translations"],
            ["déploiement site", "deploy a website"],
            ["audit dependances", "dependency audit"],
            ["recherche rapports", "research reports"],
        ]
        .iter()
        .enumerate()
        {
            for query in queries {
                assert_eq!(rank_documents(&items, query, 1)[0].1, index, "{query}");
            }
        }
        assert_eq!(rank_documents(&items, "de\u{301}ployer site", 1)[0].1, 2);
        let decomposed = [("projet".to_owned(), "De\u{301}ployer".to_owned())];
        assert_eq!(rank_documents(&decomposed, "deploy", 1)[0].1, 0);
        assert!(rank_documents(&items, "nonexistent", 1).is_empty());
    }

    #[test]
    fn natural_phrases_do_not_change_literal_routing() {
        for (fr, en) in [
            ("repenser une interface", "redesign an interface"),
            ("mettre en ligne un site", "deploy a website"),
            ("piloter un navigateur", "drive a web browser"),
            ("étude approfondie", "in depth research"),
            ("recherche en profondeur", "research in depth"),
            ("failles des dépendances", "dependency vulnerabilities"),
            ("lancer une requête SQL", "execute SQL query"),
            ("faire une capture écran", "take a screenshot"),
        ] {
            assert_eq!(discovery_query(fr), discovery_query(en), "{fr}");
        }
        assert_ne!(
            discovery_query("drive files"),
            discovery_query("control files")
        );
        let mut engine = SearchEngine::new();
        engine.build_index(vec![tool_on("host", "release", "Deploy a website")]);
        assert_eq!(engine.search("mettre en ligne", 1).len(), 1);
        assert!(engine
            .server_hits("mettre en ligne", None, &HashMap::new())
            .is_empty());
    }

    #[test]
    fn package_audits_are_discoverable_without_widening_the_router() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            tool_on(
                "demo",
                "inspect",
                "Scan for vulnerabilities using npm audit",
            ),
            tool_on(
                "demo",
                "issues",
                "Run a vulnerability audit on user permissions",
            ),
        ]);
        assert_eq!(engine.search("dépendances", 10).len(), 1);
        assert!(engine
            .server_hits("dependency", None, &HashMap::new())
            .is_empty());
    }

    #[test]
    fn feedback_matches_only_ordered_unambiguous_phrases() {
        assert_eq!(
            feedback_terms("vérifier les traductions"),
            feedback_terms("check translations")
        );
        for other in [
            "read_file",
            "not read file",
            "file read",
            "read file 2",
            "read file X",
            "read-file",
        ] {
            assert_ne!(feedback_terms(other), feedback_terms("read file"));
        }
    }

    #[test]
    fn opening_phrase_beats_distant_mentions_but_not_an_exact_name() {
        let docs = [
            (
                "general".to_owned(),
                "Audit invoices, permissions, files and dependencies".to_owned(),
            ),
            (
                "specific".to_owned(),
                "Audit project dependencies".to_owned(),
            ),
            ("dependency audit".to_owned(), "Review packages".to_owned()),
        ];
        assert_eq!(
            rank_documents(&docs[..2], "audit des dépendances", 1)[0].1,
            1
        );
        assert_eq!(rank_documents(&docs, "dependency audit", 1)[0].1, 2);
    }

    #[test]
    fn popularity_is_bounded_even_for_large_histories() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            tool_on("demo", "inspect", "Audit dependencies"),
            tool_on("demo", "audit", "Audit dependencies"),
        ]);
        let counts = HashMap::from([
            ("demo__inspect".to_owned(), 1_000_000),
            ("demo__audit".to_owned(), 1_000_000),
        ]);
        let scores = |usage| {
            engine
                .search_scored("audit dependencies", None, usage)
                .into_iter()
                .map(|(score, tool)| (tool.original_name.clone(), score))
                .collect::<HashMap<_, _>>()
        };
        let empty = HashMap::new();
        let baseline = scores(&empty);
        let boosted = scores(&counts);
        for (name, limit) in [("audit", 6.0), ("inspect", 2.0)] {
            assert!(boosted[name] > baseline[name]);
            assert!(boosted[name] <= baseline[name] + limit);
        }
    }

    #[test]
    fn test_tokenizer_camel_case() {
        let terms = tokenize("readFileDisk");
        assert!(terms.contains(&"read".to_string()));
        assert!(terms.contains(&"file".to_string()));
        assert!(terms.contains(&"disk".to_string()));
    }

    #[test]
    fn camel_case_tool_found_through_the_index() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            mock_tool("getUserProfile", "Returns data"),
            mock_tool("listOrders", "Returns data"),
        ]);
        let results = engine.search("user profile", 5);
        assert_eq!(
            results.first().map(|t| t.original_name.as_str()),
            Some("getUserProfile")
        );
        let results = engine.search("orders", 5);
        assert_eq!(
            results.first().map(|t| t.original_name.as_str()),
            Some("listOrders")
        );
    }

    #[test]
    fn les_mots_de_recherche_font_trouver_un_outil_generique() {
        let tools = || {
            vec![
                mock_tool("api_request", "Send any request to the API"),
                mock_tool("upload_file", "Upload a file to the storage bucket"),
            ]
        };
        let found = |engine: &SearchEngine| -> Vec<String> {
            engine
                .search("upload screenshots and submit for review", 5)
                .iter()
                .map(|tool| tool.original_name.clone())
                .collect()
        };
        // Ni son nom ni sa description ne répondent : l'outil générique reste introuvable.
        let mut engine = SearchEngine::new();
        engine.build_index(tools());
        assert_eq!(found(&engine), ["upload_file"]);

        // Avec les mots de la config il sort en tête, sans qu'ils entrent dans sa description.
        let words = |server: &str| {
            HashMap::from([(
                server.to_string(),
                HashMap::from([(
                    "api_request".to_string(),
                    "screenshots upload submit review".to_string(),
                )]),
            )])
        };
        engine.set_aliases(words("test"));
        engine.build_index(tools());
        assert_eq!(found(&engine), ["api_request", "upload_file"]);
        let generic = engine
            .find_tool("test", "api_request")
            .expect("outil indexe");
        assert!(!generic.description.contains("screenshots"));

        // Les mots d'un autre serveur ne comptent pas, et une config sans mots les retire.
        engine.set_aliases(words("other"));
        engine.build_index(tools());
        assert_eq!(found(&engine), ["upload_file"]);
        engine.set_aliases(words("test"));
        engine.build_index(tools());
        engine.set_aliases(HashMap::new());
        engine.build_index(tools());
        assert_eq!(found(&engine), ["upload_file"]);
    }

    #[test]
    fn un_document_hors_index_se_classe_par_son_nom_et_sa_description() {
        let documents: Vec<(String, String)> = [
            ("demo:demo", "Polishes a landing page before a release"),
            ("deploy", "Ships the site to production"),
            (
                "notes",
                "Writes release notes from the commits of a release",
            ),
        ]
        .into_iter()
        .map(|(name, description)| (name.to_string(), description.to_string()))
        .collect();
        let found = |query: &str| -> Vec<&str> {
            rank_documents(&documents, query, 2)
                .into_iter()
                .map(|(_, idx)| documents[idx].0.as_str())
                .collect()
        };
        // Par le nom, nu ou complet, et dans une phrase qui le nomme parmi d'autres mots.
        assert_eq!(found("demo"), ["demo:demo"]);
        assert_eq!(found("demo:demo"), ["demo:demo"]);
        assert_eq!(found("use the deploy skill for my new shop"), ["deploy"]);
        // Par un mot de la description, le plus pertinent d'abord, `limit` au plus.
        assert_eq!(found("landing"), ["demo:demo"]);
        assert_eq!(found("release"), ["notes", "demo:demo"]);
        assert_eq!(rank_documents(&documents, "release", 1).len(), 1);
        // Un mot commun sur plusieurs ne suffit pas, une demande vide non plus.
        assert!(found("create a github issue before the release").is_empty());
        assert!(found("").is_empty());
        assert!(found("unrelated").is_empty());
    }

    #[test]
    fn les_scores_suivent_l_ordre_de_la_recherche() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            mock_tool("read_file", "Reads a file from the disk"),
            mock_tool("write_file", "Writes data to a file on disk"),
        ]);
        let scored = engine.search_scored("read file", None, &HashMap::new());
        assert_eq!(
            scored
                .iter()
                .map(|(_, tool)| tool.original_name.as_str())
                .collect::<Vec<_>>(),
            engine
                .search("read file", 5)
                .iter()
                .map(|tool| tool.original_name.as_str())
                .collect::<Vec<_>>()
        );
        assert!(scored[0].0 > scored[1].0 && scored[1].0 > 0.0);
    }

    #[test]
    fn test_tokenizer_stopwords() {
        let terms = tokenize("the quick brown fox is jumping");
        assert!(!terms.contains(&"the".to_string()));
        assert!(!terms.contains(&"is".to_string()));
        assert!(terms.contains(&"quick".to_string()));
        assert!(terms.contains(&"brown".to_string()));
        assert!(terms.contains(&"fox".to_string()));
        assert!(terms.contains(&"jumping".to_string()));
    }

    #[test]
    fn test_search_engine_ranking() {
        let mut engine = SearchEngine::new();
        let tools = vec![
            mock_tool("read_file", "Reads a file from the disk"),
            mock_tool("write_file", "Writes data to a file on disk"),
            mock_tool("delete_file", "Deletes a file permanently"),
        ];
        engine.build_index(tools);

        let results = engine.search("read disk", 5);
        assert!(!results.is_empty());
        assert_eq!(results[0].original_name, "read_file");

        let results2 = engine.search("write", 5);
        assert!(!results2.is_empty());
        assert_eq!(results2[0].original_name, "write_file");
    }

    #[test]
    fn test_empty_search() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![]);
        let results = engine.search("test", 5);
        assert!(results.is_empty());
    }

    #[test]
    fn test_search_filtered_limits_results_to_server() {
        let mut engine = SearchEngine::new();
        let tools = vec![
            IndexedTool {
                name: "github__create_issue".to_string(),
                original_name: "create_issue".to_string(),
                server_name: "github".to_string(),
                description: "Create a GitHub issue".to_string(),
                tool_def: ToolDef {
                    name: "create_issue".to_string(),
                    description: "Create a GitHub issue".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
            IndexedTool {
                name: "supabase__execute_sql".to_string(),
                original_name: "execute_sql".to_string(),
                server_name: "supabase".to_string(),
                description: "Execute SQL on Supabase".to_string(),
                tool_def: ToolDef {
                    name: "execute_sql".to_string(),
                    description: "Execute SQL on Supabase".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
        ];
        engine.build_index(tools);

        let allowed_servers = HashSet::from(["github".to_string()]);
        let results = engine.search_filtered("issue", 5, Some(&allowed_servers));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].server_name, "github");
    }

    #[test]
    fn test_server_of_tool_named_needs_the_whole_query() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            IndexedTool {
                name: "MemoryPilot__recall".to_string(),
                original_name: "recall".to_string(),
                server_name: "MemoryPilot".to_string(),
                description: "Recall memories".to_string(),
                tool_def: ToolDef {
                    name: "recall".to_string(),
                    description: "Recall memories".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
            IndexedTool {
                name: "supabase__execute_sql".to_string(),
                original_name: "execute_sql".to_string(),
                server_name: "supabase".to_string(),
                description: "Execute SQL".to_string(),
                tool_def: ToolDef {
                    name: "execute_sql".to_string(),
                    description: "Execute SQL".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
            IndexedTool {
                name: "github__create_issue".to_string(),
                original_name: "create_issue".to_string(),
                server_name: "github".to_string(),
                description: "Create issue".to_string(),
                tool_def: ToolDef {
                    name: "create_issue".to_string(),
                    description: "Create issue".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
        ]);

        assert_eq!(
            engine.server_of_tool_named("recall"),
            Some("MemoryPilot".to_string())
        );
        assert_eq!(
            engine.server_of_tool_named("Execute SQL"),
            Some("supabase".to_string())
        );
        // A tool name inside a longer query is a word of the task, not a server to lock on.
        assert_eq!(
            engine.server_of_tool_named("please recall project memory"),
            None
        );
        assert_eq!(
            engine.server_of_tool_named("execute_sql for this database"),
            None
        );
        assert_eq!(engine.server_of_tool_named("sql"), None);
    }

    #[test]
    fn test_server_of_tool_named_returns_none_when_two_servers_share_the_name() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            IndexedTool {
                name: "github__search".to_string(),
                original_name: "search".to_string(),
                server_name: "github".to_string(),
                description: "Search GitHub".to_string(),
                tool_def: ToolDef {
                    name: "search".to_string(),
                    description: "Search GitHub".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
            IndexedTool {
                name: "exa__search".to_string(),
                original_name: "search".to_string(),
                server_name: "exa".to_string(),
                description: "Search web".to_string(),
                tool_def: ToolDef {
                    name: "search".to_string(),
                    description: "Search web".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
        ]);

        assert_eq!(engine.server_of_tool_named("search"), None);
    }

    #[test]
    fn test_server_of_tool_named_returns_none_for_duplicate_exact_tool_name() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            IndexedTool {
                name: "browser-mcp__browser_navigate".to_string(),
                original_name: "browser_navigate".to_string(),
                server_name: "browser-mcp".to_string(),
                description: "Navigate browser".to_string(),
                tool_def: ToolDef {
                    name: "browser_navigate".to_string(),
                    description: "Navigate browser".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
            IndexedTool {
                name: "playwright__browser_navigate".to_string(),
                original_name: "browser_navigate".to_string(),
                server_name: "playwright".to_string(),
                description: "Navigate browser".to_string(),
                tool_def: ToolDef {
                    name: "browser_navigate".to_string(),
                    description: "Navigate browser".to_string(),
                    input_schema: json!({"type": "object"}),
                    ..Default::default()
                },
                untrusted_output: false,
            },
        ]);

        assert_eq!(engine.server_of_tool_named("browser navigate"), None);
    }
}
