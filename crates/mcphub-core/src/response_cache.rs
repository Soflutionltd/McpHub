//! In-memory LRU cache for idempotent tool responses.
//!
//! Why: many child-server calls during a session are pure reads (read_file, list_dir, get_*).
//! Re-spawning the child + re-running the call costs latency + tokens for identical data.
//!
//! Strategy:
//! - Cache only the tools listed in `settings.responseCache.tools`. "Read-only" says a tool
//!   changes nothing, not that its answer is stable (a deployment status, a page just edited):
//!   neither `readOnlyHint: true` nor a read-looking name admits a tool. A listed tool is still
//!   refused when it declares `readOnlyHint: false` or has a mutating name.
//! - Key = (server, tool, hash(args)), and the full key (server, tool, canonical args) is stored
//!   and compared before serving: a hash collision is a miss, never a wrong answer.
//! - TTL from `settings.responseCache.ttlSecs` (default 60s, 0 disables the cache), or the
//!   listed entry's own `ttlSecs`.
//! - Never cache an error result (`isError`): a transient failure must not be replayed.
//! - Any call that is not a read (by name, by `readOnlyHint` or because it is listed) drops that
//!   server's entries: a write followed by a read (add_memory then search_memory) must see the
//!   write.
//! - Entries carry the child manager's epoch: a server restarted, lost or reconfigured since the
//!   entry was stored is never served from cache.
//! - Bounded by entry count, by size per entry and by total size (LRU eviction).
//! - Caller can force a fresh call with `bypass_cache: true` in mcphub_call args.
//! - Sharing an unfinished call requires an additional, per-tool assertion:
//!   `{"server":"docs","tool":"get_page","shareStatelessReads":true}`.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

pub const DEFAULT_TTL_SECS: u64 = 60;
pub const MAX_TTL_SECS: u64 = 3600;
const DEFAULT_MAX_ENTRIES: usize = 256;
const DEFAULT_MAX_ENTRY_BYTES: usize = 512 * 1024;
const DEFAULT_MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// Tools matching ANY of these prefixes are reads: calling one does not drop the server's
/// cached entries. A read prefix alone never admits a tool to the cache.
const IDEMPOTENT_PREFIXES: &[&str] = &[
    "read_",
    "read-",
    "list_",
    "list-",
    "get_",
    "get-",
    "fetch_",
    "fetch-",
    "search_",
    "search-",
    "find_",
    "find-",
    "info_",
    "info-",
    "show_",
    "show-",
    "view_",
    "view-",
    "describe_",
    "describe-",
    "inspect_",
    "inspect-",
    "head_",
    "head-",
    "tail_",
    "tail-",
    "count_",
    "count-",
    "exists",
    "has_",
    "has-",
    "lookup_",
    "lookup-",
    "preview_",
    "preview-",
    "render_",
    "render-",
];

/// Tools matching ANY of these patterns are NEVER cached, even if they happen to start with a
/// read prefix (e.g. `read_then_modify`). Mutating ops must always hit the live server.
const MUTATING_PATTERNS: &[&str] = &[
    "write", "delete", "remove", "create", "update", "set_", "set-", "apply", "execute", "exec_",
    "commit", "push", "add_", "add-", "modify", "patch", "edit", "drop", "insert", "upload",
    "send_", "send-", "post_", "post-", "put_", "put-", "publish", "deploy", "kill", "restart",
    "stop", "start_", "start-", "spawn", "fork", "trigger", "invoke_", "invoke-",
];

/// `settings.responseCache` : durée de vie et outils désignés, les seuls mis en cache.
#[derive(Debug, Clone, PartialEq)]
pub struct CacheSettings {
    /// Durée de vie d'une entrée, en secondes. 0 désactive le cache.
    pub ttl_secs: u64,
    /// Outils désignés : clé "serveur__outil", valeur = durée propre en secondes s'il y en a
    /// une, sinon `ttl_secs` s'applique.
    pub tools: HashMap<String, Option<u64>>,
    /// Explicit opt-in, retaining the server boundary even in names containing `__`.
    shared_reads: HashMap<String, String>,
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            ttl_secs: DEFAULT_TTL_SECS,
            tools: HashMap::new(),
            shared_reads: HashMap::new(),
        }
    }
}

/// Une entrée de `settings.responseCache.tools` : "serveur__outil", ou
/// `{"server": "...", "tool": "...", "ttlSecs": 300}` (durée propre facultative).
fn listed_tool(item: &Value) -> Result<(String, Option<u64>, Option<String>), String> {
    let invalid = || {
        format!(
            "settings.responseCache.tools : {} n'est ni \"serveur__outil\" ni {{\"server\", \"tool\", \"ttlSecs\"}}",
            item
        )
    };
    if let Some(name) = item.as_str() {
        return name
            .split_once("__")
            .filter(|(server, tool)| !server.is_empty() && !tool.is_empty())
            .map(|_| (name.to_string(), None, None))
            .ok_or_else(invalid);
    }
    let object = item.as_object().ok_or_else(invalid)?;
    if let Some(unknown) = object.keys().find(|key| {
        !matches!(
            key.as_str(),
            "server" | "tool" | "ttlSecs" | "shareStatelessReads"
        )
    }) {
        return Err(format!(
            "settings.responseCache.tools : cle inconnue \"{}\" dans {}",
            unknown, item
        ));
    }
    let name = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or_else(invalid)
    };
    let own_ttl = match object.get("ttlSecs") {
        None => None,
        Some(ttl) => Some(
            ttl.as_u64()
                .filter(|secs| (1..=MAX_TTL_SECS).contains(secs))
                .ok_or_else(|| {
                    format!(
                        "settings.responseCache.tools : ttlSecs de {} doit etre un entier entre 1 et {} (retirer l'entree pour ne plus la mettre en cache)",
                        item, MAX_TTL_SECS
                    )
                })?,
        ),
    };
    let server = name("server")?;
    let share = match object.get("shareStatelessReads") {
        None | Some(Value::Bool(false)) => None,
        Some(Value::Bool(true)) => Some(server.to_owned()),
        Some(_) => {
            return Err(
                "settings.responseCache.tools : shareStatelessReads doit etre un booleen".into(),
            )
        }
    };
    Ok((format!("{}__{}", server, name("tool")?), own_ttl, share))
}

impl CacheSettings {
    /// Une valeur invalide est une erreur : jamais de retour silencieux au défaut.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let Some(object) = value.as_object() else {
            return Err("settings.responseCache doit etre un objet".into());
        };
        let mut settings = Self::default();
        if let Some(ttl) = object.get("ttlSecs") {
            settings.ttl_secs = ttl
                .as_u64()
                .filter(|secs| *secs <= MAX_TTL_SECS)
                .ok_or_else(|| {
                    format!(
                        "settings.responseCache.ttlSecs doit etre un entier entre 0 et {} (0 desactive le cache)",
                        MAX_TTL_SECS
                    )
                })?;
        }
        if let Some(tools) = object.get("tools") {
            let Some(list) = tools.as_array() else {
                return Err(
                    "settings.responseCache.tools doit etre une liste de \"serveur__outil\" ou de {\"server\", \"tool\", \"ttlSecs\"}".into(),
                );
            };
            for item in list {
                let (name, own_ttl, share) = listed_tool(item)?;
                if let Some(server) = share {
                    settings.shared_reads.insert(name.clone(), server);
                } else {
                    settings.shared_reads.remove(&name);
                }
                settings.tools.insert(name, own_ttl);
            }
        }
        Ok(settings)
    }

    /// La liste telle qu'elle s'écrit dans `config.json`, triée : une chaîne par outil sans
    /// durée propre, un objet sinon.
    pub fn tools_json(&self) -> Vec<Value> {
        let mut listed: Vec<(&String, &Option<u64>)> = self.tools.iter().collect();
        listed.sort();
        listed
            .into_iter()
            .map(|(name, own_ttl)| match (self.shared_reads.get(name), own_ttl, name.split_once("__")) {
                (Some(server), _, _) => {
                    let mut entry = serde_json::json!({
                        "server": server, "tool": &name[server.len() + 2..], "shareStatelessReads": true
                    });
                    if let Some(ttl) = own_ttl {
                        entry["ttlSecs"] = Value::from(*ttl);
                    }
                    entry
                }
                (None, Some(ttl), Some((server, tool))) => {
                    serde_json::json!({"server": server, "tool": tool, "ttlSecs": ttl})
                }
                _ => Value::String(name.clone()),
            })
            .collect()
    }

    pub fn shares_stateless_reads(&self, server: &str, tool: &str) -> bool {
        self.shared_reads
            .get(&format!("{server}__{tool}"))
            .is_some_and(|listed| listed == server)
    }

    /// Durée pendant laquelle la réponse de cet appel peut être servie depuis le cache, ou
    /// `None` si elle ne doit pas l'être.
    /// 1. cache désactivé (ttl 0) : non ;
    /// 2. outil absent de `tools` : non, ni `readOnlyHint: true` ni le nom ne suffisent
    ///    (« lecture seule » ne dit pas que la réponse est stable) ;
    /// 3. `readOnlyHint: false` ou motif mutant dans le nom : non, même listé ;
    /// 4. sinon la durée propre de l'entrée, à défaut `ttlSecs`.
    pub fn cache_ttl(
        &self,
        server: &str,
        tool: &str,
        read_only_hint: Option<bool>,
    ) -> Option<Duration> {
        if self.ttl_secs == 0 {
            return None;
        }
        let own_ttl = self.tools.get(&format!("{}__{}", server, tool))?;
        if read_only_hint == Some(false) || ResponseCache::has_mutating_name(tool) {
            return None;
        }
        Some(Duration::from_secs(own_ttl.unwrap_or(self.ttl_secs)))
    }

    /// Cet appel est-il une lecture, qui laisse en place le cache de son serveur ? Règle
    /// plus large que l'admission : `readOnlyHint: false` ou un nom mutant disent non ; un
    /// outil listé, `readOnlyHint: true` ou un préfixe de lecture disent oui.
    pub fn is_read(&self, server: &str, tool: &str, read_only_hint: Option<bool>) -> bool {
        if read_only_hint == Some(false) || ResponseCache::has_mutating_name(tool) {
            return false;
        }
        read_only_hint == Some(true)
            || ResponseCache::is_cacheable(tool)
            || self.tools.contains_key(&format!("{}__{}", server, tool))
    }
}

/// Ce qui autorise l'enregistrement d'une réponse, relevé avant l'appel au serveur.
#[derive(Debug, Clone, Copy)]
pub struct Admission {
    /// `ResponseCache::generation` du serveur avant l'appel.
    pub generation: u64,
    /// Durée de vie de l'entrée (`CacheSettings::cache_ttl`).
    pub ttl: Duration,
}

#[derive(Debug, Clone)]
pub struct CachedResponse {
    pub value: Value,
    pub age_ms: u64,
}

struct Entry {
    server: String,
    tool: String,
    /// Arguments canoniques : comparés avant de servir, le hash seul ne suffit pas.
    args_canonical: String,
    value: Value,
    bytes: usize,
    epoch: u64,
    /// Durée de vie retenue à l'enregistrement (celle de l'outil désigné).
    ttl: Duration,
    stored_at: Instant,
    last_accessed: Instant,
}

#[derive(Default)]
struct Store {
    entries: HashMap<String, Entry>,
    total_bytes: usize,
    /// Nombre d'invalidations par serveur : une lecture lancée avant une écriture et
    /// terminée après elle ne doit pas entrer dans le cache avec l'état d'avant.
    generations: HashMap<String, u64>,
}

impl Store {
    fn remove(&mut self, key: &str) {
        if let Some(e) = self.entries.remove(key) {
            self.total_bytes -= e.bytes;
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&Entry) -> bool) {
        let mut freed = 0;
        self.entries.retain(|_, e| {
            let k = keep(e);
            if !k {
                freed += e.bytes;
            }
            k
        });
        self.total_bytes -= freed;
    }
}

type KeyHasher = fn(&str, &str, &str) -> u64;

fn default_key_hash(server: &str, tool: &str, args_canonical: &str) -> u64 {
    // DefaultHasher (SipHash) is plenty for cache keying — not cryptographic.
    let mut hasher = DefaultHasher::new();
    server.hash(&mut hasher);
    tool.hash(&mut hasher);
    args_canonical.hash(&mut hasher);
    hasher.finish()
}

/// Canonical JSON with recursively sorted keys, independent of `serde_json/preserve_order`,
/// so two equal argument objects always produce the same cache key.
fn canonical_args(args: &Value) -> String {
    crate::util::canonical_json(args)
}

pub struct ResponseCache {
    store: Mutex<Store>,
    ttl_secs: AtomicU64,
    key_hasher: KeyHasher,
    max_entries: usize,
    max_entry_bytes: usize,
    max_total_bytes: usize,
}

impl ResponseCache {
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_TTL_SECS,
            DEFAULT_MAX_ENTRIES,
            DEFAULT_MAX_ENTRY_BYTES,
            DEFAULT_MAX_TOTAL_BYTES,
        )
    }

    pub fn with_limits(
        ttl_secs: u64,
        max_entries: usize,
        max_entry_bytes: usize,
        max_total_bytes: usize,
    ) -> Self {
        Self {
            store: Mutex::new(Store::default()),
            ttl_secs: AtomicU64::new(ttl_secs),
            key_hasher: default_key_hash,
            max_entries,
            max_entry_bytes,
            max_total_bytes,
        }
    }

    /// Durée de vie appliquée à partir de maintenant (rechargée avec la config). Une entrée
    /// plus vieille que la nouvelle durée n'est plus servie ; 0 vide et désactive le cache.
    pub fn set_ttl_secs(&self, ttl_secs: u64) {
        if self.ttl_secs.swap(ttl_secs, Ordering::Relaxed) != ttl_secs && ttl_secs == 0 {
            if let Ok(mut store) = self.store.lock() {
                store.retain(|_| false);
            }
        }
    }

    fn ttl(&self) -> Duration {
        Duration::from_secs(self.ttl_secs.load(Ordering::Relaxed))
    }

    /// Mutating ops must always hit the live server, whatever their prefix or annotations.
    fn has_mutating_name(tool: &str) -> bool {
        let lower = tool.to_lowercase();
        MUTATING_PATTERNS.iter().any(|p| lower.contains(p))
    }

    /// Returns true if this tool name alone reads: its call keeps the server's cached entries.
    /// Strictly: idempotent prefix AND no mutating pattern anywhere in the name. It never admits
    /// a tool to the cache (see `CacheSettings::cache_ttl`).
    pub fn is_cacheable(tool: &str) -> bool {
        if Self::has_mutating_name(tool) {
            return false;
        }
        let lower = tool.to_lowercase();
        IDEMPOTENT_PREFIXES.iter().any(|p| lower.starts_with(p))
    }

    fn make_key(&self, server: &str, tool: &str, args_canonical: &str) -> String {
        format!(
            "{}__{}__{:016x}",
            server,
            tool,
            (self.key_hasher)(server, tool, args_canonical)
        )
    }

    #[cfg(test)]
    pub fn get(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        epoch: u64,
    ) -> Option<CachedResponse> {
        self.get_within(server, tool, args, epoch, self.ttl())
    }

    /// `ttl` : la durée de l'outil telle que la config en cours la donne
    /// (`CacheSettings::cache_ttl`), pas celle du jour de l'enregistrement.
    pub fn get_within(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        epoch: u64,
        ttl: Duration,
    ) -> Option<CachedResponse> {
        if ttl.is_zero() || self.ttl().is_zero() {
            return None;
        }
        let args_canonical = canonical_args(args);
        let key = self.make_key(server, tool, &args_canonical);
        let mut store = self.store.lock().ok()?;
        let entry = store.entries.get_mut(&key)?;
        // Même hash, autre appel : ce n'est pas la réponse demandée.
        if entry.server != server || entry.tool != tool || entry.args_canonical != args_canonical {
            return None;
        }
        let age = entry.stored_at.elapsed();
        if age > ttl || entry.epoch != epoch {
            store.remove(&key);
            return None;
        }
        entry.last_accessed = Instant::now();
        Some(CachedResponse {
            value: entry.value.clone(),
            age_ms: age.as_millis() as u64,
        })
    }

    /// À relever avant l'appel au serveur, puis à rendre à `put_if_current` (`Admission`).
    pub fn generation(&self, server: &str) -> u64 {
        self.store
            .lock()
            .map(|store| store.generations.get(server).copied().unwrap_or(0))
            .unwrap_or(0)
    }

    /// A forced refresh must not be overwritten by an older, still pending
    /// response. Unlike a write, it does not evict other cached results.
    pub fn begin_refresh(&self, server: &str) -> u64 {
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let generation = store.generations.entry(server.to_string()).or_default();
        *generation += 1;
        *generation
    }

    #[cfg(test)]
    pub fn put(&self, server: &str, tool: &str, args: &Value, value: Value, epoch: u64) {
        let admission = Admission {
            generation: self.generation(server),
            ttl: self.ttl(),
        };
        self.put_if_current(server, tool, args, value, epoch, admission);
    }

    /// N'enregistre rien si le serveur a été invalidé depuis `admission.generation` : la
    /// réponse a pu être lue avant une écriture qui s'est terminée entre-temps.
    pub fn put_if_current(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        value: impl std::borrow::Borrow<Value>,
        epoch: u64,
        admission: Admission,
    ) {
        let Admission { generation, ttl } = admission;
        if ttl.is_zero() || self.ttl().is_zero() {
            return;
        }
        let value = value.borrow();
        if value.get("isError").and_then(|v| v.as_bool()) == Some(true) {
            return;
        }
        let Ok(bytes) = crate::util::json_size(value) else {
            return;
        };
        if bytes > self.max_entry_bytes || bytes > self.max_total_bytes {
            return;
        }
        // Do not copy rejected large results or hold the store lock while copying.
        let value = value.clone();
        let args_canonical = canonical_args(args);
        let key = self.make_key(server, tool, &args_canonical);
        let now = Instant::now();
        let Ok(mut store) = self.store.lock() else {
            return;
        };
        if store.generations.get(server).copied().unwrap_or(0) != generation {
            return;
        }
        store.remove(&key);
        store.retain(|e| e.stored_at.elapsed() <= e.ttl && e.epoch == epoch);
        while !store.entries.is_empty()
            && (store.entries.len() >= self.max_entries
                || store.total_bytes + bytes > self.max_total_bytes)
        {
            let Some(victim) = store
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_accessed)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            store.remove(&victim);
        }
        store.total_bytes += bytes;
        store.entries.insert(
            key,
            Entry {
                server: server.to_string(),
                tool: tool.to_string(),
                args_canonical,
                value,
                bytes,
                epoch,
                ttl,
                stored_at: now,
                last_accessed: now,
            },
        );
    }

    /// After a call that may have changed the server's state.
    pub fn invalidate_server(&self, server: &str) {
        if let Ok(mut store) = self.store.lock() {
            store.retain(|e| e.server != server);
            *store.generations.entry(server.to_string()).or_insert(0) += 1;
        }
    }
}

impl Default for ResponseCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lecture_lancee_avant_une_ecriture_jamais_mise_en_cache() {
        let cache = ResponseCache::new();
        let args = json!({});
        // La lecture lente part, puis une écriture invalide le serveur avant son retour.
        let generation = cache.generation("db");
        cache.invalidate_server("db");
        cache.put_if_current(
            "db",
            "list_items",
            &args,
            json!({"items": []}),
            0,
            Admission {
                generation,
                ttl: Duration::from_secs(60),
            },
        );
        assert!(cache.get("db", "list_items", &args, 0).is_none());

        // Une lecture lancée après l'écriture entre normalement, sans gêner un autre serveur.
        let generation = cache.generation("db");
        cache.put_if_current(
            "db",
            "list_items",
            &args,
            json!({"items": ["x"]}),
            0,
            Admission {
                generation,
                ttl: Duration::from_secs(60),
            },
        );
        assert_eq!(
            cache.get("db", "list_items", &args, 0).map(|hit| hit.value),
            Some(json!({"items": ["x"]}))
        );
        cache.invalidate_server("other");
        assert!(cache.get("db", "list_items", &args, 0).is_some());
    }

    fn small(max_entries: usize) -> ResponseCache {
        ResponseCache::with_limits(60, max_entries, 1024, 1024 * 1024)
    }

    #[test]
    fn oversized_response_does_not_evict_a_valid_entry() {
        let exact = json!({"text": "é\n\""});
        let bytes = serde_json::to_vec(&exact).unwrap().len();
        let args = json!({});
        for (per_entry, total) in [(bytes, 1024), (1024, bytes)] {
            let cache = ResponseCache::with_limits(60, 1, per_entry, total);
            cache.put("s", "get_first", &args, exact.clone(), 0);
            cache.put("s", "get_second", &args, json!({"text": "é\n\"!"}), 0);
            assert!(cache.get("s", "get_second", &args, 0).is_none());
            assert_eq!(cache.get("s", "get_first", &args, 0).unwrap().value, exact);
        }
    }

    #[test]
    fn cacheable_classifies_correctly() {
        assert!(ResponseCache::is_cacheable("read_file"));
        assert!(ResponseCache::is_cacheable("list_directory"));
        assert!(ResponseCache::is_cacheable("get_user"));
        assert!(ResponseCache::is_cacheable("search_memory"));

        assert!(!ResponseCache::is_cacheable("write_file"));
        assert!(!ResponseCache::is_cacheable("delete_branch"));
        assert!(!ResponseCache::is_cacheable("execute_sql"));
        assert!(!ResponseCache::is_cacheable("apply_migration"));
        assert!(!ResponseCache::is_cacheable("commit_changes"));
        // Mutating-name override even when prefix looks safe.
        assert!(!ResponseCache::is_cacheable("read_then_modify"));
    }

    #[test]
    fn ttl_zero_desactive_le_cache() {
        let cache = ResponseCache::with_limits(0, 16, 1024, 1024 * 1024);
        cache.put("s", "get_x", &json!({}), json!(1), 0);
        assert!(cache.get("s", "get_x", &json!({}), 0).is_none());
        let off = CacheSettings {
            ttl_secs: 0,
            tools: [("s__get_x".to_string(), Some(300))].into(),
            ..Default::default()
        };
        assert_eq!(off.cache_ttl("s", "get_x", Some(true)), None);

        // Passage a 0 en cours de route (config rechargee) : les entrees existantes tombent.
        let cache = small(16);
        cache.put("s", "get_x", &json!({}), json!(1), 0);
        cache.set_ttl_secs(0);
        assert!(cache.get("s", "get_x", &json!({}), 0).is_none());
        cache.set_ttl_secs(60);
        assert!(
            cache.get("s", "get_x", &json!({}), 0).is_none(),
            "rien ne revient apres reactivation"
        );
        cache.put("s", "get_x", &json!({}), json!(2), 0);
        assert_eq!(
            cache.get("s", "get_x", &json!({}), 0).unwrap().value,
            json!(2)
        );
    }

    #[test]
    fn ni_read_only_hint_ni_le_nom_n_admettent_au_cache() {
        let settings = CacheSettings::default();
        // « Lecture seule » ne dit pas que la reponse est stable : rien n'entre sans etre liste.
        assert_eq!(
            settings.cache_ttl("docs", "resolve-id", Some(true)),
            None,
            "readOnlyHint: true ne suffit plus"
        );
        assert_eq!(
            settings.cache_ttl("s", "get_user", None),
            None,
            "un prefixe de lecture ne suffit plus"
        );
        assert_eq!(settings.cache_ttl("s", "get_user", Some(true)), None);
        assert_eq!(settings.cache_ttl("deploy", "get_status", Some(true)), None);
        assert_eq!(settings.cache_ttl("s", "write_file", None), None);
    }

    #[test]
    fn seuls_les_outils_listes_sont_mis_en_cache() {
        let settings = CacheSettings::from_json(&json!({
            "ttlSecs": 120,
            "tools": [
                "docs__resolve-id",
                {"server": "docs", "tool": "get_page", "ttlSecs": 900},
                {"server": "wiki", "tool": "search_pages"},
                "db__execute_sql",
                "db__read_then_modify",
                "s__get_user"
            ]
        }))
        .unwrap();
        assert_eq!(settings.ttl_secs, 120);
        let secs = |server, tool, hint| {
            settings
                .cache_ttl(server, tool, hint)
                .map(|ttl| ttl.as_secs())
        };
        // Liste : la duree generale, ou celle de l'entree.
        assert_eq!(secs("docs", "resolve-id", None), Some(120));
        assert_eq!(secs("docs", "resolve-id", Some(true)), Some(120));
        assert_eq!(secs("docs", "get_page", None), Some(900));
        assert_eq!(secs("wiki", "search_pages", None), Some(120));
        assert_eq!(secs("autre", "resolve-id", None), None, "le serveur compte");
        assert_eq!(secs("docs", "query-docs", Some(true)), None);
        // Garde-fous : meme liste, un nom mutant ou readOnlyHint: false reste un refus.
        assert_eq!(secs("db", "execute_sql", Some(true)), None);
        assert_eq!(secs("db", "read_then_modify", None), None);
        assert_eq!(secs("s", "get_user", Some(false)), None);
        assert_eq!(secs("s", "get_user", None), Some(120));
    }

    #[test]
    fn une_lecture_non_listee_ne_vide_pas_le_cache_de_son_serveur() {
        let settings = CacheSettings::from_json(&json!({"tools": ["docs__resolve-id"]})).unwrap();
        // Lectures : par le nom, par readOnlyHint ou par la liste.
        assert!(settings.is_read("s", "get_user", None));
        assert!(settings.is_read("docs", "query-docs", Some(true)));
        assert!(settings.is_read("docs", "resolve-id", None));
        // Tout le reste vide le cache du serveur.
        assert!(!settings.is_read("docs", "query-docs", None));
        assert!(!settings.is_read("s", "get_user", Some(false)));
        assert!(!settings.is_read("s", "write_file", None));
        assert!(!settings.is_read("db", "execute_sql", Some(true)));
    }

    #[test]
    fn duree_propre_a_une_entree() {
        let cache = small(16);
        let args = json!({});
        let admission = |cache: &ResponseCache, secs| Admission {
            generation: cache.generation("docs"),
            ttl: Duration::from_secs(secs),
        };
        cache.put_if_current(
            "docs",
            "get_page",
            &args,
            json!("page"),
            0,
            admission(&cache, 900),
        );
        std::thread::sleep(Duration::from_millis(20));
        // Servie tant que la duree de l'outil n'est pas depassee, quelle que soit la generale.
        assert!(cache
            .get_within("docs", "get_page", &args, 0, Duration::from_secs(900))
            .is_some());
        // La config rechargee raccourcit la duree : l'entree plus vieille n'est plus servie.
        assert!(cache
            .get_within("docs", "get_page", &args, 0, Duration::from_millis(5))
            .is_none());
        assert!(
            cache
                .get_within("docs", "get_page", &args, 0, Duration::from_secs(900))
                .is_none(),
            "une entree perimee est retiree"
        );
        // Une entree a duree courte ne survit pas au menage du prochain enregistrement.
        cache.put_if_current(
            "docs",
            "get_page",
            &args,
            json!("page"),
            0,
            Admission {
                generation: cache.generation("docs"),
                ttl: Duration::from_millis(5),
            },
        );
        std::thread::sleep(Duration::from_millis(20));
        cache.put_if_current(
            "docs",
            "get_other",
            &args,
            json!("x"),
            0,
            admission(&cache, 900),
        );
        assert_eq!(cache.store.lock().unwrap().entries.len(), 1);
        // Cache coupe (ttlSecs general a 0) : rien, meme avec une duree propre.
        cache.set_ttl_secs(0);
        cache.put_if_current(
            "docs",
            "get_page",
            &args,
            json!("page"),
            0,
            admission(&cache, 900),
        );
        assert!(cache
            .get_within("docs", "get_page", &args, 0, Duration::from_secs(900))
            .is_none());
    }

    #[test]
    fn la_liste_se_reecrit_sans_perte() {
        let written = json!([
            {"server": "docs", "tool": "get_page", "ttlSecs": 900},
            "docs__resolve-id",
            {"server": "wiki", "tool": "search_pages"}
        ]);
        let settings = CacheSettings::from_json(&json!({"tools": written})).unwrap();
        let listed = settings.tools_json();
        assert_eq!(
            listed,
            vec![
                json!({"server": "docs", "tool": "get_page", "ttlSecs": 900}),
                json!("docs__resolve-id"),
                json!("wiki__search_pages"),
            ]
        );
        assert_eq!(
            CacheSettings::from_json(&json!({"tools": listed})).unwrap(),
            settings
        );
    }

    #[test]
    fn sharing_is_explicit_and_preserves_the_exact_server_and_tool() {
        let tools = json!([
            {"server": "docs__local", "tool": "get_page", "ttlSecs": 90, "shareStatelessReads": true},
            "wiki__get_page"
        ]);
        let settings = CacheSettings::from_json(&json!({"tools": tools})).unwrap();
        assert_eq!(settings.tools_json(), tools.as_array().unwrap().clone());
        assert!(settings.shares_stateless_reads("docs__local", "get_page"));
        assert!(!settings.shares_stateless_reads("docs", "local__get_page"));
        assert!(!settings.shares_stateless_reads("wiki", "get_page"));
        let replaced = CacheSettings::from_json(&json!({"tools": [
            {"server": "docs", "tool": "get_page", "shareStatelessReads": true},
            "docs__get_page"
        ]}))
        .unwrap();
        assert!(!replaced.shares_stateless_reads("docs", "get_page"));
    }

    #[test]
    fn reglages_invalides_refuses() {
        assert_eq!(
            CacheSettings::from_json(&json!({})).unwrap(),
            CacheSettings::default()
        );
        assert_eq!(
            CacheSettings::from_json(&json!({"ttlSecs": 0}))
                .unwrap()
                .ttl_secs,
            0
        );
        assert_eq!(
            CacheSettings::from_json(&json!({"ttlSecs": 3600}))
                .unwrap()
                .ttl_secs,
            3600
        );
        for invalid in [
            json!(60),
            json!({"ttlSecs": 3601}),
            json!({"ttlSecs": -1}),
            json!({"ttlSecs": "60"}),
            json!({"ttlSecs": 1.5}),
            json!({"tools": "context7__resolve-library-id"}),
            json!({"tools": ["resolve-library-id"]}),
            json!({"tools": ["__outil"]}),
            json!({"tools": [42]}),
            json!({"tools": [{"server": "docs"}]}),
            json!({"tools": [{"server": "", "tool": "get_page"}]}),
            json!({"tools": [{"server": "docs", "tool": "get_page", "ttlSecs": 0}]}),
            json!({"tools": [{"server": "docs", "tool": "get_page", "ttlSecs": 3601}]}),
            json!({"tools": [{"server": "docs", "tool": "get_page", "ttlSecs": "60"}]}),
            json!({"tools": [{"server": "docs", "tool": "get_page", "ttl": 60}]}),
            json!({"tools": [{"server": "docs", "tool": "get_page", "shareStatelessReads": "true"}]}),
        ] {
            assert!(
                CacheSettings::from_json(&invalid).is_err(),
                "{} doit etre refuse",
                invalid
            );
        }
    }

    #[test]
    fn collision_de_hash_ne_sert_pas_la_mauvaise_reponse() {
        let mut cache = small(16);
        // Tous les appels tombent sur le meme hash.
        cache.key_hasher = |_, _, _| 42;
        cache.put(
            "fs",
            "read_file",
            &json!({"path": "a"}),
            json!("contenu de a"),
            0,
        );
        assert!(
            cache
                .get("fs", "read_file", &json!({"path": "b"}), 0)
                .is_none(),
            "meme hash, autres arguments : pas de reponse"
        );
        assert_eq!(
            cache
                .get("fs", "read_file", &json!({"path": "a"}), 0)
                .unwrap()
                .value,
            json!("contenu de a")
        );
        // L'ordre des cles ne change pas l'appel.
        cache.put("fs", "read_x", &json!({"a": 1, "b": 2}), json!("ab"), 0);
        assert!(cache
            .get("fs", "read_x", &json!({"b": 2, "a": 1}), 0)
            .is_some());
    }

    #[test]
    fn put_get_roundtrip() {
        let cache = small(16);
        let args = json!({"path": "/tmp/x"});
        cache.put(
            "filesystem",
            "read_file",
            &args,
            json!({"content": "hello"}),
            0,
        );
        let hit = cache.get("filesystem", "read_file", &args, 0).unwrap();
        assert_eq!(hit.value, json!({"content": "hello"}));
    }

    #[test]
    fn different_args_produce_different_keys() {
        let cache = small(16);
        cache.put("fs", "read_file", &json!({"path": "a"}), json!(1), 0);
        cache.put("fs", "read_file", &json!({"path": "b"}), json!(2), 0);
        assert_eq!(
            cache
                .get("fs", "read_file", &json!({"path": "a"}), 0)
                .unwrap()
                .value,
            json!(1)
        );
        assert_eq!(
            cache
                .get("fs", "read_file", &json!({"path": "b"}), 0)
                .unwrap()
                .value,
            json!(2)
        );
    }

    #[test]
    fn lru_evicts_oldest() {
        let cache = small(2);
        cache.put("s", "read_a", &json!({}), json!("a"), 0);
        std::thread::sleep(Duration::from_millis(5));
        cache.put("s", "read_b", &json!({}), json!("b"), 0);
        std::thread::sleep(Duration::from_millis(5));
        // Touch read_a so read_b becomes the LRU
        let _ = cache.get("s", "read_a", &json!({}), 0);
        cache.put("s", "read_c", &json!({}), json!("c"), 0);
        assert!(cache.get("s", "read_a", &json!({}), 0).is_some());
        assert!(cache.get("s", "read_b", &json!({}), 0).is_none());
        assert!(cache.get("s", "read_c", &json!({}), 0).is_some());
    }

    #[test]
    fn errors_are_never_cached() {
        let cache = small(16);
        cache.put(
            "s",
            "get_x",
            &json!({}),
            json!({"isError": true, "content": []}),
            0,
        );
        assert!(cache.get("s", "get_x", &json!({}), 0).is_none());
    }

    #[test]
    fn write_then_read_sees_the_write() {
        let cache = small(16);
        cache.put(
            "memory",
            "search_memory",
            &json!({"q": "x"}),
            json!("old"),
            0,
        );
        cache.put("other", "get_y", &json!({}), json!("kept"), 0);
        cache.invalidate_server("memory");
        assert!(cache
            .get("memory", "search_memory", &json!({"q": "x"}), 0)
            .is_none());
        assert!(cache.get("other", "get_y", &json!({}), 0).is_some());
    }

    #[test]
    fn restarted_server_is_not_served_from_cache() {
        let cache = small(16);
        cache.put("s", "get_x", &json!({}), json!(1), 3);
        assert!(cache.get("s", "get_x", &json!({}), 4).is_none());
    }

    #[test]
    fn size_limits_are_enforced() {
        let cache = ResponseCache::with_limits(60, 100, 64, 100);
        cache.put("s", "get_big", &json!({}), json!("x".repeat(200)), 0);
        assert!(cache.get("s", "get_big", &json!({}), 0).is_none());
        cache.put("s", "get_a", &json!({}), json!("a".repeat(40)), 0);
        cache.put("s", "get_b", &json!({}), json!("b".repeat(40)), 0);
        cache.put("s", "get_c", &json!({}), json!("c".repeat(40)), 0);
        let kept = ["get_a", "get_b", "get_c"]
            .iter()
            .filter(|t| cache.get("s", t, &json!({}), 0).is_some())
            .count();
        assert_eq!(kept, 2, "100 octets au plus : deux entrees de 42 octets");
    }

    #[test]
    fn cache_key_ignores_nested_json_key_order() {
        let cache = small(16);
        cache.put(
            "s",
            "get_rows",
            &json!({"filter": {"z": 2, "a": 1}, "limit": 10}),
            json!({"ok": true}),
            0,
        );
        let hit = cache.get(
            "s",
            "get_rows",
            &json!({"limit": 10, "filter": {"a": 1, "z": 2}}),
            0,
        );
        assert_eq!(hit.map(|c| c.value), Some(json!({"ok": true})));
    }
}
