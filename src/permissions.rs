//! Permissions par outil : autoriser, demander confirmation, ou bloquer.
//!
//! Configuration dans `~/.McpHub/config.json` :
//!
//! ```json
//! "settings": {
//!   "permissions": {
//!     "default": "allow",
//!     "autoClassify": true,
//!     "confirmTtlSecs": 300,
//!     "rules": [
//!       { "server": "*", "tool": "*delete*", "action": "confirm" },
//!       { "server": "cloudflare", "tool": "*", "action": "confirm", "reason": "prod" },
//!       { "server": "github", "tool": "delete_repository", "action": "deny" }
//!     ]
//!   }
//! }
//! ```
//!
//! - La première règle qui correspond l'emporte (ordre du fichier).
//! - `*` est un joker ; la comparaison ignore la casse.
//! - `autoClassify` : sans règle, un outil au nom destructeur (delete, remove, drop, purge...)
//!   passe en `confirm` au lieu de la valeur `default`.
//!
//! LIMITE IMPORTANTE : `confirm` renvoie le jeton à l'agent IA, qui doit demander l'accord de
//! l'utilisateur avant de rappeler l'outil. Cela protège contre les erreurs d'un agent honnête,
//! pas contre un agent manipulé (injection de prompt) qui rappellerait tout seul. Pour ce qui
//! est critique (suppression de dépôt, base de production, paiements), utiliser `deny`.
//! Une validation hors bande (tableau de bord, notification macOS) est prévue plus tard.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Allow,
    Confirm,
    Deny,
}

impl Action {
    pub fn parse(s: &str) -> Option<Action> {
        match s.trim().to_ascii_lowercase().as_str() {
            "allow" | "autoriser" => Some(Action::Allow),
            "confirm" | "ask" | "confirmer" => Some(Action::Confirm),
            "deny" | "block" | "bloquer" | "refuser" => Some(Action::Deny),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Action::Allow => "allow",
            Action::Confirm => "confirm",
            Action::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub server: String,
    pub tool: String,
    pub action: Action,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PermissionsConfig {
    pub default: Action,
    pub auto_classify: bool,
    pub confirm_ttl_secs: u64,
    pub rules: Vec<Rule>,
    /// `confirm` = fenêtre macOS (seul un humain peut cliquer) ; repli sur le jeton
    /// si aucune interface graphique n'est disponible. `confirmVia: "token"` pour forcer le jeton.
    pub confirm_via_dialog: bool,
    /// `confirmVia: "auto"` : fenêtre, et jeton si aucune interface n'est disponible.
    /// Par défaut (`"dialog"`), pas de fenêtre possible = refus (fermé par défaut).
    pub dialog_fallback_token: bool,
    pub dialog_timeout_secs: u64,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self {
            default: Action::Allow,
            auto_classify: false,
            confirm_ttl_secs: 300,
            rules: Vec::new(),
            confirm_via_dialog: true,
            dialog_fallback_token: false,
            dialog_timeout_secs: 120,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub action: Action,
    /// D'où vient la décision : "rule#N", "auto:destructive" ou "default".
    pub source: String,
    pub reason: Option<String>,
}

impl PermissionsConfig {
    /// Toute valeur ou clé inconnue est une erreur : une règle `deny` ignorée pour une faute de
    /// frappe laisserait passer l'outil qu'elle devait bloquer.
    pub fn from_json(value: &Value) -> Result<PermissionsConfig, String> {
        const KEYS: &[&str] = &[
            "default",
            "autoClassify",
            "confirmTtlSecs",
            "confirmVia",
            "dialogTimeoutSecs",
            "rules",
        ];
        const RULE_KEYS: &[&str] = &["server", "tool", "action", "reason"];
        let obj = value.as_object().ok_or("permissions doit etre un objet")?;
        if let Some(unknown) = obj.keys().find(|k| !KEYS.contains(&k.as_str())) {
            return Err(format!(
                "permissions : cle inconnue \"{}\" ({})",
                unknown,
                KEYS.join(", ")
            ));
        }
        let text = |key: &str| -> Result<Option<&str>, String> {
            match obj.get(key) {
                None => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.as_str())),
                Some(_) => Err(format!("permissions.{} doit etre une chaine", key)),
            }
        };
        let number = |key: &str| -> Result<Option<u64>, String> {
            match obj.get(key) {
                None => Ok(None),
                Some(v) => v
                    .as_u64()
                    .map(Some)
                    .ok_or_else(|| format!("permissions.{} doit etre un entier positif", key)),
            }
        };
        let mut cfg = PermissionsConfig::default();
        if let Some(d) = text("default")? {
            cfg.default = Action::parse(d).ok_or_else(|| {
                format!(
                    "permissions.default invalide \"{}\" (allow, confirm, deny)",
                    d
                )
            })?;
        }
        match obj.get("autoClassify") {
            None => {}
            Some(Value::Bool(a)) => cfg.auto_classify = *a,
            Some(_) => return Err("permissions.autoClassify doit etre true ou false".into()),
        }
        if let Some(t) = number("confirmTtlSecs")? {
            cfg.confirm_ttl_secs = t.clamp(30, 3600);
        }
        if let Some(v) = text("confirmVia")? {
            match v.to_ascii_lowercase().as_str() {
                "dialog" => {}
                "token" => cfg.confirm_via_dialog = false,
                "auto" => cfg.dialog_fallback_token = true,
                _ => {
                    return Err(format!(
                        "permissions.confirmVia invalide \"{}\" (dialog, auto, token)",
                        v
                    ))
                }
            }
        }
        if let Some(t) = number("dialogTimeoutSecs")? {
            cfg.dialog_timeout_secs = t.clamp(10, 600);
        }
        let rules = match obj.get("rules") {
            None => &[][..],
            Some(Value::Array(rules)) => rules.as_slice(),
            Some(_) => return Err("permissions.rules doit etre une liste".into()),
        };
        for (i, r) in rules.iter().enumerate() {
            let n = i + 1;
            let rule = r
                .as_object()
                .ok_or_else(|| format!("permissions : regle #{} doit etre un objet", n))?;
            if let Some(unknown) = rule.keys().find(|k| !RULE_KEYS.contains(&k.as_str())) {
                return Err(format!(
                    "permissions : regle #{}, cle inconnue \"{}\" ({})",
                    n,
                    unknown,
                    RULE_KEYS.join(", ")
                ));
            }
            let field = |key: &str| -> Result<Option<String>, String> {
                match rule.get(key) {
                    None => Ok(None),
                    Some(Value::String(s)) => Ok(Some(s.clone())),
                    Some(_) => Err(format!(
                        "permissions : regle #{}, {} doit etre une chaine",
                        n, key
                    )),
                }
            };
            let action_text = field("action")?
                .ok_or_else(|| format!("permissions : regle #{} sans action", n))?;
            let action = Action::parse(&action_text).ok_or_else(|| {
                format!(
                    "permissions : regle #{}, action invalide \"{}\" (allow, confirm, deny)",
                    n, action_text
                )
            })?;
            cfg.rules.push(Rule {
                server: field("server")?.unwrap_or_else(|| "*".into()),
                tool: field("tool")?.unwrap_or_else(|| "*".into()),
                action,
                reason: field("reason")?,
            });
        }
        Ok(cfg)
    }

    /// Première règle explicite qui correspond, sans repli sur `autoClassify` ni `default`.
    pub fn rule_for(&self, server: &str, tool: &str) -> Option<Decision> {
        self.rules.iter().enumerate().find_map(|(i, rule)| {
            (glob_match(&rule.server, server) && glob_match(&rule.tool, tool)).then(|| Decision {
                action: rule.action,
                source: format!("rule#{}", i + 1),
                reason: rule.reason.clone(),
            })
        })
    }

    /// Vrai si aucun outil du serveur ne peut être appelé : la première règle qui vise le
    /// serveur sans être un refus laisse passer au moins un outil ; un refus sur tous les
    /// outils (`*`) atteint avant ferme tout ; sinon c'est `default` qui tranche.
    pub fn denies_server(&self, server: &str) -> bool {
        for rule in self
            .rules
            .iter()
            .filter(|rule| glob_match(&rule.server, server))
        {
            if rule.action != Action::Deny {
                return false;
            }
            if !rule.tool.is_empty() && rule.tool.chars().all(|c| c == '*') {
                return true;
            }
        }
        self.default == Action::Deny
    }

    pub fn decide(&self, server: &str, tool: &str) -> Decision {
        self.decide_with(server, tool, false)
    }

    /// Comme `decide`, en tenant compte de l'annotation MCP `destructiveHint` déclarée par
    /// le serveur. Une annotation ne peut que durcir la décision (jamais l'assouplir) :
    /// `readOnlyHint` est déclaratif et ne doit pas permettre de contourner une règle.
    pub fn decide_with(&self, server: &str, tool: &str, declared_destructive: bool) -> Decision {
        if let Some(decision) = self.rule_for(server, tool) {
            return decision;
        }
        if self.auto_classify && is_destructive(tool) && self.default != Action::Deny {
            return Decision {
                action: Action::Confirm,
                source: "auto:destructive".into(),
                reason: Some("nom d'outil destructeur".into()),
            };
        }
        if self.auto_classify && declared_destructive && self.default != Action::Deny {
            return Decision {
                action: Action::Confirm,
                source: "auto:annotation".into(),
                reason: Some("le serveur declare cet outil destructeur (destructiveHint)".into()),
            };
        }
        Decision {
            action: self.default,
            source: "default".into(),
            reason: None,
        }
    }
}

/// Joker `*` (n'importe quelle suite de caractères), insensible à la casse.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == t[ti] || p[pi] == '?') {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

const DESTRUCTIVE_WORDS: &[&str] = &[
    "delete",
    "remove",
    "rm",
    "destroy",
    "drop",
    "purge",
    "wipe",
    "erase",
    "truncate",
    "revoke",
    "terminate",
    "kill",
    "uninstall",
    "reset",
    "unlink",
    "overwrite",
    "deprovision",
    "suspend",
];

/// Découpe le nom (snake_case, kebab-case, camelCase, points) et cherche un verbe destructeur.
pub fn is_destructive(tool: &str) -> bool {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for c in tool.chars() {
        if c == '_' || c == '-' || c == '.' || c == '/' || c == ' ' {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            prev_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && prev_lower && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        current.push(c.to_ascii_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
        .iter()
        .any(|w| DESTRUCTIVE_WORDS.contains(&w.as_str()))
}

// ---------------------------------------------------------------------------
// Jetons de confirmation : un jeton = un appel précis (serveur, outil, arguments),
// usage unique, durée limitée.
// ---------------------------------------------------------------------------

pub struct ConfirmStore {
    pending: Mutex<HashMap<String, (String, Instant)>>,
}

impl ConfirmStore {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// `None` si le système ne fournit pas d'aléa : aucun jeton devinable n'est émis.
    pub fn issue(&self, fingerprint: &str, ttl_secs: u64) -> Option<String> {
        let token = random_token()?;
        let expires = Instant::now() + Duration::from_secs(ttl_secs);
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, (_, exp)| *exp > now);
        map.insert(token.clone(), (fingerprint.to_string(), expires));
        Some(token)
    }

    /// Consomme le jeton s'il est valide pour exactement cet appel.
    pub fn consume(&self, token: &str, fingerprint: &str) -> bool {
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(token) {
            Some((fp, exp)) if fp == fingerprint && *exp > Instant::now() => {
                map.remove(token);
                true
            }
            Some((_, exp)) if *exp <= Instant::now() => {
                map.remove(token);
                false
            }
            _ => false,
        }
    }
}

/// Stable call fingerprint with recursively sorted JSON keys, independent of
/// `serde_json/preserve_order`.
pub fn fingerprint(server: &str, tool: &str, arguments: &Value) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}",
        server.to_lowercase(),
        tool,
        crate::util::canonical_json(arguments)
    )
}

/// 16 octets de /dev/urandom en hexadécimal. Illisible : `None` (échec fermé), jamais un jeton
/// déduit de l'heure ou du pid, qui se devinerait.
fn random_token() -> Option<String> {
    use std::io::Read;
    let mut buf = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .ok()?;
    Some(buf.iter().map(|b| format!("{:02x}", b)).collect())
}

/// `McpHub policy test SERVEUR OUTIL` : affiche la décision sans rien appeler.
pub fn run_cli(args: &[String], cfg: &PermissionsConfig) {
    match (args.first().map(|s| s.as_str()), args.get(1), args.get(2)) {
        (Some("test"), Some(server), Some(tool)) => {
            let d = cfg.decide(server, tool);
            println!(
                "{} / {} -> {} ({}{})",
                server,
                tool,
                d.action.as_str(),
                d.source,
                d.reason.map(|r| format!(", {}", r)).unwrap_or_default()
            );
        }
        (Some("show"), _, _) | (None, _, _) => {
            println!(
                "default={} autoClassify={} confirmTtlSecs={}",
                cfg.default.as_str(),
                cfg.auto_classify,
                cfg.confirm_ttl_secs
            );
            if cfg.rules.is_empty() {
                println!("Aucune regle (settings.permissions.rules).");
            }
            for (i, r) in cfg.rules.iter().enumerate() {
                println!(
                    "  #{} server={} tool={} -> {}{}",
                    i + 1,
                    r.server,
                    r.tool,
                    r.action.as_str(),
                    r.reason
                        .as_ref()
                        .map(|x| format!(" ({})", x))
                        .unwrap_or_default()
                );
            }
        }
        _ => eprintln!("Usage: McpHub policy [show] | McpHub policy test SERVEUR OUTIL"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serveur_entierement_interdit() {
        let cfg = PermissionsConfig::from_json(&json!({
            "rules": [
                { "server": "ferme", "tool": "*", "action": "deny" },
                { "server": "partiel", "tool": "delete_*", "action": "deny" },
                { "server": "lecture", "tool": "read_*", "action": "allow" },
                { "server": "lecture", "tool": "*", "action": "deny" }
            ]
        }))
        .unwrap();
        assert!(cfg.denies_server("ferme"));
        assert!(cfg.denies_server("FERME"));
        assert!(!cfg.denies_server("partiel"));
        assert!(!cfg.denies_server("lecture"));
        assert!(!cfg.denies_server("autre"));

        let tout_refuse = PermissionsConfig {
            default: Action::Deny,
            ..cfg.clone()
        };
        assert!(tout_refuse.denies_server("autre"));
        assert!(tout_refuse.denies_server("partiel"));
        assert!(!tout_refuse.denies_server("lecture"));
    }

    #[test]
    fn glob() {
        assert!(glob_match("*", "anything"));
        assert!(glob_match("*delete*", "github_delete_repo"));
        assert!(glob_match("GitHub", "github"));
        assert!(glob_match("list_*", "list_issues"));
        assert!(!glob_match("list_*", "get_list"));
        assert!(glob_match("a*b*c", "axxbyyc"));
        assert!(!glob_match("a*b*c", "axxbyy"));
    }

    #[test]
    fn destructive_detection() {
        assert!(is_destructive("delete_repository"));
        assert!(is_destructive("deleteFile"));
        assert!(is_destructive("dns-records-remove"));
        assert!(is_destructive("purge_cache"));
        assert!(!is_destructive("list_deleted_items"));
        assert!(!is_destructive("get_issue"));
        assert!(!is_destructive("format_document"));
    }

    #[test]
    fn annotation_durcit_mais_n_assouplit_pas() {
        let mut cfg = PermissionsConfig {
            auto_classify: true,
            ..Default::default()
        };
        let d = cfg.decide_with("srv", "apply_changes", true);
        assert_eq!(d.action, Action::Confirm);
        assert_eq!(d.source, "auto:annotation");
        assert_eq!(
            cfg.decide_with("srv", "apply_changes", false).action,
            Action::Allow
        );
        // Une regle explicite reste prioritaire.
        cfg.rules.push(Rule {
            server: "srv".into(),
            tool: "apply_*".into(),
            action: Action::Allow,
            reason: None,
        });
        assert_eq!(
            cfg.decide_with("srv", "apply_changes", true).action,
            Action::Allow
        );
        // Sans auto_classify, pas d'effet.
        let cfg2 = PermissionsConfig::default();
        assert_eq!(cfg2.decide_with("srv", "x", true).action, Action::Allow);
    }

    #[test]
    fn first_rule_wins_then_auto_then_default() {
        let cfg = PermissionsConfig::from_json(&json!({
            "default": "allow",
            "autoClassify": true,
            "rules": [
                { "server": "github", "tool": "delete_repository", "action": "deny" },
                { "server": "cloudflare", "tool": "*", "action": "confirm", "reason": "prod" },
                { "server": "*", "tool": "list_*", "action": "allow" }
            ]
        }))
        .expect("permissions valides");
        assert_eq!(
            cfg.decide("github", "delete_repository").action,
            Action::Deny
        );
        let d = cfg.decide("Cloudflare", "list_zones");
        assert_eq!(d.action, Action::Confirm);
        assert_eq!(d.source, "rule#2");
        assert_eq!(cfg.decide("supabase", "drop_table").action, Action::Confirm);
        assert_eq!(
            cfg.decide("supabase", "drop_table").source,
            "auto:destructive"
        );
        assert_eq!(cfg.decide("supabase", "list_tables").action, Action::Allow);
        assert_eq!(cfg.decide("supabase", "execute_sql").action, Action::Allow);
    }

    #[test]
    fn invalid_settings_are_rejected_instead_of_silently_allowing() {
        for invalid in [
            json!({ "rules": [{ "server": "x", "action": "maybe" }] }),
            json!({ "rules": [{ "server": "x", "tool": "*", "acton": "deny" }] }),
            json!({ "rules": [{ "server": "x" }] }),
            json!({ "default": "dney" }),
            json!({ "rule": [{ "server": "x", "action": "deny" }] }),
            json!({ "confirmVia": "dialgo" }),
            json!({ "autoClassify": "yes" }),
            json!({ "rules": { "server": "x", "action": "deny" } }),
        ] {
            assert!(
                PermissionsConfig::from_json(&invalid).is_err(),
                "accepte : {}",
                invalid
            );
        }
        let cfg = PermissionsConfig::from_json(&json!({})).expect("objet vide valide");
        assert_eq!(cfg.default, Action::Allow);
        assert!(!cfg.auto_classify);
    }

    #[test]
    fn tokens_are_single_use_and_bound_to_the_call() {
        let store = ConfirmStore::new();
        let fp = fingerprint(
            "github",
            "delete_repo",
            &json!({"name": "x", "nested": {"z": 2, "a": 1}, "a": 1}),
        );
        let same = fingerprint(
            "GitHub",
            "delete_repo",
            &json!({"a": 1, "nested": {"a": 1, "z": 2}, "name": "x"}),
        );
        assert_eq!(fp, same);
        let other = fingerprint(
            "github",
            "delete_repo",
            &json!({"name": "y", "nested": {"z": 2, "a": 1}, "a": 1}),
        );
        let token = store.issue(&fp, 300).expect("alea du systeme");
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!store.consume(&token, &other));
        assert!(store.consume(&token, &fp));
        assert!(!store.consume(&token, &fp));
    }
}
