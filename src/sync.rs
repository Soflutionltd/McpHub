//! Synchronisation entre machines (Mac, VPS Linux...) sans aucun secret en clair.
//!
//! `McpHub sync export FICHIER` écrit la config des serveurs où chaque secret est une référence
//! `${NOM}` : les valeurs littérales qui ressemblent à des secrets (variables *_TOKEN, *_KEY,
//! en-têtes Authorization, options --api-key...) sont remplacées par une référence, et les chemins
//! du dossier personnel deviennent `${HOME}/...` pour fonctionner sur l'autre machine.
//!
//! Avec `--secrets`, les valeurs voyagent aussi, chiffrées par une phrase de passe :
//! scrypt (N = 2^15, r = 8, p = 1) puis ChaCha20-Poly1305. Sans la phrase, le fichier ne révèle
//! que les noms des secrets. `McpHub sync import FICHIER [--secrets]` fusionne les serveurs et
//! range les secrets déchiffrés au Trousseau (dans secrets.dpapi, chiffré par le système, sous
//! Windows ; dans secrets.env, mode 600, sous Linux).
//! Un serveur dont le programme manque sur la machine d'arrivée est importé désactivé.

use std::collections::BTreeMap;
use std::io::Write;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde_json::{json, Map, Value};

const FORMAT: &str = "mcphub-sync/1";
const SCRYPT_LOG_N: u8 = 15;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn unhex(s: &str) -> Result<Vec<u8>, String> {
    // Tout en chiffres hexadécimaux ASCII d'abord : un caractère multi-octet ferait paniquer
    // le découpage par octets, et from_str_radix accepterait un signe (« +f »).
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("hexadecimal invalide".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| "hexadecimal invalide".to_string())
        })
        .collect()
}

fn random_bytes(n: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("source aleatoire indisponible : {}", e))?;
    Ok(buf)
}

fn derive_key(passphrase: &str, salt: &[u8], log_n: u8) -> Result<[u8; 32], String> {
    let params = scrypt::Params::new(log_n, 8, 1, 32).map_err(|e| e.to_string())?;
    let mut key = [0u8; 32];
    scrypt::scrypt(passphrase.as_bytes(), salt, &params, &mut key).map_err(|e| e.to_string())?;
    Ok(key)
}

pub fn encrypt(plain: &[u8], passphrase: &str) -> Result<Value, String> {
    let salt = random_bytes(16)?;
    let nonce = random_bytes(12)?;
    let key = derive_key(passphrase, &salt, SCRYPT_LOG_N)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plain,
                aad: FORMAT.as_bytes(),
            },
        )
        .map_err(|_| "chiffrement impossible".to_string())?;
    Ok(json!({
        "cipher": "chacha20-poly1305",
        "kdf": {"name": "scrypt", "logN": SCRYPT_LOG_N, "r": 8, "p": 1, "salt": hex(&salt)},
        "nonce": hex(&nonce),
        "data": hex(&ct),
    }))
}

pub fn decrypt(box_: &Value, passphrase: &str) -> Result<Vec<u8>, String> {
    let salt = unhex(
        box_.pointer("/kdf/salt")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    )?;
    let log_n = box_
        .pointer("/kdf/logN")
        .and_then(|v| v.as_u64())
        .unwrap_or(SCRYPT_LOG_N as u64) as u8;
    if !(10..=20).contains(&log_n) {
        return Err("parametres de chiffrement invalides".into());
    }
    let nonce = unhex(box_.get("nonce").and_then(|v| v.as_str()).unwrap_or(""))?;
    let data = unhex(box_.get("data").and_then(|v| v.as_str()).unwrap_or(""))?;
    if nonce.len() != 12 {
        return Err("parametres de chiffrement invalides".into());
    }
    let key = derive_key(passphrase, &salt, log_n)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &data,
                aad: FORMAT.as_bytes(),
            },
        )
        .map_err(|_| "phrase de passe incorrecte ou fichier modifie".to_string())
}

// ─── Nettoyage de la config ──────────────────────────────────

const SECRET_WORDS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "APIKEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
    "CLIENT_SECRET",
    "AUTH",
    "CREDENTIAL",
    "COOKIE",
    "SESSION",
    "_KEY",
    "_PAT",
    "DSN",
];

fn looks_secret_name(name: &str) -> bool {
    let up = name.to_ascii_uppercase().replace('-', "_");
    SECRET_WORDS.iter().any(|w| up.contains(w)) || up.ends_with("KEY")
}

fn var_name(server: &str, label: &str) -> String {
    let raw = format!("{}_{}", server, label.trim_start_matches('-'));
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    while out.contains("__") {
        out = out.replace("__", "_");
    }
    let out = out.trim_matches('_').to_string();
    if out.chars().next().is_none_or(|c| c.is_ascii_digit()) {
        format!("MCP_{}", out)
    } else {
        out
    }
}

/// Noms ${NOM} cités dans une chaîne.
fn refs(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        let after = &rest[i + 2..];
        match after.find('}') {
            Some(j) => {
                out.push(after[..j].to_string());
                rest = &after[j + 1..];
            }
            None => break,
        }
    }
    out
}

struct Cleaner {
    home: String,
    /// Secrets à emporter : nom -> valeur (littérales retirées de la config).
    moved: BTreeMap<String, String>,
    /// Références ${NOM} rencontrées.
    referenced: Vec<String>,
}

impl Cleaner {
    fn portable(&self, s: &str) -> String {
        if self.home.len() > 1 && s.contains(&self.home) {
            s.replace(&self.home, "${HOME}")
        } else {
            s.to_string()
        }
    }

    fn note_refs(&mut self, s: &str) {
        for r in refs(s) {
            if r != "HOME" && !self.referenced.contains(&r) {
                self.referenced.push(r);
            }
        }
    }

    /// Valeur littérale secrète -> ${NOM}, valeur gardée à part.
    fn take(&mut self, var: String, value: &str) -> String {
        let var = if self.moved.get(&var).is_some_and(|v| v != value) {
            format!("{}_{}", var, self.moved.len() + 1)
        } else {
            var
        };
        self.moved.insert(var.clone(), value.to_string());
        self.referenced.push(var.clone());
        format!("${{{}}}", var)
    }

    fn server(&mut self, name: &str, srv: &mut Value) {
        if let Some(c) = srv
            .get("command")
            .and_then(|v| v.as_str())
            .map(String::from)
        {
            srv["command"] = json!(self.portable(&c));
        }
        if let Some(env) = srv.get_mut("env").and_then(|v| v.as_object_mut()) {
            let keys: Vec<String> = env.keys().cloned().collect();
            for k in keys {
                let Some(v) = env.get(&k).and_then(|v| v.as_str()).map(String::from) else {
                    continue;
                };
                let new = if v.contains("${") || v.is_empty() || !looks_secret_name(&k) {
                    self.portable(&v)
                } else {
                    self.take(k.clone(), &v)
                };
                self.note_refs(&new);
                env.insert(k, json!(new));
            }
        }
        if let Some(h) = srv.get_mut("headers").and_then(|v| v.as_object_mut()) {
            let keys: Vec<String> = h.keys().cloned().collect();
            for k in keys {
                let Some(v) = h.get(&k).and_then(|v| v.as_str()).map(String::from) else {
                    continue;
                };
                let secret = k.eq_ignore_ascii_case("authorization") || looks_secret_name(&k);
                let new = if v.contains("${") || !secret {
                    v.clone()
                } else if let Some(token) = v.strip_prefix("Bearer ") {
                    format!("Bearer {}", self.take(var_name(name, "token"), token))
                } else {
                    self.take(var_name(name, &k), &v)
                };
                self.note_refs(&new);
                h.insert(k, json!(new));
            }
        }
        if let Some(args) = srv.get_mut("args").and_then(|v| v.as_array_mut()) {
            let mut secret_next: Option<String> = None;
            for a in args.iter_mut() {
                let Some(v) = a.as_str().map(String::from) else {
                    continue;
                };
                let new = if let Some(flag) = secret_next.take() {
                    if v.contains("${") {
                        v.clone()
                    } else {
                        self.take(var_name(name, &flag), &v)
                    }
                } else if let Some((flag, val)) = v.split_once('=').filter(|(f, val)| {
                    f.starts_with("--") && looks_secret_name(f) && !val.contains("${")
                }) {
                    format!("{}={}", flag, self.take(var_name(name, flag), val))
                } else {
                    if v.starts_with("--") && !v.contains('=') && looks_secret_name(&v) {
                        secret_next = Some(v.clone());
                    }
                    self.portable(&v)
                };
                self.note_refs(&new);
                *a = json!(new);
            }
        }
    }
}

/// Copie de la config prête à voyager, et les secrets retirés (nom -> valeur).
pub fn portable_config(
    config: &Value,
    home: &str,
) -> (Value, BTreeMap<String, String>, Vec<String>) {
    let mut out = config.clone();
    let mut c = Cleaner {
        home: home.to_string(),
        moved: BTreeMap::new(),
        referenced: Vec::new(),
    };
    for key in ["mcpServers", "servers"] {
        if let Some(servers) = out.get_mut(key).and_then(|v| v.as_object_mut()) {
            for (name, srv) in servers.iter_mut() {
                c.server(name, srv);
            }
        }
    }
    let mut referenced = c.referenced;
    referenced.sort();
    referenced.dedup();
    (out, c.moved, referenced)
}

// ─── Commandes ───────────────────────────────────────────────

fn passphrase(confirm: bool) -> Result<String, String> {
    if let Ok(p) = std::env::var("MCPHUB_SYNC_PASSPHRASE") {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    let p = crate::vault::read_secret_from_stdin("phrase de passe de synchronisation")?;
    if p.chars().count() < 12 {
        return Err("phrase de passe trop courte (12 caracteres minimum)".into());
    }
    if confirm {
        let again = crate::vault::read_secret_from_stdin("la meme phrase, pour confirmer")?;
        if again != p {
            return Err("les deux saisies different".into());
        }
    }
    Ok(p)
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "machine".into())
}

pub fn export(file: &str, with_secrets: bool) -> Result<String, String> {
    let path = crate::instance::hub_dir().join("config.json");
    let raw =
        std::fs::read_to_string(&path).map_err(|_| format!("{} introuvable", path.display()))?;
    let config: Value =
        serde_json::from_str(&raw).map_err(|e| format!("config.json invalide : {}", e))?;
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    let (portable, moved, referenced) = portable_config(&config, &home);
    let mut bundle = json!({
        "format": FORMAT,
        "exportedAt": crate::audit::iso_utc_now(),
        "from": hostname(),
        "mcphub": env!("CARGO_PKG_VERSION"),
        "config": portable,
        "secretNames": referenced,
    });
    let mut missing = Vec::new();
    if with_secrets {
        let mut values: Map<String, Value> = Map::new();
        for name in &referenced {
            let v = moved
                .get(name)
                .cloned()
                .or_else(|| crate::vault::get(name).ok().flatten())
                .or_else(|| std::env::var(name).ok());
            match v {
                Some(v) => {
                    values.insert(name.clone(), json!(v));
                }
                None => missing.push(name.clone()),
            }
        }
        let pass = passphrase(true)?;
        bundle["secrets"] = encrypt(Value::Object(values).to_string().as_bytes(), &pass)?;
    }
    let text = serde_json::to_string_pretty(&bundle).map_err(|e| e.to_string())?;
    if file == "-" {
        println!("{}", text);
    } else {
        std::fs::write(file, text).map_err(|e| e.to_string())?;
        crate::vault::restrict_permissions(std::path::Path::new(file));
    }
    let mut msg = format!(
        "{} serveurs exportes, {} secrets {}",
        bundle
            .pointer("/config/mcpServers")
            .or_else(|| bundle.pointer("/config/servers"))
            .and_then(|v| v.as_object())
            .map_or(0, |o| o.len()),
        referenced.len(),
        if with_secrets {
            "chiffres"
        } else {
            "cites par leur nom seulement (ajouter --secrets pour les emporter chiffres)"
        }
    );
    if !moved.is_empty() {
        msg.push_str(&format!(
            ". Valeurs en clair retirees de la copie : {}",
            moved.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if !missing.is_empty() {
        msg.push_str(&format!(". Introuvables ici : {}", missing.join(", ")));
    }
    Ok(msg)
}

// ─── Export d'un tenant ──────────────────────────────────────

/// Ce que l'export d'un tenant emporte (config et secrets de SON coffre) et ce qu'il laisse.
#[derive(Debug, Default, PartialEq)]
pub struct TenantExport {
    /// `{"mcpServers": {...}}` : ses serveurs, comme sur sa propre machine (sans tenant).
    pub config: Value,
    /// Secrets de son coffre, sous le nom que la config attend : nom → valeur.
    pub secrets: BTreeMap<String, String>,
    /// Tous les `${NOM}` de la config exportée.
    pub secret_names: Vec<String>,
    /// Étapes qui restent à faire sur la machine d'arrivée.
    pub todo: Vec<String>,
    /// Serveurs laissés ici, avec la raison (noms seulement).
    pub left: Vec<String>,
}

fn is_oauth_entry(raw: &Value) -> bool {
    if raw.get("url").is_none() {
        return false;
    }
    match raw.get("auth").and_then(|v| v.as_str()) {
        Some(auth) => auth.eq_ignore_ascii_case("oauth"),
        None => !raw
            .get("headers")
            .and_then(|h| h.as_object())
            .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case("authorization"))),
    }
}

/// Remplace `${from}` par `${to}` dans toutes les chaînes d'une valeur.
fn rename_ref(value: &mut Value, from: &str, to: &str) {
    match value {
        Value::String(text) => {
            *text = text.replace(&format!("${{{}}}", from), &format!("${{{}}}", to));
        }
        Value::Array(items) => items.iter_mut().for_each(|v| rename_ref(v, from, to)),
        Value::Object(map) => map.values_mut().for_each(|v| rename_ref(v, from, to)),
        _ => {}
    }
}

/// Clés d'une entrée de serveur qui voyagent. Tout le reste (notes, `launch`, `cwd`, règles de
/// bac à sable avec nos chemins, `inheritEnv`, `scope`...) décrit NOTRE machine et reste ici.
const EXPORTED_KEYS: &[&str] = &[
    "command",
    "args",
    "env",
    "url",
    "headers",
    "auth",
    "pool",
    "requestTimeoutSecs",
    "requestTimeout",
    "idleTimeout",
];

/// Entrée d'un serveur telle que le tenant la reçoit, et les réglages laissés ici (noms).
/// Environnement : `PATH`, ses secrets et `keepEnv`. En-têtes : ceux que son coffre fournit.
fn tenant_entry(
    raw: &Value,
    vars: &BTreeMap<String, String>,
    keep: &[String],
) -> (Value, Vec<String>) {
    let mut entry = raw.clone();
    let mut dropped = Vec::new();
    let Some(obj) = entry.as_object_mut() else {
        return (json!({}), dropped);
    };
    // Mode de bac à sable seul (texte ou booléen) : la forme détaillée cite nos dossiers.
    let sandbox = obj
        .get("sandbox")
        .filter(|s| s.is_string() || s.is_boolean())
        .cloned();
    obj.retain(|key, _| EXPORTED_KEYS.contains(&key.as_str()));
    if let Some(sandbox) = sandbox {
        obj.insert("sandbox".into(), sandbox);
    }
    let local = obj.contains_key("command");
    if let Some(env) = obj.get_mut("env").and_then(|e| e.as_object_mut()) {
        env.retain(|key, _| {
            let kept = key == "PATH" || keep.contains(key) || vars.contains_key(key);
            if !kept {
                dropped.push(key.clone());
            }
            kept
        });
    }
    if let Some(headers) = obj.get_mut("headers").and_then(|h| h.as_object_mut()) {
        headers.retain(|name, value| {
            let kept = value.as_str().is_some_and(|v| v.contains("${"));
            if !kept {
                dropped.push(format!("en-tete {}", name));
            }
            kept
        });
    }
    if local && !vars.is_empty() {
        let env = obj
            .entry("env")
            .or_insert_with(|| json!({}))
            .as_object_mut();
        if let Some(env) = env {
            for var in vars.keys() {
                env.insert(var.clone(), json!(format!("${{{}}}", var)));
            }
        }
    }
    (entry, dropped)
}

/// Valeurs en dur de NOTRE config qui ressemblent à un secret, quel que soit le nom de
/// l'argument ou de l'en-tête qui les porte : remplacées par une référence à fournir à
/// l'arrivée. La valeur ne quitte pas cette machine.
fn drop_literal_secrets(server: &str, entry: &mut Value) {
    let literal_secret =
        |text: &str| !text.contains("${") && crate::redaction::looks_like_secret_value(text);
    if let Some(args) = entry.get_mut("args").and_then(|a| a.as_array_mut()) {
        for (i, arg) in args.iter_mut().enumerate() {
            if arg.as_str().is_some_and(literal_secret) {
                *arg = json!(format!(
                    "${{{}}}",
                    var_name(server, &format!("arg_{}", i + 1))
                ));
            }
        }
    }
    if let Some(headers) = entry.get_mut("headers").and_then(|h| h.as_object_mut()) {
        for (name, value) in headers.iter_mut() {
            if value.as_str().is_some_and(literal_secret) {
                *value = json!(format!("${{{}}}", var_name(server, name)));
            }
        }
    }
}

/// Config et secrets d'un tenant, prêts pour son propre McpHub. Ne lit que son coffre (`lookup`)
/// : aucun secret de McpHub, aucune valeur en dur de notre config, aucun serveur partagé qui
/// répond avec notre compte.
pub fn tenant_bundle(
    tenant: &crate::tenant::TenantDef,
    servers: &BTreeMap<String, Value>,
    open: &crate::tenant::OpenServers,
    stored: &std::collections::BTreeSet<String>,
    home: &str,
    lookup: &crate::tenant::SecretLookup,
) -> Result<TenantExport, String> {
    let mut out = TenantExport::default();
    // serveur → (variable → secret de son coffre), déclaré ou déduit de la config.
    let mut with_account: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (server, vars) in &tenant.credentials {
        if servers.contains_key(server) {
            with_account.insert(server.clone(), vars.clone());
        } else {
            out.left
                .push(format!("{} : absent de config.json ou desactive", server));
        }
    }
    for (server, vars) in &open.account {
        if tenant.owns(server) || tenant.shared_servers.contains(server) {
            continue;
        }
        if vars.iter().all(|v| stored.contains(v)) {
            with_account.insert(
                server.clone(),
                vars.iter().map(|v| (v.clone(), v.clone())).collect(),
            );
        }
    }
    let mut neutral: Vec<&String> = open.global.iter().collect();
    for server in &tenant.shared_servers {
        let Some(raw) = servers.get(server) else {
            continue;
        };
        match crate::tenant::account_marks(raw) {
            None => neutral.push(server),
            Some(reason) => out.left.push(format!(
                "{} : partage qui repond avec le compte de McpHub ({})",
                server, reason
            )),
        }
    }

    let new_cleaner = || Cleaner {
        home: home.to_string(),
        moved: BTreeMap::new(),
        referenced: Vec::new(),
    };
    let left_here = |server: &str, dropped: &[String]| {
        format!(
            "{} : reglages laisses ici, a redonner chez lui si besoin ({})",
            server,
            dropped.join(", ")
        )
    };
    // Une variable du même nom chez deux serveurs, deux secrets de son coffre : un nom par
    // serveur, pour qu'un secret absent ne soit jamais remplacé par celui du voisin.
    let mut secrets_of: BTreeMap<&String, std::collections::BTreeSet<&String>> = BTreeMap::new();
    for vars in with_account.values() {
        for (var, secret) in vars {
            secrets_of.entry(var).or_default().insert(secret);
        }
    }
    // Nom exporté → secret de son coffre.
    let mut assigned: BTreeMap<String, String> = BTreeMap::new();
    let mut cleaner = new_cleaner();
    let mut exported = Map::new();
    for (server, vars) in &with_account {
        let raw = &servers[server];
        let keep = tenant.keep_env.get(server).cloned().unwrap_or_default();
        let (mut entry, dropped) = tenant_entry(raw, vars, &keep);
        let mut names: Vec<(String, &String)> = Vec::new();
        for (var, secret) in vars {
            let mut name = if secrets_of[var].len() > 1 {
                var_name(server, var)
            } else {
                var.clone()
            };
            while assigned.get(&name).is_some_and(|other| other != secret)
                || names
                    .iter()
                    .any(|(taken, other)| *taken == name && *other != secret)
            {
                name.push_str("_2");
            }
            if name != *var {
                rename_ref(&mut entry, var, &name);
            }
            names.push((name, secret));
        }
        // Ce qui resterait en dur une fois les secrets reconnus remplacés par une référence
        // (jeton dans l'URL, argument d'identification) : le serveur ne part pas.
        let mut probe = entry.clone();
        new_cleaner().server(server, &mut probe);
        drop_literal_secrets(server, &mut probe);
        if let Some(reason) = crate::tenant::literal_marks(&probe) {
            out.left.push(format!(
                "{} : une valeur en dur de notre config y reste ({}), a configurer chez lui a la main",
                server, reason
            ));
            continue;
        }
        for (name, secret) in names {
            if let Some(value) = lookup(secret)? {
                out.secrets.insert(name.clone(), value);
            }
            assigned.insert(name, secret.clone());
        }
        if is_oauth_entry(raw) {
            out.todo.push(format!(
                "{} : se connecter au compte (McpHub oauth login {})",
                server, server
            ));
        }
        if !dropped.is_empty() {
            out.todo.push(left_here(server, &dropped));
        }
        cleaner.server(server, &mut entry);
        drop_literal_secrets(server, &mut entry);
        for value in entry.as_object().into_iter().flat_map(|o| o.values()) {
            for name in refs(&value.to_string()) {
                cleaner.note_refs(&format!("${{{}}}", name));
            }
        }
        exported.insert(server.clone(), entry);
    }
    for server in neutral {
        if exported.contains_key(server) {
            continue;
        }
        // Sans compte, mais ses réglages décrivent notre machine : même liste blanche.
        let (mut entry, dropped) = tenant_entry(&servers[server], &BTreeMap::new(), &[]);
        if !dropped.is_empty() {
            out.todo.push(left_here(server, &dropped));
        }
        cleaner.server(server, &mut entry);
        drop_literal_secrets(server, &mut entry);
        exported.insert(server.clone(), entry);
    }
    // `cleaner.moved` : valeurs en dur de NOTRE config qui ressemblaient à des secrets. Elles
    // sont sorties de la copie et ne voyagent pas ; leur nom reste à fournir à l'arrivée.
    let mut names = cleaner.referenced;
    names.sort();
    names.dedup();
    out.secret_names = names;
    out.config = json!({ "mcpServers": exported });
    Ok(out)
}

/// Fichier d'export d'un tenant : même format que `sync export --secrets`, lisible par
/// `McpHub sync import FICHIER --secrets` sur sa machine.
pub fn tenant_bundle_json(
    tenant: &str,
    export: &TenantExport,
    passphrase: &str,
) -> Result<Value, String> {
    if passphrase.chars().count() < 12 {
        return Err("phrase de passe trop courte (12 caracteres minimum)".into());
    }
    let values: Map<String, Value> = export
        .secrets
        .iter()
        .map(|(name, value)| (name.clone(), json!(value)))
        .collect();
    Ok(json!({
        "format": FORMAT,
        "exportedAt": crate::audit::iso_utc_now(),
        "from": format!("{} (compte client {})", hostname(), tenant),
        "mcphub": env!("CARGO_PKG_VERSION"),
        "config": export.config,
        "secretNames": export.secret_names,
        "todo": export.todo,
        "secrets": encrypt(Value::Object(values).to_string().as_bytes(), passphrase)?,
    }))
}

/// Lit le coffre et la config d'un tenant déclaré, sans rien écrire.
pub fn tenant_export(tenant: &crate::tenant::TenantDef) -> Result<TenantExport, String> {
    let servers = crate::tenant::configured_servers()?;
    let tenants = crate::tenant::load_from(&crate::tenant::projects_path())?;
    let open = crate::tenant::open_servers(&servers, &tenants);
    let scope = crate::vault::Scope::Tenant(tenant.id.clone());
    let stored = crate::vault::list_names_in(&scope).into_iter().collect();
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    tenant_bundle(tenant, &servers, &open, &stored, &home, &|name| {
        crate::vault::get_in(&scope, name)
    })
}

/// `McpHub tenant export ID FICHIER` : écrit le fichier chiffré et résume ce qui part.
pub fn tenant_export_cli(tenant: &crate::tenant::TenantDef, file: &str) -> Result<String, String> {
    let export = tenant_export(tenant)?;
    let pass = passphrase(true)?;
    let bundle = tenant_bundle_json(&tenant.id, &export, &pass)?;
    let text = serde_json::to_string_pretty(&bundle).map_err(|e| e.to_string())?;
    // Jamais par-dessus un fichier existant, et lisible par nous seuls dès sa création.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options
        .open(file)
        .map_err(|e| format!("{} : {}", file, e))?;
    out.write_all(text.as_bytes())
        .map_err(|e| format!("{} : {}", file, e))?;
    Ok(tenant_export_summary(&tenant.id, &export, file))
}

/// Compte rendu d'un export (noms seulement).
pub fn tenant_export_summary(tenant: &str, export: &TenantExport, file: &str) -> String {
    let servers: Vec<&String> = export
        .config
        .get("mcpServers")
        .and_then(|v| v.as_object())
        .map(|o| o.keys().collect())
        .unwrap_or_default();
    let list = |items: Vec<String>| {
        if items.is_empty() {
            "aucun".to_string()
        } else {
            items.join(", ")
        }
    };
    let mut lines = vec![
        format!(
            "Compte client {} exporte : {} serveurs ({}).",
            tenant,
            servers.len(),
            list(servers.into_iter().cloned().collect())
        ),
        format!(
            "Secrets de son coffre, chiffres : {}.",
            list(export.secrets.keys().cloned().collect())
        ),
    ];
    for left in &export.left {
        lines.push(format!("Laisse ici : {}", left));
    }
    for todo in &export.todo {
        lines.push(format!("A faire chez lui : {}", todo));
    }
    lines.push(
        "La partie config du fichier est lisible (commandes, arguments, adresses) : la relire avant de l'envoyer."
            .to_string(),
    );
    lines.push(format!(
        "Sur sa machine : McpHub sync import {} --secrets (la phrase de passe voyage par un autre canal que le fichier).",
        file
    ));
    lines.push(format!(
        "Ses secrets restent aussi ici : McpHub tenant rm {} a la fin de la mission.",
        tenant
    ));
    lines.join("\n")
}

/// Texte d'un fichier reçu, affiché dans le terminal : ASCII imprimable seulement (ni séquence
/// d'échappement, ni caractère invisible ou de sens d'écriture).
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

fn command_available(cmd: &str) -> bool {
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    let cmd = cmd.replace("${HOME}", &home);
    crate::registry::find_cmd(&cmd).is_some()
}

pub fn import(file: &str, with_secrets: bool, with_settings: bool) -> Result<String, String> {
    let raw = std::fs::read_to_string(file).map_err(|e| format!("{} : {}", file, e))?;
    let bundle: Value =
        serde_json::from_str(&raw).map_err(|e| format!("fichier invalide : {}", e))?;
    if bundle.get("format").and_then(|v| v.as_str()) != Some(FORMAT) {
        return Err("ce fichier n'est pas un export McpHub sync".into());
    }
    let incoming = bundle.get("config").cloned().unwrap_or_else(|| json!({}));
    let path = crate::instance::hub_dir().join("config.json");
    let mut local: Value = match std::fs::read_to_string(&path) {
        Ok(r) => {
            serde_json::from_str(&r).map_err(|e| format!("config.json local invalide : {}", e))?
        }
        Err(_) => json!({"mcpServers": {}}),
    };
    let lkey = if local.get("servers").and_then(|v| v.as_object()).is_some() {
        "servers"
    } else {
        "mcpServers"
    };
    if local.get(lkey).and_then(|v| v.as_object()).is_none() {
        local[lkey] = json!({});
    }
    let mut added = 0;
    let mut disabled = Vec::new();
    let mut replaced = Vec::new();
    let servers = incoming
        .get("mcpServers")
        .or_else(|| incoming.get("servers"))
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    for (name, mut srv) in servers {
        if let Some(cmd) = srv
            .get("command")
            .and_then(|v| v.as_str())
            .map(String::from)
        {
            if !command_available(&cmd)
                && srv.get("disabled").and_then(|v| v.as_bool()) != Some(true)
            {
                srv["disabled"] = json!(true);
                disabled.push(printable(&format!("{} ({} absent)", name, cmd)));
            }
        }
        if local[lkey]
            .get(&name)
            .is_some_and(|existing| *existing != srv)
        {
            replaced.push(printable(&name));
        }
        local[lkey][&name] = srv;
        added += 1;
    }
    if with_settings {
        if let Some(s) = incoming.get("settings") {
            local["settings"] = s.clone();
        }
    }
    let mut stored = 0;
    if with_secrets {
        let box_ = bundle
            .get("secrets")
            .ok_or("ce fichier ne contient pas de secrets (export sans --secrets)")?;
        let pass = passphrase(false)?;
        let plain = decrypt(box_, &pass)?;
        let values: Map<String, Value> =
            serde_json::from_slice(&plain).map_err(|_| "contenu chiffre illisible".to_string())?;
        for (k, v) in values {
            if let Some(v) = v.as_str() {
                if crate::vault::get(&k).ok().flatten().as_deref() != Some(v) {
                    crate::vault::set(&k, v).map_err(|e| format!("{} : {}", k, e))?;
                }
                stored += 1;
            }
        }
    }
    let tmp = path.with_extension(format!("json.tmp{}", std::process::id()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(
        &tmp,
        serde_json::to_string_pretty(&local).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    crate::vault::restrict_permissions(&tmp);
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    let names: Vec<String> = bundle
        .get("secretNames")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let absent: Vec<String> = names
        .iter()
        .filter(|n| std::env::var(n).is_err() && crate::vault::get(n).ok().flatten().is_none())
        .cloned()
        .collect();
    let mut msg = format!(
        "{} serveurs importes depuis {}",
        added,
        printable(bundle.get("from").and_then(|v| v.as_str()).unwrap_or("?"))
    );
    if with_secrets {
        msg.push_str(&format!(", {} secrets ranges au coffre", stored));
    }
    if !disabled.is_empty() {
        msg.push_str(&format!(
            ". Desactives (programme absent ici) : {}",
            disabled.join(", ")
        ));
    }
    if !replaced.is_empty() {
        msg.push_str(&format!(
            ". Serveurs deja presents ici, remplaces : {}",
            replaced.join(", ")
        ));
    }
    if !absent.is_empty() {
        msg.push_str(&format!(
            ". Secrets encore manquants : {} (McpHub vault set NOM)",
            absent.join(", ")
        ));
    }
    // Étapes annoncées par l'export (connexion OAuth à refaire...) : texte court, sans caractère
    // de contrôle, il s'affiche dans le terminal.
    let todo: Vec<&str> = bundle
        .get("todo")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .filter(|t| t.len() <= 200 && *t == printable(t))
                .take(50)
                .collect()
        })
        .unwrap_or_default();
    if !todo.is_empty() {
        msg.push_str(&format!(". Reste a faire : {}", todo.join(" ; ")));
    }
    Ok(msg)
}

pub fn run_cli(args: &[String]) -> i32 {
    let flags: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let with_secrets = flags.contains(&"--secrets");
    let file = args.iter().skip(1).find(|a| !a.starts_with("--")).cloned();
    let res = match (flags.first().copied(), file) {
        (Some("export"), f) => export(&f.unwrap_or_else(|| "-".into()), with_secrets),
        (Some("import"), Some(f)) => import(&f, with_secrets, flags.contains(&"--settings")),
        _ => {
            println!(
                "McpHub sync : la config d'une machine a l'autre, sans secret en clair\n\n  \
                 export FICHIER [--secrets]              config portable (${{NOM}} a la place des secrets, ${{HOME}} pour les chemins)\n  \
                 import FICHIER [--secrets] [--settings] fusion des serveurs, secrets au coffre\n\n\
                 --secrets : valeurs chiffrees (scrypt + ChaCha20-Poly1305) par une phrase de passe,\n            \
                 demandee au clavier ou lue dans MCPHUB_SYNC_PASSPHRASE."
            );
            return 0;
        }
    };
    match res {
        Ok(msg) => {
            eprintln!("{}", msg);
            0
        }
        Err(e) => {
            eprintln!("McpHub sync : {}", e);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant_fixture() -> (
        crate::tenant::TenantDef,
        BTreeMap<String, Value>,
        crate::tenant::OpenServers,
    ) {
        let projects = json!({ "projects": { "acme": {
            "workspaces": ["/w/acme"],
            "tenant": "acme",
            "credentials": {
                "supabase": { "SUPABASE_ACCESS_TOKEN": "vault:acme/SB" },
                "mail": { "API_KEY": "vault:acme/MAIL_KEY" },
                "stripe": {}
            },
            "keepEnv": { "supabase": ["NODE_OPTIONS"] },
            "sharedServers": ["context7", "exa", "mcphub"]
        } } });
        let tenants = crate::tenant::parse_projects(&projects).unwrap();
        let servers: BTreeMap<String, Value> = json!({
            "supabase": {
                "command": "/Users/moi/bin/supabase-mcp",
                "args": ["--header", "hub-literal-header-0123456789abcdef"],
                "env": {
                    "PATH": "/Users/moi/bin:/usr/bin",
                    "SUPABASE_ACCESS_TOKEN": "${SUPABASE_ACCESS_TOKEN}",
                    "NODE_OPTIONS": "--no-warnings",
                    "SENDER": "moi@example.com"
                },
                "inheritEnv": ["GITHUB_TOKEN"],
                "_note": "interne"
            },
            "mail": { "command": "mail", "env": { "API_KEY": "${API_KEY}" } },
            "resend": { "command": "resend", "env": { "API_KEY": "${API_KEY}" } },
            "github": { "command": "gh-mcp", "env": { "GH_TOKEN": "${GH_TOKEN}" } },
            "stripe": { "url": "https://mcp.stripe.example/mcp" },
            "context7": { "command": "npx", "args": ["context7"] },
            "exa": { "command": "npx", "env": { "EXA_API_KEY": "${EXA_API_KEY}" } },
            "phonesimulator": { "command": "phonesimulator", "scope": "global" },
            "kilnshell": { "command": "kilnshell" }
        })
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
        let open = crate::tenant::open_servers(&servers, &tenants);
        (tenants.get("acme").unwrap().clone(), servers, open)
    }

    fn tenant_vault(name: &str) -> Result<Option<String>, String> {
        Ok(match name {
            "SB" => Some("sb-acme".into()),
            "MAIL_KEY" => Some("mail-acme".into()),
            "API_KEY" => Some("resend-acme".into()),
            _ => None,
        })
    }

    #[test]
    fn export_d_un_tenant_ses_serveurs_et_ses_secrets_seulement() {
        let (acme, servers, open) = tenant_fixture();
        // Dans son coffre : API_KEY (resend, non déclaré), pas GH_TOKEN.
        let stored = ["SB", "MAIL_KEY", "API_KEY"].map(String::from).into();
        let out =
            tenant_bundle(&acme, &servers, &open, &stored, "/Users/moi", &tenant_vault).unwrap();
        let exported = out.config["mcpServers"].as_object().unwrap();
        let names: Vec<&str> = exported.keys().map(String::as_str).collect();
        // Déclarés, à compte avec ses secrets, globaux et partagés sans compte. Ni le serveur
        // à compte dont il n'a pas la clé, ni le partagé à notre compte, ni un serveur fermé.
        assert_eq!(
            names,
            [
                "context7",
                "mail",
                "phonesimulator",
                "resend",
                "stripe",
                "supabase"
            ]
        );
        // Ses secrets, sous le nom que sa config attend. Deux serveurs, la même variable, deux
        // valeurs : un nom par serveur, et la config du second le cite.
        assert_eq!(out.secrets["SUPABASE_ACCESS_TOKEN"], "sb-acme");
        assert_eq!(out.secrets["MAIL_API_KEY"], "mail-acme");
        assert_eq!(out.secrets["RESEND_API_KEY"], "resend-acme");
        assert_eq!(out.secrets.len(), 3);
        assert_eq!(exported["mail"]["env"]["API_KEY"], "${MAIL_API_KEY}");
        assert_eq!(exported["resend"]["env"]["API_KEY"], "${RESEND_API_KEY}");
        // Environnement en liste blanche, chemins portables, rien d'interne.
        let supabase = &exported["supabase"];
        assert_eq!(supabase["command"], "${HOME}/bin/supabase-mcp");
        assert_eq!(supabase["env"]["PATH"], "${HOME}/bin:/usr/bin");
        assert_eq!(supabase["env"]["NODE_OPTIONS"], "--no-warnings");
        assert!(supabase["env"].get("SENDER").is_none());
        assert!(supabase.get("inheritEnv").is_none() && supabase.get("_note").is_none());
        assert!(exported["phonesimulator"].get("scope").is_none());
        // Une valeur en dur de notre config qui ressemble à un secret ne voyage pas.
        let text = format!("{} {:?}", out.config, out.secrets);
        assert!(!text.contains("hub-literal-header"), "{}", text);
        assert!(!text.contains("moi@example.com"), "{}", text);
        // Ce qui reste ici, et ce qui reste à faire chez lui.
        assert!(
            out.left.iter().any(|l| l.starts_with("exa : partage")),
            "{:?}",
            out.left
        );
        assert!(
            out.todo
                .iter()
                .any(|t| t.starts_with("stripe : se connecter")),
            "{:?}",
            out.todo
        );
        assert!(
            out.todo
                .iter()
                .any(|t| t.starts_with("supabase : reglages laisses ici") && t.contains("SENDER")),
            "{:?}",
            out.todo
        );
        assert!(out.secret_names.contains(&"RESEND_API_KEY".to_string()));
    }

    #[test]
    fn export_d_un_tenant_rien_de_notre_machine() {
        let projects = json!({ "projects": { "acme": {
            "workspaces": ["/w/acme"],
            "tenant": "acme",
            "credentials": {
                "remote": { "TOK": "vault:acme/TOK" },
                "userinfo": { "TOK": "vault:acme/TOK" },
                "local": { "TOK": "vault:acme/TOK" },
                "a": { "API_KEY": "vault:acme/A_KEY" },
                "b": { "API_KEY": "vault:acme/B_KEY" }
            },
            "sharedServers": ["docs"]
        } } });
        let tenants = crate::tenant::parse_projects(&projects).unwrap();
        let servers: BTreeMap<String, Value> = json!({
            // Jeton de McpHub dans l'adresse : le serveur reste ici.
            "remote": { "url": "https://x.example/mcp?api_key=HUBQUERY&t=${TOK}", "auth": "none" },
            "userinfo": { "url": "https://moi:HUBPASS@x.example/mcp?t=${TOK}", "auth": "none" },
            "local": {
                "command": "srv",
                "args": ["--mode", "fast"],
                "env": { "TOK": "${TOK}", "OWNER": "moi@hub.example" },
                "note": "HUBNOTE",
                "launch": { "app": "HUBLAUNCH" },
                "cwd": "/Users/moi/HUBPROJECT",
                "sandbox": { "allowRead": ["/Users/moi/HUBPRIVATE"] },
                "requestTimeoutSecs": 30
            },
            "a": { "command": "a", "env": { "API_KEY": "${API_KEY}" } },
            "b": { "command": "b", "env": { "API_KEY": "${API_KEY}" } },
            "docs": {
                "command": "docs",
                "env": { "PATH": "/usr/bin", "OWNER": "moi@hub.example", "CODE": "HUBCODE" },
                "sandbox": "shield"
            },
            "relay": {
                "url": "https://relay.example/mcp",
                "auth": "none",
                "headers": { "Authorization": "Bearer ${TOK}", "X-Compte": "HUBACCOUNT" }
            }
        })
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
        let open = crate::tenant::open_servers(&servers, &tenants);
        let acme = tenants.get("acme").unwrap().clone();
        // Son coffre a TOK et la clé de `a`, pas celle de `b`.
        let stored = ["TOK", "A_KEY"].map(String::from).into();
        let out = tenant_bundle(&acme, &servers, &open, &stored, "/Users/moi", &|name| {
            Ok(match name {
                "TOK" => Some("tok-acme".into()),
                "A_KEY" => Some("a-acme".into()),
                _ => None,
            })
        })
        .unwrap();
        let text = format!("{} {:?} {:?}", out.config, out.secrets, out.todo);
        for hub in [
            "HUBQUERY",
            "HUBPASS",
            "HUBNOTE",
            "HUBLAUNCH",
            "HUBPROJECT",
            "HUBPRIVATE",
            "HUBCODE",
            "HUBACCOUNT",
            "hub.example",
        ] {
            assert!(!text.contains(hub), "{} exporte : {}", hub, text);
        }
        let exported = out.config["mcpServers"].as_object().unwrap();
        for server in ["remote", "userinfo"] {
            assert!(!exported.contains_key(server), "{} exporte", server);
            assert!(
                out.left
                    .iter()
                    .any(|l| l.starts_with(&format!("{} : une valeur en dur", server))),
                "{:?}",
                out.left
            );
        }
        // Ce qui fait tourner le serveur part ; ce qui décrit notre machine reste, et c'est dit.
        assert_eq!(exported["local"]["args"], json!(["--mode", "fast"]));
        assert_eq!(exported["local"]["requestTimeoutSecs"], 30);
        assert_eq!(exported["local"]["env"], json!({ "TOK": "${TOK}" }));
        assert_eq!(exported["docs"]["env"], json!({ "PATH": "/usr/bin" }));
        assert_eq!(exported["docs"]["sandbox"], "shield");
        assert_eq!(
            exported["relay"]["headers"],
            json!({ "Authorization": "Bearer ${TOK}" })
        );
        for expected in ["local : reglages", "docs : reglages", "relay : reglages"] {
            assert!(
                out.todo.iter().any(|t| t.starts_with(expected)),
                "{} : {:?}",
                expected,
                out.todo
            );
        }
        // Même variable, deux secrets : la clé absente de `b` ne devient jamais celle de `a`.
        assert_eq!(exported["a"]["env"]["API_KEY"], "${A_API_KEY}");
        assert_eq!(exported["b"]["env"]["API_KEY"], "${B_API_KEY}");
        assert_eq!(out.secrets["A_API_KEY"], "a-acme");
        assert!(!out.secrets.contains_key("B_API_KEY"));
        assert!(out.secret_names.contains(&"B_API_KEY".to_string()));
    }

    #[test]
    fn texte_d_un_fichier_recu_affiche_sans_piege() {
        assert_eq!(printable("stripe : se connecter"), "stripe : se connecter");
        assert_eq!(printable("a\u{1b}[31mb\u{202e}c\n"), "a?[31mb?c?");
    }

    #[test]
    fn fichier_d_export_d_un_tenant_chiffre_et_relu() {
        let (acme, servers, open) = tenant_fixture();
        let stored = ["SB", "MAIL_KEY"].map(String::from).into();
        let out =
            tenant_bundle(&acme, &servers, &open, &stored, "/Users/moi", &tenant_vault).unwrap();
        assert!(tenant_bundle_json("acme", &out, "trop court").is_err());
        let pass = "une phrase de passe assez longue";
        let bundle = tenant_bundle_json("acme", &out, pass).unwrap();
        assert_eq!(bundle["format"], FORMAT);
        let text = bundle.to_string();
        assert!(
            !text.contains("sb-acme") && !text.contains("mail-acme"),
            "{}",
            text
        );
        let plain = decrypt(&bundle["secrets"], pass).unwrap();
        let values: Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!(values["SUPABASE_ACCESS_TOKEN"], "sb-acme");
        assert!(decrypt(&bundle["secrets"], "une autre phrase de passe").is_err());
    }

    #[test]
    fn hexadecimal_invalide_refuse_sans_paniquer() {
        assert_eq!(unhex("00ff10").unwrap(), vec![0, 255, 16]);
        assert_eq!(unhex("").unwrap(), Vec::<u8>::new());
        // Un caractère multi-octet à cheval sur une paire, un signe, un espace : refusés.
        for bad in ["aéb", "+f", "-1", " f", "0g", "abc"] {
            assert!(unhex(bad).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn chiffrement_aller_retour() {
        let b = encrypt(b"{\"A\":\"1\"}", "une phrase assez longue").unwrap();
        assert_eq!(
            decrypt(&b, "une phrase assez longue").unwrap(),
            b"{\"A\":\"1\"}"
        );
        assert!(decrypt(&b, "mauvaise phrase de passe").is_err());
        let mut altered = b.clone();
        let d = altered["data"].as_str().unwrap().to_string();
        let flipped = if d.ends_with('0') {
            format!("{}1", &d[..d.len() - 1])
        } else {
            format!("{}0", &d[..d.len() - 1])
        };
        altered["data"] = json!(flipped);
        assert!(decrypt(&altered, "une phrase assez longue").is_err());
        assert!(!b.to_string().contains("\"1\""));
    }

    #[test]
    fn config_portable_sans_secret() {
        let cfg = json!({"mcpServers": {
            "gh": {"command": "/Users/a/.local/bin/gh-mcp", "args": ["--token", "ghp_x", "--dir=/Users/a/code", "--api-key=k1"],
                   "env": {"GITHUB_TOKEN": "ghp_x", "MODE": "fast", "REF": "${OTHER}"}},
            "remote": {"url": "https://x.dev/mcp", "headers": {"Authorization": "Bearer abc", "X-Trace": "1"}}
        }});
        let (out, moved, refs) = portable_config(&cfg, "/Users/a");
        let txt = out.to_string();
        assert!(
            !txt.contains("ghp_x") && !txt.contains("abc") && !txt.contains("k1"),
            "{}",
            txt
        );
        assert_eq!(
            out["mcpServers"]["gh"]["command"],
            "${HOME}/.local/bin/gh-mcp"
        );
        assert_eq!(out["mcpServers"]["gh"]["args"][2], "--dir=${HOME}/code");
        assert_eq!(
            out["mcpServers"]["gh"]["env"]["GITHUB_TOKEN"],
            "${GITHUB_TOKEN}"
        );
        assert_eq!(out["mcpServers"]["gh"]["env"]["MODE"], "fast");
        assert_eq!(
            out["mcpServers"]["remote"]["headers"]["Authorization"],
            "Bearer ${REMOTE_TOKEN}"
        );
        assert_eq!(out["mcpServers"]["remote"]["headers"]["X-Trace"], "1");
        assert_eq!(moved.get("GITHUB_TOKEN").map(|s| s.as_str()), Some("ghp_x"));
        assert!(refs.contains(&"OTHER".to_string()) && refs.contains(&"REMOTE_TOKEN".to_string()));
    }
}
