//! Aiguillage : ce que `config.json` dit d'un serveur pour qu'un agent le trouve. `intent`, une
//! ligne qui dit à quoi il sert (le client la donne dès le démarrage dans sa table
//! d'aiguillage, la recherche la rend avec le serveur qui répond) ; `searchAliases`, des mots
//! de recherche ajoutés à un outil dont ni le nom ni la description ne disent ce qu'il sait
//! faire (un outil générique comme `api_request`) ; `routes`, les outils de l'agent (Bash,
//! WebFetch, un autre serveur MCP…) que la garde d'aiguillage (`McpHub hook pre-tool-use`)
//! refuse pour envoyer l'agent vers ce serveur.
//!
//! Rien ici ne touche au lancement d'un serveur : ces champs ne sont pas dans `ServerConfig`,
//! les modifier ne redémarre donc aucun serveur.

use serde_json::Value;
use std::collections::HashMap;

/// Longueur maximale d'un `intent`, en caractères (même règle que le client, `routing.js`).
pub const INTENT_MAX_CHARS: usize = 100;
/// Longueur maximale des mots de recherche d'un outil, en caractères.
pub const ALIASES_MAX_CHARS: usize = 300;
/// Longueur maximale d'un nom d'outil (ou d'un motif) dans `routes`, en caractères.
pub const ROUTE_TOOL_MAX_CHARS: usize = 100;
/// Longueur maximale d'une expression `match`, en caractères.
pub const ROUTE_MATCH_MAX_CHARS: usize = 500;
/// Longueur maximale d'une raison `why`, en caractères.
pub const ROUTE_WHY_MAX_CHARS: usize = 200;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerRouting {
    /// À quoi sert le serveur, en une ligne.
    pub intent: Option<String>,
    /// Nom d'outil → mots de recherche ajoutés au texte indexé de cet outil.
    pub search_aliases: HashMap<String, String>,
    /// Outils de l'agent que la garde d'aiguillage refuse au profit de ce serveur.
    pub routes: Vec<Route>,
}

/// Une règle de `routes` : quand l'agent appelle `tool` (nom d'outil de Claude Code, `*` pour
/// « n'importe quels caractères ») sur un sujet que `pattern` reconnaît, l'appel est refusé et
/// l'agent est envoyé vers `use_tool` de ce serveur. Sans `pattern`, tout appel de `tool`.
#[derive(Debug, Clone)]
pub struct Route {
    pub tool: String,
    pub pattern: Option<regex::Regex>,
    pub use_tool: Option<String>,
    pub why: Option<String>,
    /// This rule's own mode; `None` follows the global mode (`settings.routeGuard.mode`).
    pub mode: Option<GuardMode>,
}

/// What the route guard does with a call a rule names. Ordered from the weakest to the
/// strongest: `Off < Ask < Auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GuardMode {
    /// The call goes through.
    Off,
    /// The call waits for the user's OK (Claude Code's permission prompt).
    Ask,
    /// The call is refused and the agent is sent to the rule's server.
    Auto,
}

impl GuardMode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(Self::Auto),
            "ask" => Some(Self::Ask),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::Off => "off",
        }
    }
}

impl PartialEq for Route {
    fn eq(&self, other: &Self) -> bool {
        self.tool == other.tool
            && self.pattern.as_ref().map(regex::Regex::as_str)
                == other.pattern.as_ref().map(regex::Regex::as_str)
            && self.use_tool == other.use_tool
            && self.why == other.why
            && self.mode == other.mode
    }
}

impl Route {
    /// Vrai si l'outil de l'agent `name` est visé par `tool` (`*` : n'importe quels
    /// caractères, y compris aucun ; le reste à l'identique, casse comprise).
    pub fn applies_to(&self, name: &str) -> bool {
        glob_match(self.tool.as_bytes(), name.as_bytes())
    }
}

/// `*` vaut n'importe quelle suite de caractères ; tout autre caractère se vaut lui-même.
fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// Les règles `routes` d'un serveur. Toute erreur nomme le serveur et la règle : une règle
/// ignorée en silence laisserait passer ce qu'elle devait aiguiller.
/// When `only_tool` is `Some(target)`, rules whose `tool` glob does not match `target` skip
/// compiling their regex (hot path of `McpHub hook pre-tool-use`).
fn server_routes(
    name: &str,
    config: &Value,
    only_tool: Option<&str>,
) -> Result<Vec<Route>, String> {
    let items = match config.get("routes") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(format!(
            "{} : routes doit etre une liste de regles {{ \"tool\", \"match\", \"use\", \"why\" }}",
            name
        ))
        }
    };
    // The user's one switch for the guardrails the server brings: false, they are checked, never run.
    let server_rules_on = match config.get("serverGuardrails") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(on)) => *on,
        Some(_) => {
            return Err(format!(
                "{} : serverGuardrails doit etre true ou false",
                name
            ))
        }
    };
    let mut routes = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let at = format!("{} : routes[{}]", name, index);
        let Some(rule) = item.as_object() else {
            return Err(format!("{} doit etre un objet", at));
        };
        if let Some(key) = rule.keys().find(|key| {
            !["tool", "match", "use", "why", "mode", "from", "offered"].contains(&key.as_str())
        }) {
            return Err(format!(
                "{} : cle inconnue \"{}\" (tool, match, use, why, mode, from, offered)",
                at, key
            ));
        }
        let from_server = match rule.get("from") {
            None | Some(Value::Null) => false,
            Some(Value::String(from)) if from == "server" => true,
            Some(_) => return Err(format!("{}.from doit etre \"server\"", at)),
        };
        // A rule its server offered that the user has not turned on yet: checked, never run.
        let offered = match rule.get("offered") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(offered)) => *offered,
            Some(_) => return Err(format!("{}.offered doit etre true ou false", at)),
        };
        let tool = rule
            .get("tool")
            .and_then(|v| one_line(v, ROUTE_TOOL_MAX_CHARS))
            .filter(|tool| {
                tool.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_-.*".contains(c))
            })
            .ok_or_else(|| {
                format!(
                    "{}.tool doit etre un nom d'outil de 1 a {} caracteres (lettres, chiffres, _ - . et * pour n'importe quels caracteres)",
                    at, ROUTE_TOOL_MAX_CHARS
                )
            })?;
        if only_tool.is_some_and(|target| !glob_match(tool.as_bytes(), target.as_bytes())) {
            continue;
        }
        let optional = |key: &str, max: usize| -> Result<Option<String>, String> {
            match rule.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(value) => one_line(value, max).map(Some).ok_or_else(|| {
                    format!(
                        "{}.{} doit etre une ligne de 1 a {} caracteres",
                        at, key, max
                    )
                }),
            }
        };
        let pattern = match optional("match", ROUTE_MATCH_MAX_CHARS)? {
            None => None,
            Some(source) => Some(regex::Regex::new(&source).map_err(|e| {
                format!(
                    "{}.match n'est pas une expression valide : {}",
                    at,
                    e.to_string().lines().last().unwrap_or_default().trim()
                )
            })?),
        };
        let mode = match rule.get("mode") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .and_then(GuardMode::parse)
                    .ok_or_else(|| format!("{}.mode doit etre \"auto\", \"ask\" ou \"off\"", at))?,
            ),
        };
        if offered || (from_server && !server_rules_on) {
            continue;
        }
        routes.push(Route {
            tool,
            pattern,
            use_tool: optional("use", ROUTE_TOOL_MAX_CHARS)?,
            why: optional("why", ROUTE_WHY_MAX_CHARS)?,
            mode,
        });
    }
    Ok(routes)
}

/// Une ligne de texte de 1 à `max` caractères, espaces de bord retirés.
fn one_line(value: &Value, max: usize) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() || text.chars().count() > max || text.contains(['\n', '\r']) {
        return None;
    }
    Some(text.to_string())
}

fn server_routing(
    name: &str,
    config: &Value,
    only_tool: Option<&str>,
) -> Result<ServerRouting, String> {
    let intent = match config.get("intent") {
        None | Some(Value::Null) => None,
        Some(value) => Some(one_line(value, INTENT_MAX_CHARS).ok_or_else(|| {
            format!(
                "{} : intent doit etre une ligne de 1 a {} caracteres",
                name, INTENT_MAX_CHARS
            )
        })?),
    };
    let mut search_aliases = HashMap::new();
    match config.get("searchAliases") {
        None | Some(Value::Null) => {}
        Some(Value::Object(aliases)) => {
            for (tool, words) in aliases {
                let words = one_line(words, ALIASES_MAX_CHARS).ok_or_else(|| {
                    format!(
                        "{} : searchAliases.{} doit etre une ligne de 1 a {} caracteres",
                        name, tool, ALIASES_MAX_CHARS
                    )
                })?;
                search_aliases.insert(tool.clone(), words);
            }
        }
        Some(_) => {
            return Err(format!(
                "{} : searchAliases doit associer des noms d'outils a leurs mots de recherche",
                name
            ))
        }
    }
    Ok(ServerRouting {
        intent,
        search_aliases,
        routes: server_routes(name, config, only_tool)?,
    })
}

/// L'aiguillage de chaque serveur activé de la config qui en déclare un. Les entrées que le
/// chargement des serveurs ignore (désactivées, nom en `_`, McpHub lui-même) le sont ici aussi.
pub fn parse(json: &Value) -> Result<HashMap<String, ServerRouting>, String> {
    parse_inner(json, None)
}

/// Like [`parse`], but only compiles `routes` regexes whose `tool` matches `target_tool`.
/// Used on the latency-sensitive `McpHub hook pre-tool-use` path.
pub fn parse_for_tool(
    json: &Value,
    target_tool: &str,
) -> Result<HashMap<String, ServerRouting>, String> {
    parse_inner(json, Some(target_tool))
}

fn parse_inner(
    json: &Value,
    only_tool: Option<&str>,
) -> Result<HashMap<String, ServerRouting>, String> {
    let mut routing = HashMap::new();
    let servers = json
        .get("mcpServers")
        .or_else(|| json.get("servers"))
        .unwrap_or(json);
    let Some(servers) = servers.as_object() else {
        return Ok(routing);
    };
    for (name, config) in servers {
        let disabled = config
            .get("disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if name.starts_with('_')
            || disabled
            || !config.is_object()
            || crate::config::is_self(name, config)
        {
            continue;
        }
        let server = server_routing(name, config, only_tool)?;
        if server != ServerRouting::default() {
            routing.insert(name.clone(), server);
        }
    }
    Ok(routing)
}

/// Les mots de recherche de `routing`, par serveur puis par outil : ce que l'index de
/// recherche reçoit (`SearchEngine::set_aliases`).
pub fn search_aliases(
    routing: &HashMap<String, ServerRouting>,
) -> HashMap<String, HashMap<String, String>> {
    routing
        .iter()
        .filter(|(_, server)| !server.search_aliases.is_empty())
        .map(|(name, server)| (name.clone(), server.search_aliases.clone()))
        .collect()
}

/// L'`intent` de chaque serveur qui en déclare un : ce que l'index de recherche reçoit avec
/// chacun de ses outils (`SearchEngine::set_intents`).
pub fn search_intents(routing: &HashMap<String, ServerRouting>) -> HashMap<String, String> {
    routing
        .iter()
        .filter_map(|(name, server)| Some((name.clone(), server.intent.clone()?)))
        .collect()
}

/// À quoi sert ce serveur d'après `routing` (l'aiguillage d'une config), s'il le déclare.
pub fn intent<'a>(routing: &'a HashMap<String, ServerRouting>, server: &str) -> Option<&'a str> {
    routing
        .get(server)
        .and_then(|server| server.intent.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn intent_et_mots_de_recherche_lus_dans_la_config() {
        let routing = parse(&json!({ "mcpServers": {
            "store": {
                "command": "x",
                "intent": "  App Store Connect: listing, builds, review  ",
                "searchAliases": { "api_request": "screenshots upload submit review" }
            },
            "plain": { "command": "x" },
            "off": { "command": "x", "intent": "ignored", "disabled": true },
            "_note": { "intent": "ignored too" },
            "mcphub": { "command": "x", "intent": 42 },
            "broken": "not an entry"
        }}))
        .expect("config valide");
        assert_eq!(
            routing,
            HashMap::from([(
                "store".to_string(),
                ServerRouting {
                    intent: Some("App Store Connect: listing, builds, review".to_string()),
                    search_aliases: HashMap::from([(
                        "api_request".to_string(),
                        "screenshots upload submit review".to_string()
                    )]),
                    routes: Vec::new(),
                }
            )])
        );
        // L'autre clé que la config accepte, et une config sans serveurs.
        let other =
            parse(&json!({ "servers": { "web": { "url": "https://x", "intent": "web search" } } }))
                .expect("config valide");
        assert_eq!(other["web"].intent.as_deref(), Some("web search"));
        assert!(parse(&json!({ "mcpServers": [] }))
            .expect("config valide")
            .is_empty());
    }

    #[test]
    fn intent_et_mots_de_recherche_d_un_serveur() {
        let routing = parse(&json!({ "mcpServers": {
            "store": {
                "command": "x",
                "intent": "store listing",
                "searchAliases": { "api_request": "screenshots upload" }
            },
            "web": { "command": "x", "intent": "web search" }
        }}))
        .expect("config valide");
        assert_eq!(intent(&routing, "store"), Some("store listing"));
        assert_eq!(intent(&routing, "web"), Some("web search"));
        assert_eq!(intent(&routing, "other"), None);
        // Seuls les serveurs qui déclarent des mots de recherche vont à l'index.
        assert_eq!(
            search_aliases(&routing),
            HashMap::from([(
                "store".to_string(),
                HashMap::from([("api_request".to_string(), "screenshots upload".to_string())])
            )])
        );
    }

    #[test]
    fn intent_invalide_refuse_avec_le_nom_du_serveur() {
        let too_long = "x".repeat(INTENT_MAX_CHARS + 1);
        for invalid in [
            json!(""),
            json!("   "),
            json!(42),
            json!(["web"]),
            json!("two\nlines"),
            json!(too_long),
        ] {
            let error =
                parse(&json!({ "mcpServers": { "web": { "command": "x", "intent": invalid } } }))
                    .unwrap_err();
            assert!(error.starts_with("web : intent "), "{}", error);
        }
        // La limite se compte en caractères, pas en octets.
        let accented = "é".repeat(INTENT_MAX_CHARS);
        let routing =
            parse(&json!({ "mcpServers": { "web": { "command": "x", "intent": accented } } }))
                .expect("config valide");
        assert_eq!(routing["web"].intent.as_deref(), Some(accented.as_str()));
    }

    #[test]
    fn mots_de_recherche_invalides_refuses() {
        for invalid in [json!("words"), json!(["a"]), json!(3)] {
            let error = parse(
                &json!({ "mcpServers": { "web": { "command": "x", "searchAliases": invalid } } }),
            )
            .unwrap_err();
            assert!(
                error.starts_with("web : searchAliases doit associer"),
                "{}",
                error
            );
        }
        let too_long = "x".repeat(ALIASES_MAX_CHARS + 1);
        for invalid in [json!(""), json!(7), json!("a\nb"), json!(too_long)] {
            let error = parse(&json!({ "mcpServers": {
                "web": { "command": "x", "searchAliases": { "fetch": invalid } }
            }}))
            .unwrap_err();
            assert!(error.starts_with("web : searchAliases.fetch "), "{}", error);
        }
    }

    #[test]
    fn routes_lues_et_compilees() {
        let routing = parse(&json!({ "mcpServers": {
            "cf-orchestrator": {
                "command": "x",
                "routes": [
                    { "tool": "Bash", "match": "wrangler\\s+(deploy|pages)", "use": "deploy", "why": "Deploys go through the orchestrator." },
                    { "tool": "mcp__claude-in-chrome__*" }
                ]
            },
            "off": { "command": "x", "disabled": true, "routes": [{ "tool": "Bash", "match": "(" }] }
        }}))
        .expect("config valide");
        let routes = &routing["cf-orchestrator"].routes;
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].tool, "Bash");
        assert!(routes[0]
            .pattern
            .as_ref()
            .unwrap()
            .is_match("wrangler deploy"));
        assert_eq!(routes[0].use_tool.as_deref(), Some("deploy"));
        assert!(routes[1].pattern.is_none());
        assert!(routes[1].applies_to("mcp__claude-in-chrome__navigate"));
        assert!(!routes[1].applies_to("mcp__Claude_Browser__navigate"));
        assert!(routes[0].applies_to("Bash"));
        assert!(!routes[0].applies_to("BashOutput"));
        // Désactivé : ni lu ni contrôlé.
        assert!(!routing.contains_key("off"));
    }

    #[test]
    fn route_invalide_refusee_avec_le_nom_du_serveur() {
        for (invalid, expected) in [
            (json!("Bash"), "web : routes doit etre une liste"),
            (json!(["Bash"]), "web : routes[0] doit etre un objet"),
            (json!([{ "match": "x" }]), "web : routes[0].tool doit etre"),
            (
                json!([{ "tool": "Bash Tool" }]),
                "web : routes[0].tool doit etre",
            ),
            (
                json!([{ "tool": "Bash", "match": "(" }]),
                "web : routes[0].match n'est pas une expression valide",
            ),
            (
                json!([{ "tool": "Bash", "match": "(?=x)" }]),
                "web : routes[0].match n'est pas une expression valide",
            ),
            (
                json!([{ "tool": "Bash", "why": "" }]),
                "web : routes[0].why doit etre une ligne",
            ),
            (
                json!([{ "tool": "Bash", "use": 3 }]),
                "web : routes[0].use doit etre une ligne",
            ),
            (
                json!([{ "tool": "Bash", "matches": "x" }]),
                "web : routes[0] : cle inconnue \"matches\"",
            ),
        ] {
            let error =
                parse(&json!({ "mcpServers": { "web": { "command": "x", "routes": invalid } } }))
                    .unwrap_err();
            assert!(error.starts_with(expected), "{}", error);
        }
    }

    #[test]
    fn motif_d_outil_en_etoile() {
        let route = |tool: &str| Route {
            tool: tool.to_string(),
            pattern: None,
            use_tool: None,
            why: None,
            mode: None,
        };
        assert!(route("*").applies_to("Bash"));
        assert!(route("mcp__*__navigate").applies_to("mcp__claude-in-chrome__navigate"));
        assert!(!route("mcp__*__navigate").applies_to("mcp__claude-in-chrome__click"));
        assert!(route("Web*").applies_to("WebFetch"));
        assert!(!route("Web*").applies_to("Bash"));
        assert!(route("a*b*c").applies_to("aXbYbZc"));
    }
}
