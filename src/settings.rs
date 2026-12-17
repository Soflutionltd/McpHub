//! Réglages du tableau de bord : valeurs effectives, validation et écriture de `settings`.
//!
//! Les réglages de sécurité (`SECURITY_KEYS`, et les confirmations des outils d'administration)
//! ne s'écrivent que depuis la page du tableau de bord : la requête doit porter le secret de
//! session remis par le lien à usage unique de `McpHub dashboard`, jamais le jeton des clients
//! MCP. Aucun outil interne (`mcphub_call` avec `server: "mcphub"`) n'écrit dans `settings`.

use serde_json::{json, Map, Value};

use crate::permissions::{Action, PermissionsConfig};

/// Réglages qui protègent la machine : refusés hors de la page du tableau de bord.
pub const SECURITY_KEYS: &[&str] = &[
    "permissions",
    "sandbox",
    "registry",
    "autoUpdate",
    "telemetry",
    "toolSecurity",
    "audit",
    "pluginSwitches",
];

/// Outils d'administration qu'un agent peut demander et dont la confirmation se règle ici.
pub const CONFIRMABLE_TOOLS: &[&str] = &["server_add", "server_remove", "server_enable"];

/// Refus d'une écriture : statut HTTP et message montré dans la page.
#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub message: String,
}

fn refuse(status: u16, message: impl Into<String>) -> Refusal {
    Refusal {
        status,
        message: message.into(),
    }
}

fn invalid(message: impl Into<String>) -> Refusal {
    refuse(400, message)
}

const NOT_FROM_PAGE: &str = "Security settings can only be changed from the dashboard page, opened with `McpHub dashboard`. The MCP client token cannot change them.";

fn one_of(key: &str, value: &Value, allowed: &[&str]) -> Result<(), Refusal> {
    match value.as_str() {
        Some(text) if allowed.contains(&text) => Ok(()),
        _ => Err(invalid(format!(
            "{} must be one of: {}",
            key,
            allowed.join(", ")
        ))),
    }
}

fn boolean(key: &str, value: &Value) -> Result<(), Refusal> {
    if value.is_boolean() {
        Ok(())
    } else {
        Err(invalid(format!("{} must be true or false", key)))
    }
}

fn integer(key: &str, value: &Value, min: u64, max: u64) -> Result<(), Refusal> {
    match value.as_u64() {
        Some(n) if (min..=max).contains(&n) => Ok(()),
        _ => Err(invalid(format!(
            "{} must be a whole number between {} and {}",
            key, min, max
        ))),
    }
}

/// Objet dont chaque clé est connue et vérifiée par `check`.
fn object(
    key: &str,
    value: &Value,
    check: impl Fn(&str, &Value) -> Option<Result<(), Refusal>>,
) -> Result<(), Refusal> {
    let fields = value
        .as_object()
        .ok_or_else(|| invalid(format!("{} must be an object", key)))?;
    for (name, field) in fields {
        match check(name, field) {
            Some(result) => result?,
            None => return Err(invalid(format!("{}.{} is not a known setting", key, name))),
        }
    }
    Ok(())
}

/// Valeur complète d'un réglage (après fusion avec l'existant) : valide ou refusée avec la raison.
fn validate(key: &str, value: &Value) -> Result<(), Refusal> {
    match key {
        "pluginSwitches" => mcp_hub::agents::relay::validate(value).map_err(invalid),
        k if crate::categories::KEYS.contains(&k) => Ok(()),
        "mode" => one_of(key, value, &["discover", "passthrough"]),
        "mediaProfile" => one_of(key, value, &["safe", "cursor-rich", "raw"]),
        "preload" => match value {
            Value::Array(names) => {
                if names
                    .iter()
                    .all(|name| name.as_str().is_some_and(|text| !text.trim().is_empty()))
                {
                    Ok(())
                } else {
                    Err(invalid("preload must list server names"))
                }
            }
            other => one_of(key, other, &["none", "auto", "all"]),
        },
        "keepPreloadedWarm" | "autoUpdate" | "telemetry" => boolean(key, value),
        "preloadAutoCount" => integer(key, value, 1, 50),
        "idleTimeout" => integer(key, value, 30, 86_400),
        "preloadDelayMs" => integer(key, value, 0, 60_000),
        "requestTimeoutSecs" => integer(key, value, 1, 3_600),
        "deferAfterSecs" => integer(key, value, 0, 3_600),
        "health" => object(key, value, |name, field| match name {
            "checkInterval" => Some(integer("health.checkInterval", field, 5, 3_600)),
            "autoRestart" | "notifications" => Some(boolean(&format!("health.{}", name), field)),
            _ => None,
        }),
        "responseCache" => crate::response_cache::CacheSettings::from_json(value)
            .map(|_| ())
            .map_err(invalid),
        "permissions" => PermissionsConfig::from_json(value)
            .map(|_| ())
            .map_err(invalid),
        "audit" => object(key, value, |name, field| match name {
            "enabled" | "logArguments" => Some(boolean(&format!("audit.{}", name), field)),
            "maxSizeMb" => Some(integer("audit.maxSizeMb", field, 1, 1_024)),
            "keepFiles" => Some(integer("audit.keepFiles", field, 1, 50)),
            _ => None,
        }),
        "toolSecurity" => object(key, value, |name, field| match name {
            "pinning" | "scan" => Some(one_of(
                &format!("toolSecurity.{}", name),
                field,
                &["off", "warn", "block"],
            )),
            "newTools" => Some(one_of(
                "toolSecurity.newTools",
                field,
                &["off", "warn", "block", "auto"],
            )),
            "requireSignedCommits" => Some(boolean("toolSecurity.requireSignedCommits", field)),
            _ => None,
        }),
        "codeMode" => object(key, value, |name, field| match name {
            "enabled" => Some(boolean("codeMode.enabled", field)),
            "timeoutSecs" => Some(integer("codeMode.timeoutSecs", field, 5, 300)),
            "maxCalls" => Some(integer("codeMode.maxCalls", field, 1, 1_000)),
            "node" => Some(if field.is_string() {
                Ok(())
            } else {
                Err(invalid("codeMode.node must be a path"))
            }),
            _ => None,
        }),
        "sandbox" => crate::sandbox::resolve("settings.sandbox", &json!({}), Some(value), "x", &[])
            .map(|_| ())
            .map_err(invalid),
        "agents" => object(key, value, |name, field| match name {
            "serveSkills" => Some(boolean("agents.serveSkills", field)),
            "autoSync" => Some(boolean("agents.autoSync", field)),
            "projectSkills" => Some(boolean("agents.projectSkills", field)),
            "pluginServersThroughHub" => Some(boolean("agents.pluginServersThroughHub", field)),
            _ => None,
        }),
        "stats" => object(key, value, |name, field| match name {
            // Le modèle n'est qu'un libellé choisi dans la page : le prix fait foi.
            "model" => Some(match field.as_str() {
                Some(text) if text.chars().count() <= 80 => Ok(()),
                _ => Err(invalid("stats.model must be a short text")),
            }),
            "inputPricePerMTok" | "cacheWritePricePerMTok" | "cacheReadPricePerMTok" => {
                Some(match field.as_f64() {
                    Some(price) if (0.0..=1_000.0).contains(&price) => Ok(()),
                    _ => Err(invalid(format!(
                        "stats.{} must be a number between 0 and 1000",
                        name
                    ))),
                })
            }
            // Savings: in euros on the API, in tokens on a subscription (no price per token).
            "billing" => Some(one_of("stats.billing", field, &["api", "subscription"])),
            // Turns in a conversation, on average: how often its catalog is read again.
            "turnsPerConversation" => Some(integer("stats.turnsPerConversation", field, 1, 500)),
            _ => None,
        }),
        "registry" => object(key, value, |name, field| match name {
            "agentInstall" => Some(one_of(
                "registry.agentInstall",
                field,
                &["trusted", "any", "off"],
            )),
            "minTrust" => Some(integer("registry.minTrust", field, 0, 100)),
            _ => None,
        }),
        other => Err(invalid(format!("{} is not a known setting", other))),
    }
}

/// Fusion d'un réglage avec l'existant : un objet complète l'objet déjà là (une clé à `null` la
/// retire), toute autre valeur remplace.
fn merged(key: &str, existing: Option<&Value>, patch: &Value) -> Value {
    let Some(fields) = patch.as_object() else {
        return patch.clone();
    };
    let mut base = match existing {
        Some(Value::Object(current)) => current.clone(),
        // `codeMode: false` s'écrit aussi comme un simple booléen.
        Some(Value::Bool(enabled)) if key == "codeMode" => {
            Map::from_iter([("enabled".to_string(), json!(enabled))])
        }
        _ => Map::new(),
    };
    for (name, field) in fields {
        if field.is_null() {
            base.remove(name);
        } else {
            base.insert(name.clone(), field.clone());
        }
    }
    Value::Object(base)
}

fn settings_mut(config: &mut Value) -> Result<&mut Map<String, Value>, Refusal> {
    let root = config
        .as_object_mut()
        .ok_or_else(|| refuse(500, "config.json is not a JSON object"))?;
    root.entry("settings")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| refuse(500, "settings is not a JSON object in config.json"))
}

/// Applique `patch` aux réglages de `config`. Rend les réglages réellement modifiés ; rien n'est
/// modifié si un seul est refusé. `from_page` : la requête vient de la page du tableau de bord.
pub fn apply(config: &mut Value, patch: &Value, from_page: bool) -> Result<Vec<String>, Refusal> {
    let patch = patch
        .as_object()
        .ok_or_else(|| invalid("settings must be a JSON object"))?;
    let mut next = settings_mut(config)?.clone();
    let mut changed = Vec::new();
    for (key, value) in patch {
        let merged_value = merged(key, next.get(key), value);
        validate(key, &merged_value)?;
        if next.get(key) == Some(&merged_value) {
            continue;
        }
        if SECURITY_KEYS.contains(&key.as_str()) && !from_page {
            return Err(refuse(403, NOT_FROM_PAGE));
        }
        next.insert(key.clone(), merged_value);
        changed.push(key.clone());
    }
    if changed
        .iter()
        .any(|key| crate::categories::KEYS.contains(&key.as_str()))
    {
        let next_value = Value::Object(next.clone());
        crate::categories::validate(&next_value).map_err(invalid)?;
        let groups = crate::categories::groups(&next_value);
        for previous in crate::categories::groups(&config["settings"])
            .as_array()
            .into_iter()
            .flatten()
        {
            if !groups
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["id"] == previous["id"])
            {
                return Err(invalid("Use category transfer to remove a category"));
            }
        }
    }
    changed.sort();
    *settings_mut(config)? = next;
    Ok(changed)
}

fn is_page_rule(rule: &Value, tool: &str) -> bool {
    rule.get("server").and_then(Value::as_str) == Some("mcphub")
        && rule.get("tool").and_then(Value::as_str) == Some(tool)
        && rule
            .get("action")
            .and_then(Value::as_str)
            .and_then(Action::parse)
            == Some(Action::Allow)
}

fn permissions_of(settings: &Map<String, Value>) -> Result<PermissionsConfig, Refusal> {
    match settings.get("permissions") {
        Some(value) => PermissionsConfig::from_json(value).map_err(invalid),
        None => Ok(PermissionsConfig::default()),
    }
}

/// Un outil d'administration demandé par un agent attend-il l'accord de la personne ? Rend aussi
/// la règle qui en décide (`None` : la confirmation par défaut de l'outil).
fn confirmation_state(
    permissions: &PermissionsConfig,
    tool: &str,
) -> (&'static str, Option<String>) {
    match permissions.rule_for("mcphub", tool) {
        None if crate::server_admin::default_confirmation(tool).is_some() => ("ask", None),
        None => ("allow", None),
        Some(decision) => {
            let state = match decision.action {
                Action::Allow => "allow",
                Action::Confirm => "ask",
                Action::Deny => "deny",
            };
            (state, Some(decision.source))
        }
    }
}

/// Règle ou retire la règle `{server: "mcphub", tool, action: "allow"}` qui dispense un outil
/// d'administration de confirmation. Refusé si une autre règle de l'utilisateur décide déjà pour
/// cet outil : la page ne réécrit pas une règle qu'elle n'a pas posée.
pub fn set_confirmation(
    config: &mut Value,
    tool: &str,
    ask: bool,
    from_page: bool,
) -> Result<bool, Refusal> {
    if !CONFIRMABLE_TOOLS.contains(&tool) {
        return Err(invalid(format!(
            "tool must be one of: {}",
            CONFIRMABLE_TOOLS.join(", ")
        )));
    }
    let mut next = settings_mut(config)?.clone();
    let mut permissions = match next.get("permissions") {
        Some(Value::Object(current)) => current.clone(),
        Some(_) => return Err(invalid("settings.permissions must be an object")),
        None => Map::new(),
    };
    let mut rules = match permissions.get("rules") {
        Some(Value::Array(current)) => current.clone(),
        Some(_) => return Err(invalid("settings.permissions.rules must be a list")),
        None => Vec::new(),
    };
    let before = rules.clone();
    if ask {
        rules.retain(|rule| !is_page_rule(rule, tool));
    } else if !rules.iter().any(|rule| is_page_rule(rule, tool)) {
        rules.push(json!({"server": "mcphub", "tool": tool, "action": "allow"}));
    }
    permissions.insert("rules".into(), Value::Array(rules.clone()));
    next.insert("permissions".into(), Value::Object(permissions));
    let (state, source) = confirmation_state(&permissions_of(&next)?, tool);
    if state != if ask { "ask" } else { "allow" } {
        return Err(refuse(
            409,
            format!(
                "{} of settings.permissions.rules already decides for {}: change it in config.json",
                source.unwrap_or_else(|| "The default".into()),
                tool
            ),
        ));
    }
    if rules == before {
        return Ok(false);
    }
    if !from_page {
        return Err(refuse(403, NOT_FROM_PAGE));
    }
    *settings_mut(config)? = next;
    Ok(true)
}

/// Valeurs effectives des réglages (défauts compris), telles que le démon les lit, et l'état des
/// confirmations. Une config dont les réglages sont invalides rend l'erreur du lecteur.
pub fn view(config: &Value) -> Result<Value, String> {
    let settings = config.get("settings").cloned().unwrap_or_else(|| json!({}));
    let parsed = crate::config::settings_only(&settings)?;
    let permissions = &parsed.permissions;
    let guard = &parsed.guard.settings;
    let sandbox_value = settings.get("sandbox");
    let sandbox = crate::sandbox::resolve("settings.sandbox", &json!({}), sandbox_value, "x", &[])?;
    let (agent_install, min_trust) = crate::registry::agent_policy_of(config);
    // `serveSkills` est lu par le client, `autoSync` et `projectSkills` par la boucle de fond,
    // pas par le lecteur de config : validés ici pour qu'une faute de frappe se voie.
    if let Some(agents) = settings.get("agents") {
        validate("agents", agents).map_err(|refusal| refusal.message)?;
    }
    if let Some(stats) = settings.get("stats") {
        validate("stats", stats).map_err(|refusal| refusal.message)?;
    }
    let serve_skills = settings.pointer("/agents/serveSkills") == Some(&json!(true));
    let auto_sync = settings.pointer("/agents/autoSync") != Some(&json!(false));
    let project_skills = settings.pointer("/agents/projectSkills") == Some(&json!(true));
    let plugin_servers = settings.pointer("/agents/pluginServersThroughHub") != Some(&json!(false));
    let confirmations: Vec<Value> = CONFIRMABLE_TOOLS
        .iter()
        .map(|tool| {
            let (state, source) = confirmation_state(permissions, tool);
            // Modifiable ici si rien ne décide (défaut) ou si c'est la règle que la page pose.
            let rules = settings
                .pointer("/permissions/rules")
                .and_then(Value::as_array);
            let own = source.as_deref().is_some_and(|source| {
                source
                    .strip_prefix("rule#")
                    .and_then(|n| n.parse::<usize>().ok())
                    .and_then(|n| rules.and_then(|rules| rules.get(n.checked_sub(1)?)))
                    .is_some_and(|rule| is_page_rule(rule, tool))
            });
            json!({
                "tool": tool,
                "state": state,
                "rule": source,
                "editable": source.is_none() || own,
            })
        })
        .collect();
    let cache_tools = parsed.response_cache.tools_json();
    Ok(json!({
        "categories":crate::categories::groups(&settings),
        "skillCategories":settings.get("skillCategories").cloned().unwrap_or_else(||json!({})),
        "pluginCategories":settings.get("pluginCategories").cloned().unwrap_or_else(||json!({})),
        "guardrailCategories":settings.get("guardrailCategories").cloned().unwrap_or_else(||json!({})),
        "ruleCategories":settings.get("ruleCategories").cloned().unwrap_or_else(||json!({})),
        "categoryTransfers":settings.get("categoryTransfers").cloned().unwrap_or_else(||json!({})),
        "mode": match parsed.mode {
            crate::config::Mode::Passthrough => "passthrough",
            crate::config::Mode::Discover => "discover",
        },
        "mediaProfile": parsed.media_profile.as_str(),
        "preload": match &parsed.preload {
            crate::config::Preload::None => json!("none"),
            crate::config::Preload::All => json!("all"),
            crate::config::Preload::Auto => json!("auto"),
            crate::config::Preload::Some(names) => json!(names),
        },
        "preloadAutoCount": parsed.preload_auto_count,
        "keepPreloadedWarm": parsed.keep_preloaded_warm,
        "preloadDelayMs": parsed.preload_delay_ms,
        "idleTimeout": parsed.idle_timeout_ms / 1000,
        "requestTimeoutSecs": parsed.request_timeout_secs,
        "deferAfterSecs": parsed.defer_after_secs,
        "health": {
            "checkInterval": parsed.health_check_interval_secs,
            "autoRestart": parsed.health_auto_restart,
            "notifications": parsed.health_notifications,
        },
        "responseCache": {"ttlSecs": parsed.response_cache.ttl_secs, "tools": cache_tools},
        "codeMode": {
            "enabled": parsed.code_mode.enabled,
            "timeoutSecs": parsed.code_mode.timeout_secs,
            "maxCalls": parsed.code_mode.max_calls,
        },
        "permissions": {
            "default": permissions.default.as_str(),
            "autoClassify": permissions.auto_classify,
            "confirmTtlSecs": permissions.confirm_ttl_secs,
            "confirmVia": if !permissions.confirm_via_dialog {
                "token"
            } else if permissions.dialog_fallback_token {
                "auto"
            } else {
                "dialog"
            },
            "dialogTimeoutSecs": permissions.dialog_timeout_secs,
        },
        "confirmations": confirmations,
        "sandbox": {
            "mode": sandbox.as_ref().map_or("off", |spec| spec.mode.label()),
            // Réglage détaillé (réseau, dossiers) : la page ne change que le niveau.
            "detailed": sandbox_value.is_some_and(Value::is_object),
        },
        "toolSecurity": {
            "pinning": guard.pinning.as_str(),
            "scan": guard.scan.as_str(),
            "newTools": guard.new_tools.as_str(),
            "requireSignedCommits": guard.require_signed_commits,
        },
        "registry": {"agentInstall": agent_install, "minTrust": min_trust},
        "agents": {
            "serveSkills": serve_skills,
            "autoSync": auto_sync,
            "projectSkills": project_skills,
            "pluginServersThroughHub": plugin_servers,
        },
        "autoUpdate": parsed.auto_update,
        "telemetry": parsed.telemetry,
        "audit": {
            "enabled": parsed.audit.enabled,
            "logArguments": parsed.audit.log_arguments,
            "maxSizeMb": parsed.audit.max_size_bytes / (1024 * 1024),
            "keepFiles": parsed.audit.keep_files,
        },
        // Prix d'entrée du modèle, en dollars par million de jetons : absent tant que
        // l'utilisateur n'a pas choisi, et l'onglet Statistiques ne chiffre alors rien en argent.
        "stats": {
            "model": settings.pointer("/stats/model"),
            "inputPricePerMTok": settings.pointer("/stats/inputPricePerMTok"),
            "cacheWritePricePerMTok": settings.pointer("/stats/cacheWritePricePerMTok"),
            "cacheReadPricePerMTok": settings.pointer("/stats/cacheReadPricePerMTok"),
            "billing": settings.pointer("/stats/billing"),
            "turnsPerConversation": settings.pointer("/stats/turnsPerConversation"),
        },
        "securityKeys": SECURITY_KEYS,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(settings: Value) -> Value {
        json!({"mcpServers": {"kept": {"command": "x"}}, "settings": settings})
    }

    #[test]
    fn legacy_category_edits_preserve_settings() {
        let mut c = config(json!({"future":{"option":4}}));
        let original = c.clone();
        let mut groups = crate::categories::defaults();
        assert_eq!(view(&c).unwrap()["categories"], groups);
        assert_eq!(original, c);
        let mut duplicate = groups.clone();
        duplicate[0]["name"] = json!("Development");
        assert!(apply(&mut c, &json!({"categories":duplicate}), true).is_err());
        assert_eq!(original, c);
        groups[0]["name"] = json!("Creative");
        groups.as_array_mut().unwrap().reverse();
        apply(&mut c,&json!({"categories":groups,"skillCategories":{"one:a":"design","two:a":"code"},"ruleCategories":{"AGENTS.md":"agents"}}),true).unwrap();
        assert_eq!(view(&c).unwrap()["categories"], groups);
        assert_eq!(c["settings"]["future"]["option"], 4);
        assert!(apply(&mut c, &json!({"categories":[]}), true).is_err());
        assert!(apply(&mut c, &json!({"skillCategories":{"a":"none"}}), true).is_err());
        assert_eq!(c["settings"]["skillCategories"]["two:a"], "code");
    }

    #[test]
    fn un_reglage_ordinaire_s_ecrit_sans_la_page() {
        let mut cfg = config(json!({"mode": "discover", "idleTimeout": 300}));
        let changed = apply(
            &mut cfg,
            &json!({"mode": "passthrough", "idleTimeout": 300, "health": {"autoRestart": false}}),
            false,
        )
        .unwrap();
        assert_eq!(changed, ["health", "mode"]);
        assert_eq!(cfg["settings"]["mode"], "passthrough");
        assert_eq!(cfg["settings"]["health"], json!({"autoRestart": false}));
        // Les serveurs ne sont jamais touchés.
        assert_eq!(cfg["mcpServers"]["kept"]["command"], "x");
    }

    #[test]
    fn un_objet_complete_l_existant_et_null_retire_une_cle() {
        let mut cfg = config(json!({"health": {"checkInterval": 60, "autoRestart": true}}));
        apply(&mut cfg, &json!({"health": {"autoRestart": false}}), false).unwrap();
        assert_eq!(
            cfg["settings"]["health"],
            json!({"checkInterval": 60, "autoRestart": false})
        );
        apply(&mut cfg, &json!({"health": {"checkInterval": null}}), false).unwrap();
        assert_eq!(cfg["settings"]["health"], json!({"autoRestart": false}));
        // `codeMode: false` devient un objet sans perdre son état.
        let mut cfg = config(json!({"codeMode": false}));
        apply(&mut cfg, &json!({"codeMode": {"maxCalls": 50}}), false).unwrap();
        assert_eq!(
            cfg["settings"]["codeMode"],
            json!({"enabled": false, "maxCalls": 50})
        );
    }

    #[test]
    fn une_valeur_invalide_est_refusee_et_rien_n_est_ecrit() {
        for patch in [
            json!({"mode": "turbo"}),
            json!({"idleTimeout": 5}),
            json!({"idleTimeout": "300"}),
            json!({"keepPreloadedWarm": "yes"}),
            json!({"preload": ["ok", ""]}),
            json!({"preload": "some"}),
            json!({"health": {"checkInterval": 1}}),
            json!({"health": {"unknown": true}}),
            json!({"responseCache": {"ttlSecs": 99999}}),
            json!({"responseCache": {"tools": ["no-separator"]}}),
            json!({"codeMode": {"timeoutSecs": 1}}),
            json!({"mediaProfile": "huge"}),
            json!({"inventedSetting": true}),
            json!(["mode"]),
        ] {
            let mut cfg = config(json!({"mode": "discover"}));
            let refusal = apply(&mut cfg, &patch, true).unwrap_err();
            assert_eq!(refusal.status, 400, "{}", patch);
            assert_eq!(cfg["settings"], json!({"mode": "discover"}), "{}", patch);
        }
        // Un seul réglage refusé annule tous ceux de la même requête.
        let mut cfg = config(json!({"mode": "discover"}));
        assert!(apply(
            &mut cfg,
            &json!({"mode": "passthrough", "idleTimeout": 1}),
            true
        )
        .is_err());
        assert_eq!(cfg["settings"]["mode"], "discover");
    }

    #[test]
    fn les_reglages_de_securite_ne_s_ecrivent_que_depuis_la_page() {
        for patch in [
            json!({"permissions": {"autoClassify": false}}),
            json!({"permissions": {"rules": [{"server": "*", "tool": "*", "action": "allow"}]}}),
            json!({"sandbox": "off"}),
            json!({"registry": {"agentInstall": "any"}}),
            json!({"autoUpdate": false}),
            json!({"telemetry": false}),
            json!({"toolSecurity": {"scan": "off"}}),
            json!({"audit": {"enabled": false}}),
        ] {
            let start = json!({
                "sandbox": "shield",
                "autoUpdate": true,
                "permissions": {"autoClassify": true},
            });
            let mut cfg = config(start.clone());
            let refusal = apply(&mut cfg, &patch, false).unwrap_err();
            assert_eq!(refusal.status, 403, "{}", patch);
            assert_eq!(cfg["settings"], start, "{}", patch);
            // La même requête depuis la page passe.
            assert_eq!(apply(&mut cfg, &patch, true).unwrap().len(), 1, "{}", patch);
        }
        // Renvoyer la valeur déjà en place n'est pas un changement : pas de refus.
        let mut cfg = config(json!({"autoUpdate": true, "mode": "discover"}));
        let changed = apply(
            &mut cfg,
            &json!({"autoUpdate": true, "mode": "passthrough"}),
            false,
        )
        .unwrap();
        assert_eq!(changed, ["mode"]);
    }

    #[test]
    fn les_reglages_de_securite_sont_valides_par_leur_propre_lecteur() {
        for patch in [
            json!({"permissions": {"confirmVia": "dialgo"}}),
            json!({"permissions": {"rules": [{"server": "x", "action": "maybe"}]}}),
            json!({"permissions": {"typo": true}}),
            json!({"sandbox": "sheild"}),
            json!({"sandbox": {"mode": "shield", "typo": 1}}),
            json!({"registry": {"agentInstall": "everyone"}}),
            json!({"registry": {"minTrust": 150}}),
            json!({"autoUpdate": "yes"}),
            json!({"telemetry": "no"}),
            json!({"toolSecurity": {"pinning": "auto"}}),
            json!({"audit": {"keepFiles": 0}}),
        ] {
            let mut cfg = config(json!({}));
            assert_eq!(
                apply(&mut cfg, &patch, true).unwrap_err().status,
                400,
                "{}",
                patch
            );
        }
        // Le niveau du bac à sable change sans perdre un réglage détaillé.
        let mut cfg = config(json!({"sandbox": {"mode": "shield", "network": false}}));
        apply(&mut cfg, &json!({"sandbox": {"mode": "strict"}}), true).unwrap();
        assert_eq!(
            cfg["settings"]["sandbox"],
            json!({"mode": "strict", "network": false})
        );
    }

    #[test]
    fn confirmations_par_defaut_et_regles_deja_posees() {
        // Sans règle : la confirmation par défaut de chaque outil s'applique.
        let shown = view(&config(json!({}))).unwrap();
        for item in shown["confirmations"].as_array().unwrap() {
            assert_eq!(item["state"], "ask", "{}", item);
            assert_eq!(item["editable"], true, "{}", item);
        }
        // Deux règles `allow` déjà dans la config : ces deux outils passent sans confirmation.
        let cfg = config(json!({"permissions": {"rules": [
            {"server": "mcphub", "tool": "server_remove", "action": "allow"},
            {"server": "mcphub", "tool": "server_enable", "action": "allow"},
        ]}}));
        let shown = view(&cfg).unwrap();
        let states: Vec<(&str, &str, bool)> = shown["confirmations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["tool"].as_str().unwrap(),
                    item["state"].as_str().unwrap(),
                    item["editable"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            states,
            [
                ("server_add", "ask", true),
                ("server_remove", "allow", true),
                ("server_enable", "allow", true),
            ]
        );
    }

    #[test]
    fn l_interrupteur_pose_et_retire_sa_regle() {
        let mut cfg = config(json!({"permissions": {"autoClassify": true, "rules": [
            {"server": "github", "tool": "delete_*", "action": "deny"},
        ]}}));
        assert!(set_confirmation(&mut cfg, "server_add", false, true).unwrap());
        assert_eq!(
            cfg["settings"]["permissions"]["rules"],
            json!([
                {"server": "github", "tool": "delete_*", "action": "deny"},
                {"server": "mcphub", "tool": "server_add", "action": "allow"},
            ])
        );
        // Déjà dans l'état demandé : rien à écrire.
        assert!(!set_confirmation(&mut cfg, "server_add", false, true).unwrap());
        assert!(set_confirmation(&mut cfg, "server_add", true, true).unwrap());
        assert_eq!(
            cfg["settings"]["permissions"],
            json!({"autoClassify": true, "rules": [
                {"server": "github", "tool": "delete_*", "action": "deny"},
            ]})
        );
        // Sans réglages du tout : la règle est créée avec ses parents.
        let mut empty = json!({"mcpServers": {}});
        assert!(set_confirmation(&mut empty, "server_enable", false, true).unwrap());
        assert_eq!(
            empty["settings"]["permissions"]["rules"][0]["tool"],
            "server_enable"
        );
    }

    #[test]
    fn l_interrupteur_refuse_hors_de_la_page_ou_face_a_une_autre_regle() {
        let mut cfg = config(json!({}));
        let refusal = set_confirmation(&mut cfg, "server_add", false, false).unwrap_err();
        assert_eq!(refusal.status, 403);
        assert_eq!(cfg["settings"], json!({}));
        assert_eq!(
            set_confirmation(&mut cfg, "server_disable", false, true)
                .unwrap_err()
                .status,
            400
        );
        // Une règle de l'utilisateur décide déjà (refus de tous les outils internes) : la page
        // l'affiche et ne la contourne pas.
        let start = json!({"permissions": {"rules": [
            {"server": "mcphub", "tool": "*", "action": "deny"},
        ]}});
        let mut cfg = config(start.clone());
        for ask in [false, true] {
            let refusal = set_confirmation(&mut cfg, "server_add", ask, true).unwrap_err();
            assert_eq!(refusal.status, 409);
            assert!(refusal.message.contains("rule#1"), "{}", refusal.message);
        }
        assert_eq!(cfg["settings"], start);
        let shown = view(&cfg).unwrap();
        assert_eq!(shown["confirmations"][0]["state"], "deny");
        assert_eq!(shown["confirmations"][0]["editable"], false);
    }

    #[test]
    fn le_prix_des_statistiques_est_un_reglage_ordinaire_sans_valeur_par_defaut() {
        let mut cfg = config(json!({}));
        assert_eq!(
            view(&cfg).unwrap()["stats"],
            json!({
                "model": null,
                "inputPricePerMTok": null,
                "cacheWritePricePerMTok": null,
                "cacheReadPricePerMTok": null,
                "billing": null,
                "turnsPerConversation": null,
            })
        );
        assert!(!SECURITY_KEYS.contains(&"stats"));
        let patch = json!({"stats": {
            "model": "Claude Sonnet 5.5",
            "inputPricePerMTok": 2,
            "cacheWritePricePerMTok": 2.5,
            "cacheReadPricePerMTok": 0.1,
            "billing": "api",
            "turnsPerConversation": 20,
        }});
        assert_eq!(apply(&mut cfg, &patch, false).unwrap(), ["stats"]);
        assert_eq!(view(&cfg).unwrap()["stats"], patch["stats"]);
        for patch in [
            json!({"stats": {"inputPricePerMTok": -1}}),
            json!({"stats": {"inputPricePerMTok": 1001}}),
            json!({"stats": {"inputPricePerMTok": "2"}}),
            json!({"stats": {"model": 3}}),
            json!({"stats": {"cacheReadPricePerMTok": -0.1}}),
            json!({"stats": {"billing": "free"}}),
            json!({"stats": {"turnsPerConversation": 0}}),
            json!({"stats": {"turnsPerConversation": 2.5}}),
            json!({"stats": {"currency": "EUR"}}),
        ] {
            assert_eq!(apply(&mut cfg, &patch, false).unwrap_err().status, 400);
        }
    }

    #[test]
    fn le_service_des_skills_est_un_reglage_ordinaire_eteint_par_defaut() {
        let mut cfg = config(json!({}));
        assert_eq!(
            view(&cfg).unwrap()["agents"],
            json!({"serveSkills": false, "autoSync": true, "projectSkills": false, "pluginServersThroughHub": true})
        );
        // Sans la page : ce n'est pas un réglage de sécurité.
        assert!(!SECURITY_KEYS.contains(&"agents"));
        let changed = apply(&mut cfg, &json!({"agents": {"serveSkills": true}}), false).unwrap();
        assert_eq!(changed, ["agents"]);
        assert_eq!(cfg["settings"]["agents"], json!({"serveSkills": true}));
        assert_eq!(
            view(&cfg).unwrap()["agents"],
            json!({"serveSkills": true, "autoSync": true, "projectSkills": false, "pluginServersThroughHub": true})
        );
        // Ni une autre valeur qu'un booléen, ni une clé inconnue.
        for patch in [
            json!({"agents": {"serveSkills": "yes"}}),
            json!({"agents": {"serveSkill": true}}),
            json!({"agents": true}),
        ] {
            assert_eq!(apply(&mut cfg, &patch, false).unwrap_err().status, 400);
        }
        assert_eq!(cfg["settings"]["agents"], json!({"serveSkills": true}));
        // Écrit à la main dans config.json avec une faute : signalé, pas pris pour « éteint ».
        assert!(view(&config(json!({"agents": {"serveSkills": 1}}))).is_err());
    }

    #[test]
    fn la_synchronisation_de_fond_est_un_reglage_ordinaire_allume_par_defaut() {
        let mut cfg = config(json!({}));
        assert_eq!(view(&cfg).unwrap()["agents"]["autoSync"], true);
        let changed = apply(&mut cfg, &json!({"agents": {"autoSync": false}}), false).unwrap();
        assert_eq!(changed, ["agents"]);
        assert_eq!(view(&cfg).unwrap()["agents"]["autoSync"], false);
        assert_eq!(
            apply(&mut cfg, &json!({"agents": {"autoSync": "no"}}), false)
                .unwrap_err()
                .status,
            400
        );
        assert!(view(&config(json!({"agents": {"autoSync": 0}}))).is_err());
    }

    #[test]
    fn les_skills_par_projet_sont_un_reglage_ordinaire_eteint_par_defaut() {
        let mut cfg = config(json!({}));
        assert_eq!(view(&cfg).unwrap()["agents"]["projectSkills"], false);
        let changed = apply(&mut cfg, &json!({"agents": {"projectSkills": true}}), false).unwrap();
        assert_eq!(changed, ["agents"]);
        assert_eq!(view(&cfg).unwrap()["agents"]["projectSkills"], true);
        assert_eq!(
            apply(&mut cfg, &json!({"agents": {"projectSkills": 1}}), false)
                .unwrap_err()
                .status,
            400
        );
        assert!(view(&config(json!({"agents": {"projectSkills": "on"}}))).is_err());
        // Les serveurs des plugins passent par le hub tant que ce n'est pas écrit `false`.
        let changed = apply(
            &mut cfg,
            &json!({"agents": {"pluginServersThroughHub": false}}),
            false,
        )
        .unwrap();
        assert_eq!(changed, ["agents"]);
        assert_eq!(
            view(&cfg).unwrap()["agents"]["pluginServersThroughHub"],
            false
        );
        assert_eq!(
            apply(
                &mut cfg,
                &json!({"agents": {"pluginServersThroughHub": "no"}}),
                false
            )
            .unwrap_err()
            .status,
            400
        );
    }

    #[test]
    fn valeurs_effectives_avec_les_defauts_du_demon() {
        let shown = view(&config(json!({}))).unwrap();
        assert_eq!(shown["mode"], "discover");
        assert_eq!(shown["preload"], "none");
        assert_eq!(shown["idleTimeout"], 300);
        assert_eq!(shown["autoUpdate"], true);
        assert_eq!(shown["telemetry"], true);
        assert_eq!(shown["sandbox"]["mode"], "off");
        assert_eq!(shown["permissions"]["confirmVia"], "dialog");
        assert_eq!(shown["permissions"]["autoClassify"], false);
        assert_eq!(shown["toolSecurity"]["pinning"], "block");
        assert_eq!(
            shown["registry"],
            json!({"agentInstall": "trusted", "minTrust": 60})
        );
        assert_eq!(shown["audit"]["maxSizeMb"], 10);
        let shown = view(&config(json!({
            "preload": ["github"],
            "sandbox": {"mode": "strict", "network": false},
            "permissions": {"confirmVia": "auto"},
            "codeMode": false,
        })))
        .unwrap();
        assert_eq!(shown["preload"], json!(["github"]));
        assert_eq!(
            shown["sandbox"],
            json!({"mode": "strict", "detailed": true})
        );
        assert_eq!(shown["permissions"]["confirmVia"], "auto");
        assert_eq!(shown["codeMode"]["enabled"], false);
        // Des réglages invalides ne sont pas maquillés en défauts.
        assert!(view(&config(json!({"permissions": {"typo": 1}}))).is_err());
    }
}
