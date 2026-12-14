//! Coffre pour les serveurs isolés.
//!
//! Le bac à sable cache `~/.McpHub` et interdit `/usr/bin/security` : un serveur isolé qui lance
//! `McpHub vault set` n'écrit rien. Un serveur qui récupère un secret affiché une seule fois (un
//! jeton créé dans une page, par exemple) doit pourtant pouvoir le ranger sans que l'agent le voie.
//!
//! Ici c'est McpHub, hors bac à sable, qui l'écrit pour le compte du serveur, d'après une liste
//! fermée de noms écrite par l'utilisateur dans la config de ce serveur :
//!
//! ```json
//! "vaultWrite": ["CLOUDFLARE_*", "GITHUB_TOKEN_*", "acme/STRIPE_*"]
//! ```
//!
//! Le serveur demande `com.soflution.mcphub/vault` avec `{"name": "...", "value": "...",
//! "tenant": "..."}`. Le nom doit correspondre à un motif de la liste (`tenant/NOM` pour le coffre
//! d'un tenant). Un secret qui existe déjà n'est jamais remplacé : un serveur ne peut pas changer
//! un jeton dont d'autres serveurs se servent. Chaque demande va au journal d'audit, sans la valeur.
//!
//! La lecture suit la même règle, avec sa propre liste (`"vaultRead": ["CF_UPDATE_TOKEN_*"]`) : le
//! serveur demande `com.soflution.mcphub/vault/read` avec `{"name": "...", "tenant": "..."}` et
//! reçoit `{"value": "..."}`, pour taper ce secret dans une page sans que l'agent le voie. McpHub ne
//! rend que les noms de la liste ; chaque lecture va au journal d'audit, sans la valeur.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::vault::Scope;

/// Requête d'un serveur local à McpHub : ranger un secret dans le coffre.
pub const VAULT_METHOD: &str = "com.soflution.mcphub/vault";
/// Requête d'un serveur local à McpHub : relire un secret du coffre.
pub const VAULT_READ_METHOD: &str = "com.soflution.mcphub/vault/read";

/// Partie fixe minimale d'un motif : `*` ou `A*` laisseraient écrire presque n'importe quel nom.
const MIN_FIXED_PREFIX: usize = 3;
/// Écritures par serveur et par minute.
const MAX_WRITES_PER_MINUTE: usize = 10;
/// Lectures par serveur et par minute.
const MAX_READS_PER_MINUTE: usize = 20;
/// Taille maximale d'une valeur (un jeton, une clé d'API).
const MAX_VALUE_CHARS: usize = 8192;

/// Un motif de `vaultWrite` : le coffre visé et le nom, exact ou terminé par `*`.
#[derive(Debug, Clone, PartialEq)]
pub struct NamePattern {
    tenant: Option<String>,
    fixed: String,
    any_suffix: bool,
}

impl NamePattern {
    fn matches(&self, tenant: Option<&str>, name: &str) -> bool {
        self.tenant.as_deref() == tenant
            && if self.any_suffix {
                name.starts_with(&self.fixed)
            } else {
                name == self.fixed
            }
    }

    pub fn text(&self) -> String {
        format!(
            "{}{}{}",
            self.tenant
                .as_deref()
                .map(|t| format!("{}/", t))
                .unwrap_or_default(),
            self.fixed,
            if self.any_suffix { "*" } else { "" }
        )
    }
}

/// Lit `vaultWrite` : une liste de motifs `NOM`, `PREFIXE_*` ou `tenant/PREFIXE_*`.
pub fn parse(server: &str, value: Option<&Value>) -> Result<Vec<NamePattern>, String> {
    parse_list(server, "vaultWrite", value)
}

/// Lit `vaultRead` : les noms que ce serveur peut relire, mêmes motifs que `vaultWrite`.
pub fn parse_read(server: &str, value: Option<&Value>) -> Result<Vec<NamePattern>, String> {
    parse_list(server, "vaultRead", value)
}

fn parse_list(server: &str, key: &str, value: Option<&Value>) -> Result<Vec<NamePattern>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| format!("{} : {} doit etre une liste de noms", server, key))?;
    items
        .iter()
        .map(|item| {
            let text = item
                .as_str()
                .ok_or_else(|| format!("{} : {} doit etre une liste de noms", server, key))?;
            let (tenant, rest) = match text.split_once('/') {
                Some((t, rest)) if crate::tenant::is_valid_id(t) => (Some(t.to_string()), rest),
                Some(_) => {
                    return Err(format!(
                        "{} : {} \"{}\" : tenant invalide avant le /",
                        server, key, text
                    ))
                }
                None => (None, text),
            };
            let (fixed, any_suffix) = match rest.strip_suffix('*') {
                Some(fixed) => (fixed, true),
                None => (rest, false),
            };
            if !crate::vault::is_valid_name(fixed) || fixed.len() < MIN_FIXED_PREFIX {
                return Err(format!(
                    "{} : {} \"{}\" : un nom (lettres, chiffres, _) d'au moins {} caracteres, eventuellement suivi de *",
                    server, key, text, MIN_FIXED_PREFIX
                ));
            }
            Ok(NamePattern {
                tenant,
                fixed: fixed.to_string(),
                any_suffix,
            })
        })
        .collect()
}

/// Ce qu'un serveur peut demander, vérifié : le coffre, le nom et la valeur.
#[derive(Debug)]
pub struct Write {
    pub scope: Scope,
    pub name: String,
    pub value: String,
}

/// La demande, contre la liste du serveur. Refusée si un champ manque ou ne correspond pas.
pub fn decide(patterns: &[NamePattern], params: &Value) -> Result<Write, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or("name: the name of the secret is required")?;
    let tenant = match params.get("tenant") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) if crate::tenant::is_valid_id(t) => Some(t.as_str()),
        Some(_) => return Err("tenant: lowercase letters, digits and -".into()),
    };
    let value = params
        .get("value")
        .and_then(Value::as_str)
        .ok_or("value: the secret is required")?;
    if !crate::vault::is_valid_name(name) {
        return Err(format!("name {}: letters, digits and _ only", name));
    }
    if value.is_empty() || value.chars().count() > MAX_VALUE_CHARS {
        return Err(format!(
            "value: 1 to {} characters on one line",
            MAX_VALUE_CHARS
        ));
    }
    if value.contains('\n') || value.contains('\r') {
        return Err("value: 1 line only".into());
    }
    if !patterns.iter().any(|p| p.matches(tenant, name)) {
        let full = tenant
            .map(|t| format!("{}/{}", t, name))
            .unwrap_or(name.to_string());
        return Err(format!(
            "{} is not in this server's \"vaultWrite\" list in the McpHub config ({})",
            full,
            patterns
                .iter()
                .map(NamePattern::text)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(Write {
        scope: tenant
            .map(|t| Scope::Tenant(t.to_string()))
            .unwrap_or(Scope::Hub),
        name: name.to_string(),
        value: value.to_string(),
    })
}

/// Le nom qu'un serveur demande à relire, vérifié contre sa liste `vaultRead`.
pub fn decide_read(patterns: &[NamePattern], params: &Value) -> Result<(Scope, String), String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or("name: the name of the secret is required")?;
    let tenant = match params.get("tenant") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) if crate::tenant::is_valid_id(t) => Some(t.as_str()),
        Some(_) => return Err("tenant: lowercase letters, digits and -".into()),
    };
    if !crate::vault::is_valid_name(name) {
        return Err(format!("name {}: letters, digits and _ only", name));
    }
    if !patterns.iter().any(|p| p.matches(tenant, name)) {
        let full = tenant
            .map(|t| format!("{}/{}", t, name))
            .unwrap_or(name.to_string());
        return Err(format!(
            "{} is not in this server's \"vaultRead\" list in the McpHub config ({})",
            full,
            if patterns.is_empty() {
                "empty: this server may read nothing".to_string()
            } else {
                patterns
                    .iter()
                    .map(NamePattern::text)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
    }
    Ok((
        tenant
            .map(|t| Scope::Tenant(t.to_string()))
            .unwrap_or(Scope::Hub),
        name.to_string(),
    ))
}

/// Le coffre réel (Trousseau), ou un faux en test.
pub trait Backend: Send + Sync {
    fn tenant_known(&self, id: &str) -> bool;
    fn exists(&self, scope: &Scope, name: &str) -> Result<bool, String>;
    fn set(&self, scope: &Scope, name: &str, value: &str) -> Result<(), String>;
    fn get(&self, scope: &Scope, name: &str) -> Result<Option<String>, String>;
}

pub struct Keychain;

impl Backend for Keychain {
    fn tenant_known(&self, id: &str) -> bool {
        crate::tenant::tenant_dir(id).is_dir()
    }
    fn exists(&self, scope: &Scope, name: &str) -> Result<bool, String> {
        Ok(crate::vault::list_names_in(scope).iter().any(|n| n == name)
            || crate::vault::get_in(scope, name)?.is_some())
    }
    fn set(&self, scope: &Scope, name: &str, value: &str) -> Result<(), String> {
        crate::vault::set_in(scope, name, value)
    }
    fn get(&self, scope: &Scope, name: &str) -> Result<Option<String>, String> {
        crate::vault::get_in(scope, name)
    }
}

#[cfg(test)]
fn record(_entry: crate::audit::AuditEntry) {}

#[cfg(not(test))]
fn record(entry: crate::audit::AuditEntry) {
    let config = match crate::config::load_dedicated() {
        crate::config::Dedicated::Valid(config) => config.audit,
        _ => crate::audit::AuditConfig::default(),
    };
    crate::audit::AuditLogger::new(crate::audit::default_path()).record(&config, entry);
}

/// Les listes d'un serveur en marche et ses compteurs d'écritures et de lectures.
pub struct VaultBridge {
    patterns: Vec<NamePattern>,
    read_patterns: Vec<NamePattern>,
    recent: std::sync::Mutex<VecDeque<Instant>>,
    recent_reads: std::sync::Mutex<VecDeque<Instant>>,
}

/// Garde la trace des demandes de la dernière minute : faux quand `max` est atteint.
fn within(recent: &std::sync::Mutex<VecDeque<Instant>>, max: usize, now: Instant) -> bool {
    let mut recent = recent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while recent
        .front()
        .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
    {
        recent.pop_front();
    }
    if recent.len() >= max {
        return false;
    }
    recent.push_back(now);
    true
}

impl VaultBridge {
    pub fn new(patterns: Vec<NamePattern>, read_patterns: Vec<NamePattern>) -> Self {
        Self {
            patterns,
            read_patterns,
            recent: std::sync::Mutex::new(VecDeque::new()),
            recent_reads: std::sync::Mutex::new(VecDeque::new()),
        }
    }

    fn within_limit(&self, now: Instant) -> bool {
        within(&self.recent, MAX_WRITES_PER_MINUTE, now)
    }

    /// Traite `com.soflution.mcphub/vault/read` avec le Trousseau.
    pub async fn handle_read(&self, server: &str, params: &Value) -> Result<Value, (i64, String)> {
        self.handle_read_with(server, params, std::sync::Arc::new(Keychain))
            .await
    }

    /// Même chose avec un coffre donné : la valeur au serveur seul, une ligne d'audit sans elle.
    pub async fn handle_read_with(
        &self,
        server: &str,
        params: &Value,
        backend: std::sync::Arc<dyn Backend>,
    ) -> Result<Value, (i64, String)> {
        let asked_name: String = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .chars()
            .take(128)
            .collect();
        let asked_tenant = params
            .get("tenant")
            .and_then(Value::as_str)
            .map(String::from);
        let mut entry = crate::audit::AuditEntry {
            server: server.to_string(),
            tool: format!("vault-read:{}", asked_name),
            mode: "vault",
            policy: "vaultRead".into(),
            arguments: Some(serde_json::json!({ "name": asked_name, "tenant": asked_tenant })),
            tenant: server.split_once('@').map(|(_, tenant)| tenant.to_string()),
            ..Default::default()
        };
        let decision = decide_read(&self.read_patterns, params)
            .map_err(|reason| (-32602, reason))
            .and_then(|asked| {
                if within(&self.recent_reads, MAX_READS_PER_MINUTE, Instant::now()) {
                    Ok(asked)
                } else {
                    Err((
                        -32000,
                        format!(
                            "too many reads (at most {} per minute for one server)",
                            MAX_READS_PER_MINUTE
                        ),
                    ))
                }
            });
        let outcome = match decision {
            Err((code, reason)) => Err((code, reason)),
            Ok((scope, name)) => {
                let label = match &scope {
                    Scope::Hub => name.clone(),
                    Scope::Tenant(t) => format!("{}/{}", t, name),
                };
                let read = tokio::task::spawn_blocking(move || backend.get(&scope, &name))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                match read {
                    Ok(Some(value)) => Ok((label, value)),
                    Ok(None) => Err((-32602, format!("{} is not in the McpHub vault", label))),
                    Err(error) => Err((-32000, error)),
                }
            }
        };
        let answer = match outcome {
            Ok((label, value)) => {
                entry.decision = "allow";
                entry.status = "ok";
                eprintln!("[McpHub][VAULT] {} : {} relu", server, label);
                Ok(serde_json::json!({ "value": value }))
            }
            Err((code, reason)) => {
                entry.decision = if code == -32000 { "allow" } else { "deny" };
                entry.status = if code == -32000 { "error" } else { "blocked" };
                entry.error = Some(reason.clone());
                eprintln!("[McpHub][VAULT] {} : lecture refusee ({})", server, reason);
                Err((code, reason))
            }
        };
        record(entry);
        answer
    }

    /// Traite `com.soflution.mcphub/vault` avec le Trousseau.
    pub async fn handle(&self, server: &str, params: &Value) -> Result<Value, (i64, String)> {
        self.handle_with(server, params, std::sync::Arc::new(Keychain))
            .await
    }

    /// Même chose avec un coffre donné : la réponse JSON-RPC et une ligne d'audit, sans la valeur.
    pub async fn handle_with(
        &self,
        server: &str,
        params: &Value,
        backend: std::sync::Arc<dyn Backend>,
    ) -> Result<Value, (i64, String)> {
        let asked_name: String = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .chars()
            .take(128)
            .collect();
        let asked_tenant = params
            .get("tenant")
            .and_then(Value::as_str)
            .map(String::from);
        let mut entry = crate::audit::AuditEntry {
            server: server.to_string(),
            tool: format!("vault:{}", asked_name),
            mode: "vault",
            policy: "vaultWrite".into(),
            arguments: Some(serde_json::json!({ "name": asked_name, "tenant": asked_tenant })),
            tenant: server.split_once('@').map(|(_, tenant)| tenant.to_string()),
            ..Default::default()
        };
        let decision = decide(&self.patterns, params)
            .map_err(|reason| (-32602, reason))
            .and_then(|write| {
                if self.within_limit(Instant::now()) {
                    Ok(write)
                } else {
                    Err((
                        -32000,
                        format!(
                            "too many writes (at most {} per minute for one server)",
                            MAX_WRITES_PER_MINUTE
                        ),
                    ))
                }
            });
        let outcome = match decision {
            Err((code, reason)) => {
                entry.decision = "deny";
                entry.status = "blocked";
                entry.error = Some(reason.clone());
                eprintln!("[McpHub][VAULT] {} : refuse ({})", server, reason);
                Err((code, reason))
            }
            Ok(write) => {
                entry.decision = "allow";
                // Le Trousseau passe par des programmes externes : hors du fil asynchrone.
                let stored = tokio::task::spawn_blocking(move || store(backend.as_ref(), write))
                    .await
                    .unwrap_or_else(|e| Err((-32000, e.to_string())));
                match stored {
                    Ok(label) => {
                        entry.status = "ok";
                        eprintln!("[McpHub][VAULT] {} : {} enregistre", server, label);
                        Ok(serde_json::json!({ "stored": true }))
                    }
                    Err((code, error)) => {
                        entry.decision = if code == -32000 { "allow" } else { "deny" };
                        entry.status = if code == -32000 { "error" } else { "blocked" };
                        entry.error = Some(error.clone());
                        eprintln!("[McpHub][VAULT] {} : echec ({})", server, error);
                        Err((code, error))
                    }
                }
            }
        };
        record(entry);
        outcome
    }
}

fn store(backend: &dyn Backend, write: Write) -> Result<String, (i64, String)> {
    let label = match &write.scope {
        Scope::Hub => write.name.clone(),
        Scope::Tenant(t) => {
            if !backend.tenant_known(t) {
                return Err((-32602, format!("tenant {} does not exist in McpHub", t)));
            }
            format!("{}/{}", t, write.name)
        }
    };
    if crate::vault::is_reserved_name(&write.name) {
        return Err((
            -32602,
            format!(
                "{} is reserved (a system or McpHub variable, never a secret)",
                write.name
            ),
        ));
    }
    if backend
        .exists(&write.scope, &write.name)
        .map_err(|e| (-32000, e))?
    {
        return Err((
            -32602,
            format!(
                "{} already exists in the McpHub vault and is never replaced by a server: choose another name, or the user replaces it with `McpHub vault set{} {}`",
                label,
                match &write.scope {
                    Scope::Tenant(t) => format!(" --tenant {}", t),
                    Scope::Hub => String::new(),
                },
                write.name
            ),
        ));
    }
    backend
        .set(&write.scope, &write.name, &write.value)
        .map_err(|e| (-32000, e))?;
    Ok(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        stored: Mutex<BTreeMap<String, String>>,
    }

    fn key(scope: &Scope, name: &str) -> String {
        match scope {
            Scope::Hub => name.to_string(),
            Scope::Tenant(t) => format!("{}/{}", t, name),
        }
    }

    impl Backend for Fake {
        fn tenant_known(&self, id: &str) -> bool {
            id == "acme"
        }
        fn exists(&self, scope: &Scope, name: &str) -> Result<bool, String> {
            Ok(self.stored.lock().unwrap().contains_key(&key(scope, name)))
        }
        fn set(&self, scope: &Scope, name: &str, value: &str) -> Result<(), String> {
            self.stored
                .lock()
                .unwrap()
                .insert(key(scope, name), value.to_string());
            Ok(())
        }
        fn get(&self, scope: &Scope, name: &str) -> Result<Option<String>, String> {
            Ok(self.stored.lock().unwrap().get(&key(scope, name)).cloned())
        }
    }

    #[test]
    fn motifs_lus_et_refuses() {
        let p = parse(
            "srv",
            Some(&json!(["CLOUDFLARE_*", "GITHUB_TOKEN", "acme/STRIPE_*"])),
        )
        .unwrap();
        assert_eq!(
            p.iter().map(NamePattern::text).collect::<Vec<_>>(),
            ["CLOUDFLARE_*", "GITHUB_TOKEN", "acme/STRIPE_*"]
        );
        assert!(parse("srv", None).unwrap().is_empty());
        for bad in [
            json!(["*"]),
            json!(["AB*"]),
            json!(["A-B"]),
            json!(["Bad Tenant/ABC"]),
            json!("ABC"),
            json!([1]),
        ] {
            assert!(parse("srv", Some(&bad)).is_err(), "{} accepte", bad);
        }
    }

    #[test]
    fn noms_hors_liste_refuses() {
        let p = parse("srv", Some(&json!(["CLOUDFLARE_*", "acme/STRIPE_KEY"]))).unwrap();
        assert!(decide(&p, &json!({"name": "CLOUDFLARE_BRANDCHECK", "value": "v"})).is_ok());
        let w = decide(
            &p,
            &json!({"name": "STRIPE_KEY", "tenant": "acme", "value": "v"}),
        )
        .unwrap();
        assert_eq!(w.scope, Scope::Tenant("acme".into()));
        // Même nom, autre coffre ; autre nom ; nom sans motif.
        assert!(decide(&p, &json!({"name": "STRIPE_KEY", "value": "v"}))
            .unwrap_err()
            .contains("vaultWrite"));
        assert!(decide(
            &p,
            &json!({"name": "CLOUDFLARE_X", "tenant": "acme", "value": "v"})
        )
        .is_err());
        assert!(decide(&p, &json!({"name": "GITHUB_TOKEN", "value": "v"})).is_err());
        // Valeur vide, sur deux lignes, absente ; nom invalide.
        assert!(decide(&p, &json!({"name": "CLOUDFLARE_X", "value": ""})).is_err());
        assert!(decide(&p, &json!({"name": "CLOUDFLARE_X", "value": "a\nb"})).is_err());
        assert!(decide(&p, &json!({"name": "CLOUDFLARE_X"})).is_err());
        assert!(decide(&p, &json!({"name": "CLOUDFLARE-X", "value": "v"})).is_err());
    }

    #[tokio::test]
    async fn ecrit_sans_jamais_remplacer() {
        let bridge = VaultBridge::new(
            parse(
                "srv",
                Some(&json!(["CLOUDFLARE_*", "acme/STRIPE_*", "zzz/STRIPE_*"])),
            )
            .unwrap(),
            Vec::new(),
        );
        let fake = Arc::new(Fake::default());
        let backend: Arc<dyn Backend> = fake.clone();
        let ok = bridge
            .handle_with(
                "srv",
                &json!({"name": "CLOUDFLARE_BRANDCHECK", "value": "cfut_secret"}),
                backend.clone(),
            )
            .await
            .unwrap();
        assert_eq!(ok, json!({ "stored": true }));
        assert_eq!(
            fake.stored
                .lock()
                .unwrap()
                .get("CLOUDFLARE_BRANDCHECK")
                .map(String::as_str),
            Some("cfut_secret")
        );
        // Déjà là : jamais remplacé, et la réponse ne contient pas la valeur.
        let (code, msg) = bridge
            .handle_with(
                "srv",
                &json!({"name": "CLOUDFLARE_BRANDCHECK", "value": "different-value"}),
                backend.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(code, -32602);
        assert!(
            msg.contains("never replaced")
                && !msg.contains("cfut_secret")
                && !msg.contains("different-value")
        );
        assert_eq!(
            fake.stored
                .lock()
                .unwrap()
                .get("CLOUDFLARE_BRANDCHECK")
                .map(String::as_str),
            Some("cfut_secret")
        );
        // Coffre d'un tenant connu, puis d'un tenant inconnu.
        bridge
            .handle_with(
                "srv",
                &json!({"name": "STRIPE_KEY", "tenant": "acme", "value": "sk"}),
                backend.clone(),
            )
            .await
            .unwrap();
        assert!(fake.stored.lock().unwrap().contains_key("acme/STRIPE_KEY"));
        assert!(bridge
            .handle_with(
                "srv",
                &json!({"name": "STRIPE_KEY", "tenant": "zzz", "value": "sk"}),
                backend.clone()
            )
            .await
            .unwrap_err()
            .1
            .contains("does not exist"));
    }

    #[tokio::test]
    async fn debit_limite() {
        let bridge = VaultBridge::new(
            parse("srv", Some(&json!(["CLOUDFLARE_*"]))).unwrap(),
            Vec::new(),
        );
        let backend: Arc<dyn Backend> = Arc::new(Fake::default());
        for i in 0..MAX_WRITES_PER_MINUTE {
            bridge
                .handle_with(
                    "srv",
                    &json!({"name": format!("CLOUDFLARE_{}", i), "value": "v"}),
                    backend.clone(),
                )
                .await
                .unwrap();
        }
        let (_, msg) = bridge
            .handle_with(
                "srv",
                &json!({"name": "CLOUDFLARE_LAST", "value": "v"}),
                backend,
            )
            .await
            .unwrap_err();
        assert!(msg.contains("too many writes"));
    }

    #[tokio::test]
    async fn relit_seulement_les_noms_de_la_liste() {
        let bridge = VaultBridge::new(
            Vec::new(),
            parse_read(
                "srv",
                Some(&json!(["CF_UPDATE_TOKEN_*", "acme/STRIPE_KEY"])),
            )
            .unwrap(),
        );
        let fake = Arc::new(Fake::default());
        for (k, v) in [
            ("CF_UPDATE_TOKEN_SITE", "cfat_one"),
            ("GITHUB_TOKEN", "ghp_other"),
            ("acme/STRIPE_KEY", "sk_acme"),
        ] {
            fake.stored.lock().unwrap().insert(k.into(), v.into());
        }
        let backend: Arc<dyn Backend> = fake.clone();
        assert_eq!(
            bridge
                .handle_read_with(
                    "srv",
                    &json!({"name": "CF_UPDATE_TOKEN_SITE"}),
                    backend.clone()
                )
                .await
                .unwrap(),
            json!({ "value": "cfat_one" })
        );
        assert_eq!(
            bridge
                .handle_read_with(
                    "srv",
                    &json!({"name": "STRIPE_KEY", "tenant": "acme"}),
                    backend.clone()
                )
                .await
                .unwrap(),
            json!({ "value": "sk_acme" })
        );
        // Hors liste : refusé sans jamais citer la valeur ; même nom dans un autre coffre ; absent.
        let (code, msg) = bridge
            .handle_read_with("srv", &json!({"name": "GITHUB_TOKEN"}), backend.clone())
            .await
            .unwrap_err();
        assert_eq!(code, -32602);
        assert!(msg.contains("vaultRead") && !msg.contains("ghp_other"));
        assert!(bridge
            .handle_read_with("srv", &json!({"name": "STRIPE_KEY"}), backend.clone())
            .await
            .is_err());
        assert!(bridge
            .handle_read_with(
                "srv",
                &json!({"name": "CF_UPDATE_TOKEN_NONE"}),
                backend.clone()
            )
            .await
            .unwrap_err()
            .1
            .contains("not in the McpHub vault"));
        // Une liste d'écriture ne donne aucune lecture.
        let writer = VaultBridge::new(
            parse("srv", Some(&json!(["CF_UPDATE_TOKEN_*"]))).unwrap(),
            Vec::new(),
        );
        assert!(writer
            .handle_read_with("srv", &json!({"name": "CF_UPDATE_TOKEN_SITE"}), backend)
            .await
            .unwrap_err()
            .1
            .contains("may read nothing"));
    }

    #[tokio::test]
    async fn lectures_limitees() {
        let bridge = VaultBridge::new(
            Vec::new(),
            parse_read("srv", Some(&json!(["CF_UPDATE_TOKEN_*"]))).unwrap(),
        );
        let fake = Arc::new(Fake::default());
        fake.stored
            .lock()
            .unwrap()
            .insert("CF_UPDATE_TOKEN_A".into(), "v".into());
        let backend: Arc<dyn Backend> = fake;
        for _ in 0..MAX_READS_PER_MINUTE {
            bridge
                .handle_read_with(
                    "srv",
                    &json!({"name": "CF_UPDATE_TOKEN_A"}),
                    backend.clone(),
                )
                .await
                .unwrap();
        }
        assert!(bridge
            .handle_read_with("srv", &json!({"name": "CF_UPDATE_TOKEN_A"}), backend)
            .await
            .unwrap_err()
            .1
            .contains("too many reads"));
    }
}
