//! Shared dashboard and MCP search grouping. Array order is display order. A transfer keeps
//! future automatic suggestions separate from explicit per-item choices.
use serde_json::{json, Value};
use std::collections::HashSet;

pub const KEYS: [&str; 6] = [
    "categories",
    "skillCategories",
    "ruleCategories",
    "pluginCategories",
    "guardrailCategories",
    "categoryTransfers",
];
// IDs are stable because project assignments and saved filters refer to them.
type Theme = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);
pub const THEMES: &[Theme] = &[
    ("design", "Design", "Design", &[]),
    ("code", "Development", "Développement", &["developpement"]),
    (
        "system",
        "Data",
        "Données",
        &["donnees", "fichiers et système"],
    ),
    ("business", "Marketing", "Marketing", &[]),
    (
        "web",
        "Automation",
        "Automatisation",
        &["navigateur et web"],
    ),
    ("security", "Security", "Sécurité", &["securite"]),
    (
        "agents",
        "Artificial intelligence",
        "Intelligence artificielle",
        &["ia", "ai", "agents et ia"],
    ),
];

pub fn defaults() -> Value {
    Value::Array(
        THEMES
            .iter()
            .map(|(id, name, _, _)| json!({"id":id,"name":name}))
            .collect(),
    )
}

pub fn theme(word: &str) -> Option<&'static str> {
    use std::{collections::HashMap, sync::LazyLock};
    static LOOKUP: LazyLock<HashMap<String, &str>> = LazyLock::new(|| {
        let mut keys = HashMap::new();
        for &(id, en, fr, aliases) in THEMES {
            for label in [id, en, fr].into_iter().chain(aliases.iter().copied()) {
                keys.insert(label.to_lowercase(), id);
            }
        }
        keys
    });
    LOOKUP.get(&word.to_lowercase()).copied()
}

fn previous_defaults() -> Value {
    json!([{"id":"code","name":"Code"},{"id":"design","name":"Design"},{"id":"web","name":"Navigateur et web"},{"id":"business","name":"Business"},{"id":"system","name":"Fichiers et système"},{"id":"agents","name":"Agents et IA"}])
}
pub fn groups(settings: &Value) -> Value {
    match settings.get("categories") {
        Some(saved) if saved != &previous_defaults() => saved.clone(),
        _ => defaults(),
    }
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
                    || (*key == "ruleCategories"
                        && name != "AGENTS.md"
                        && !name.starts_with("AGENTS.md#"))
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
        | "xcodebuildmcp" | "codevault" | "depsonar" | "cloudflare-api" | "cloudflare-docs"
        | "cf-orchestrator" | "app-store-connect" | "maestro" | "rea" | "phonesimulator" => {
            Some("code")
        }
        "uiarc" | "mobbin" | "hyperframes" | "glintmotion" | "appllama" | "sitelens" | "video" => {
            Some("design")
        }
        "navigateur-agent" | "rocketwright" | "deepcrawl" | "firecrawl" | "exa"
        | "chrome-research" | "brandcheck" => Some("web"),
        "docix" | "stripe" | "revenuecat" | "lavillart" | "sociomator" | "tiktok-ads" | "x"
        | "courly" | "resend" | "ms365" | "producthunt" | "lightframe-recette" => Some("business"),
        "supabase" | "data" | "alto-pdf" | "amplitude" | "amplitude-eu" => Some("system"),
        "localvault" | "garde-fous" | "legal" => Some("security"),
        "kilnshell" | "aqara" => Some("web"),
        "memorypilot" | "huggingface" | "rename-chat" | "match-settings-to-the-task" => {
            Some("agents")
        }
        "apollo"
        | "clay"
        | "close"
        | "crunchbase"
        | "definite"
        | "fireflies"
        | "gong"
        | "guru"
        | "hex"
        | "lusha"
        | "monday"
        | "otter-ai"
        | "outreach"
        | "zoominfo"
        | "internal-comms"
        | "pricing-strategy"
        | "replica-entrepreneur" => Some("business"),
        "shell" | "update-cli-config" => Some("system"),
        "web-perf" => Some("web"),
        "theme-factory" => Some("design"),
        "split-to-prs" | "workers-best-practices" => Some("code"),
        _ => None,
    }
}
const TERMS:[(&str,&str);7]=[
 ("security","security sécurité securite protection privacy vie-privée secrets protected garde-fous guardrails auth oauth credentials permissions legal vault compliance rgpd"),
 ("agents","agents agent ia ai artificial intelligence openai anthropic statusline create-skill loop pets esprit-critique english-first regles-detaillees memory llm prompt"),
 ("system","data données donnees analytics sql bigquery database postgres fichiers files filesystem file disk pdf docx xlsx pptx google-workspace installation-mac computer-use box egnyte microsoft-365 gogcli"),
 ("web","automate automatisation automation hook hooks workflow schedule cron browser navigateur chrome built-in-browser deep-research veille concurrentielle crawl scrape search similarweb"),
 ("design","design interface typography gsap impeccable charte hyperframes video vidéo image images figma recraft stitch animation motion"),
 ("business","marketing ads business docix facture factures blog morning lightframe sales customer-support email calendar crm invoice payment salesforce slack notion hubspot asana intercom calendly zoom docusign"),
 ("code","code coding i18n dart kotlin deploy deployment déploiement saas stores flutter review git github mcp xcode xcodemcp api typescript rust svelte build test linear atlassian")];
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
    let id = name
        .split_once(':')
        .and_then(|(owner, _)| family(owner).or_else(|| guess(owner)))
        .or_else(|| guess(name))
        .or_else(|| guess(info));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 1024 {
        cache.clear()
    }
    cache.insert(key, id);
    id
}
/// Keep the same input for plugin skills on disk and in the dashboard catalog.
pub fn skill_suggestion(name: &str, origin: &str, description: &str) -> Option<&'static str> {
    let origin = if origin.starts_with("plugin:") {
        "plugin"
    } else {
        origin
    };
    suggestion(name, &format!("{origin} {description}"))
}

#[derive(Default)]
pub struct Index {
    pub labels: Vec<(String, String)>,
    transfers: std::collections::HashMap<String, String>,
    manual: std::collections::HashMap<String, String>,
    pub servers: std::collections::HashMap<String, String>,
}
impl Index {
    pub fn new(settings: &Value) -> Self {
        let mappings = |field: &str| {
            settings[field]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        };
        Self {
            labels: groups(settings)
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| {
                    Some((g["id"].as_str()?.to_owned(), g["name"].as_str()?.to_owned()))
                })
                .collect(),
            transfers: mappings("categoryTransfers"),
            manual: mappings("skillCategories"),
            ..Default::default()
        }
    }
    fn id(&self, key: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(id, _)| id == key)
            .map(|(id, _)| id.as_str())
    }
    pub fn lookup(&self, key: &str) -> Option<&str> {
        self.id(key)
            .or_else(|| {
                self.labels
                    .iter()
                    .find(|(_, name)| name.to_lowercase() == key.to_lowercase())
                    .map(|(id, _)| id.as_str())
            })
            .or_else(|| theme(key).and_then(|id| self.id(id)))
    }
    pub fn resolve(
        &self,
        choice: Option<&str>,
        front: Option<&str>,
        suggested: Option<&str>,
    ) -> Option<&str> {
        choice.and_then(|key| self.id(key)).or_else(|| {
            [front, suggested].into_iter().flatten().find_map(|key| {
                self.lookup(key)
                    .or_else(|| self.transfers.get(key).and_then(|id| self.id(id)))
            })
        })
    }
    pub fn skill(&self, name: &str, front: Option<&str>, suggested: Option<&str>) -> Option<&str> {
        self.resolve(self.manual.get(name).map(String::as_str), front, suggested)
    }
}

#[derive(Clone)]
pub struct Filter {
    pub index: std::sync::Arc<Index>,
    pub id: String,
}
impl Filter {
    pub fn server(&self, name: &str) -> bool {
        self.index.servers.get(name) == Some(&self.id)
    }
    pub fn skills(&self, root: &std::path::Path) -> Vec<mcp_hub::agents::skills::AgentSkill> {
        use mcp_hub::agents::skills;
        skills::list_filtered(root, |name, origin, text| {
            let head = String::from_utf8_lossy(
                &text.as_bytes()[..text.len().min(crate::skills::FRONT_MATTER_MAX as usize)],
            );
            let field = skills::frontmatter_field;
            self.index.skill(
                name,
                field(&head, "category").as_deref(),
                skill_suggestion(
                    name,
                    origin,
                    &field(&head, "description").unwrap_or_default(),
                ),
            ) == Some(self.id.as_str())
        })
    }
}
pub fn split(query: &str) -> (Option<&str>, &str) {
    let Some(rest) = query.trim_start().strip_prefix("category:") else {
        return (None, query);
    };
    let (id, terms) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    (Some(id), terms.trim())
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
    fn shared_category_priority() {
        let index = Index::new(
            &json!({"skillCategories":{"p:s":"business"},"categoryTransfers":{"old":"system"}}),
        );
        assert_eq!(
            index.skill("p:s", Some("Design"), Some("code")),
            Some("business")
        );
        assert_eq!(
            index.skill("s", Some("Design"), Some("code")),
            Some("design")
        );
        assert_eq!(index.skill("s", Some("old"), None), Some("system"));
        assert_eq!(index.skill("s", Some("bad"), Some("code")), Some("code"));
        assert_eq!(split("category:design  photo"), (Some("design"), "photo"));
        assert_eq!(split("category:code"), (Some("code"), ""));
        assert_eq!(split("git"), (None, "git"));
        for name in [
            "zoominfo",
            "dart-collect-coverage",
            "gsap-utils",
            "web-perf",
            "shell",
            "rename-chat",
        ] {
            assert!(suggestion(name, "").is_some());
        }
    }
    #[test]
    fn bilingual_themes_preserve_assignments_and_custom_groups() {
        let saved = json!({"categories": previous_defaults(), "skillCategories":{"prefs":"web"}});
        assert_eq!(groups(&saved), defaults());
        let index = Index::new(&saved);
        for (en, fr) in [
            ("Development", "développement"),
            ("Automation", "automatisation"),
            ("Data", "données"),
            ("Security", "sécurité"),
            ("AI", "ia"),
        ] {
            assert!(index.lookup(en).is_some());
            assert_eq!(index.lookup(en), index.lookup(fr));
        }
        assert_eq!(index.skill("prefs", Some("design"), None), Some("web"));
        let custom =
            json!({"categories":[{"id":"other","name":"Data"},{"id":"system","name":"My files"}]});
        assert_eq!(groups(&custom), custom["categories"]);
        assert_eq!(Index::new(&custom).lookup("Data"), Some("other"));
        assert_eq!(suggestion("data:review", ""), Some("system"));
        assert_eq!(suggestion("security-audit", ""), Some("security"));
    }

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
