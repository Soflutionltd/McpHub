//! Aiguillage : ce que `config.json` dit d'un serveur pour qu'un agent le trouve. `intent`, une
//! ligne qui dit à quoi il sert (le client la donne dès le démarrage dans sa table
//! d'aiguillage, la recherche la rend avec le serveur qui répond) ; `searchAliases`, des mots
//! de recherche ajoutés à un outil dont ni le nom ni la description ne disent ce qu'il sait
//! faire (un outil générique comme `api_request`).
//!
//! Rien ici ne touche au lancement d'un serveur : ces champs ne sont pas dans `ServerConfig`,
//! les modifier ne redémarre donc aucun serveur.

use serde_json::Value;
use std::collections::HashMap;

/// Longueur maximale d'un `intent`, en caractères (même règle que le client, `routing.js`).
pub const INTENT_MAX_CHARS: usize = 100;
/// Longueur maximale des mots de recherche d'un outil, en caractères.
pub const ALIASES_MAX_CHARS: usize = 300;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerRouting {
    /// À quoi sert le serveur, en une ligne.
    pub intent: Option<String>,
    /// Nom d'outil → mots de recherche ajoutés au texte indexé de cet outil.
    pub search_aliases: HashMap<String, String>,
}

/// Une ligne de texte de 1 à `max` caractères, espaces de bord retirés.
fn one_line(value: &Value, max: usize) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() || text.chars().count() > max || text.contains(['\n', '\r']) {
        return None;
    }
    Some(text.to_string())
}

fn server_routing(name: &str, config: &Value) -> Result<ServerRouting, String> {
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
    })
}

/// L'aiguillage de chaque serveur activé de la config qui en déclare un. Les entrées que le
/// chargement des serveurs ignore (désactivées, nom en `_`, McpHub lui-même) le sont ici aussi.
pub fn parse(json: &Value) -> Result<HashMap<String, ServerRouting>, String> {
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
        let server = server_routing(name, config)?;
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
}
