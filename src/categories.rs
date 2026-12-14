//! Dashboard-only grouping. Array order is display order. A transfer keeps
//! future automatic suggestions separate from explicit per-item choices.
use serde_json::{json, Value};
use std::collections::HashSet;

pub const KEYS: [&str; 4] = [
    "categories",
    "skillCategories",
    "ruleCategories",
    "categoryTransfers",
];
pub fn defaults() -> Value {
    json!([{"id":"code","name":"Code"},{"id":"design","name":"Design"},{"id":"web","name":"Navigateur et web"},{"id":"business","name":"Business"},{"id":"system","name":"Fichiers et système"},{"id":"agents","name":"Agents et IA"}])
}
pub fn groups(settings: &Value) -> Value {
    settings.get("categories").cloned().unwrap_or_else(defaults)
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        && !matches!(id, "__proto__" | "constructor" | "prototype")
}
pub fn validate(settings: &Value) -> Result<(), String> {
    let list = groups(settings);
    let list = list
        .as_array()
        .filter(|l| !l.is_empty() && l.len() <= 128)
        .ok_or("Expected 1 to 128 categories")?;
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for g in list {
        let id = g["id"].as_str().unwrap_or_default();
        let name = g["name"].as_str().unwrap_or_default().trim();
        if !valid_id(id)
            || !ids.insert(id)
            || name.is_empty()
            || name.chars().count() > 64
            || !names.insert(name.to_lowercase())
        {
            return Err("Invalid or duplicate category".into());
        }
    }
    for key in &KEYS[1..] {
        if let Some(value) = settings.get(key) {
            for (name, id) in value.as_object().ok_or("Expected an assignment map")? {
                if name.is_empty()
                    || name.len() > 512
                    || !id.as_str().is_some_and(|s| ids.contains(s))
                    || (*key == "ruleCategories" && name != "AGENTS.md")
                    || (*key == "categoryTransfers"
                        && (!valid_id(name) || ids.contains(name.as_str())))
                {
                    return Err(format!("Invalid assignment in {key}"));
                }
            }
        }
    }
    Ok(())
}
fn family(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "context7" | "svelte" | "github" | "sentry" | "dart" | "flutter-agent-lens"
        | "xcodebuildmcp" | "codevault" | "depsonar" | "supabase" | "cloudflare-api"
        | "cloudflare-docs" | "cf-orchestrator" | "app-store-connect" | "maestro" | "rea"
        | "phonesimulator" => Some("code"),
        "uiarc" | "mobbin" | "hyperframes" | "glintmotion" | "appllama" | "sitelens" | "video" => {
            Some("design")
        }
        "navigateur-agent" | "rocketwright" | "deepcrawl" | "firecrawl" | "exa"
        | "chrome-research" | "brandcheck" => Some("web"),
        "docix" | "stripe" | "revenuecat" | "lavillart" | "sociomator" | "tiktok-ads" | "x"
        | "courly" | "resend" | "ms365" | "producthunt" | "lightframe-recette" => Some("business"),
        "kilnshell" | "alto-pdf" | "aqara" | "localvault" => Some("system"),
        "memorypilot" | "huggingface" => Some("agents"),
        _ => None,
    }
}
const TERMS:[(&str,&str);6]=[
 ("agents","agents agent hook hooks garde-fous automatismes statusline create-skill loop pets esprit-critique english-first regles-detaillees memory llm prompt"),
 ("system","files filesystem file disk pdf docx xlsx pptx google-workspace installation-mac computer-use box egnyte microsoft-365 gogcli"),
 ("web","browser navigateur chrome built-in-browser deep-research veille concurrentielle crawl scrape search similarweb"),
 ("design","design impeccable charte hyperframes video vidéo image images figma recraft stitch animation motion"),
 ("business","business docix facture factures blog morning lightframe sales legal customer-support data email calendar crm invoice payment salesforce slack notion hubspot asana intercom calendly zoom bigquery docusign"),
 ("code","code coding deploy deployment déploiement saas stores flutter review git github mcp xcode xcodemcp api typescript rust svelte build test database linear atlassian")];
fn guess(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    let mut best = None;
    let mut score = 0;
    for (id, words) in TERMS {
        let hits = words
            .split_whitespace()
            .filter(|w| {
                lower.match_indices(w).any(|(i, _)| {
                    !lower[..i]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_alphanumeric)
                        && !lower[i + w.len()..]
                            .chars()
                            .next()
                            .is_some_and(char::is_alphanumeric)
                })
            })
            .count();
        if hits > score {
            best = Some(id);
            score = hits;
        }
    }
    best
}
pub fn suggestion(name: &str, info: &str) -> Option<&'static str> {
    if let Some(id) = family(name) {
        return Some(id);
    }
    // The dashboard refreshes frequently. Keep only a bounded set of fingerprints,
    // never a second copy of descriptions, tool lists or configuration.
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};
    use std::sync::{LazyLock, Mutex};
    type Cache = Mutex<HashMap<u64, Option<&'static str>>>;
    static CACHE: LazyLock<Cache> = LazyLock::new(Default::default);
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    (name, info).hash(&mut hash);
    let key = hash.finish();
    if let Some(id) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied()
    {
        return id;
    }
    let id = guess(name).or_else(|| guess(info));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 1024 {
        cache.clear()
    }
    cache.insert(key, id);
    id
}
pub fn transfer(config: &mut Value, old: &str, new: &str) -> Result<(), String> {
    if config.get("settings").is_some_and(|s| !s.is_object()) {
        return Err("Invalid settings".into());
    }
    let settings = &mut config["settings"];
    validate(settings)?;
    let mut list = groups(settings);
    let entries = list.as_array_mut().ok_or("Invalid categories")?;
    if old == new
        || !entries.iter().any(|g| g["id"] == old)
        || !entries.iter().any(|g| g["id"] == new)
    {
        return Err("Choose a different replacement category".into());
    }
    entries.retain(|g| g["id"] != old);
    settings["categories"] = list;
    for key in &KEYS[1..] {
        if let Some(map) = settings.get_mut(key).and_then(Value::as_object_mut) {
            for value in map.values_mut().filter(|v| **v == old) {
                *value = json!(new)
            }
        }
    }
    settings["categoryTransfers"][old] = json!(new);
    validate(settings)?;
    for key in ["servers", "mcpServers"] {
        if let Some(servers) = config.get_mut(key).and_then(Value::as_object_mut) {
            for server in servers.values_mut().filter(|s| s["category"] == old) {
                server["category"] = json!(new)
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_groups() {
        assert_eq!(suggestion("navigateur-agent", ""), Some("web"));
        assert_eq!(suggestion("MemoryPilot", "deploy"), Some("agents"));
        assert_eq!(suggestion("opaque", ""), None);
        assert_eq!(suggestion("opaque", "read_pdf"), Some("system"));
        assert_eq!(suggestion("sales:review", ""), Some("business"));
        let mut c = json!({"servers":{"x":{"disabled":true,"other":2,"category":"code"}},"settings":{"skillCategories":{"a:x":"code","b:x":"web"},"unknown":true}});
        assert!(transfer(&mut c, "code", "code").is_err());
        transfer(&mut c, "code", "design").unwrap();
        transfer(&mut c, "design", "system").unwrap();
        assert_eq!(
            c["servers"]["x"],
            json!({"disabled":true,"other":2,"category":"system"})
        );
        assert_eq!(
            c["settings"]["skillCategories"],
            json!({"a:x":"system","b:x":"web"})
        );
        assert_eq!(c["settings"]["categoryTransfers"]["code"], "system");
        assert_eq!(c["settings"]["unknown"], true);
    }
}
