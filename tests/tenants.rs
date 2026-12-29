//! Cloisonnement des tenants, de bout en bout : le vrai binaire (`McpHub stdio`), un faux
//! serveur MCP qui renvoie ce qu'il reçoit dans son environnement, un coffre fichier et un
//! projects.json temporaires. Jamais la config, les projets ni le Trousseau de l'utilisateur.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

/// Faux serveur : l'outil `get_identity` (désigné dans `responseCache.tools`, donc mis en
/// cache) renvoie le jeton, le
/// HOME, la clé .p8 littérale et une variable héritée du démon qu'il a reçus.
const FAKE_SERVER: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"get_identity","description":"Identity","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"method":"prompts/get"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"messages":[]}}\n' "$id" ;;
    *'"method":"resources/read"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"contents":[]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      if [ -n "$FAKE_SLOW" ]; then sleep "$FAKE_SLOW"; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"token=%s home=%s p8=%s leak=%s ssh=%s"}]}}\n' "$id" "$TOKEN" "$HOME" "$P8" "$LEAK" "$SSH_AUTH_SOCK" ;;
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;

struct Fixture {
    root: PathBuf,
    hub: PathBuf,
    acme: PathBuf,
    homes: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("tenant-iso-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hub = root.join("hub");
        let acme = root.join("clients").join("acme");
        let homes = root.join("homes");
        for dir in [
            &hub,
            &acme,
            &root.join("sofapp"),
            &hub.join("tenants").join("acme"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let script = root.join("fake-server.sh");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        let server = |token: &str| {
            json!({
                "command": "/bin/sh",
                "args": [script.to_string_lossy()],
                "env": {
                    "TOKEN": token,
                    "PATH": "/usr/bin:/bin",
                    "P8": "/hub/private_keys/AuthKey.p8"
                },
                "inheritEnv": ["LEAK"],
                "sandbox": false
            })
        };
        let config = json!({
            "servers": { "svc": server("${HUB_TOKEN}"), "other": server("${HUB_TOKEN}") },
            "settings": {
                "preload": "none",
                "responseCache": { "tools": ["svc__get_identity", "other__get_identity"] }
            }
        });
        std::fs::write(
            hub.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        // Coffre McpHub (fichier, hors Trousseau) et coffre du tenant.
        std::fs::write(hub.join("secrets.env"), "HUB_TOKEN=hub-secret\n").unwrap();
        std::fs::write(
            hub.join("tenants").join("acme").join("secrets.env"),
            "ACME_TOKEN=acme-secret\n",
        )
        .unwrap();
        let projects = json!({
            "projects": {
                "sofapp": { "workspaces": [root.join("sofapp")], "allowedServers": ["*"] },
                "acme": {
                    "workspaces": [acme],
                    "tenant": "acme",
                    "credentials": { "svc": { "TOKEN": "vault:acme/ACME_TOKEN" } },
                    "sharedServers": []
                }
            }
        });
        std::fs::write(
            hub.join("projects.json"),
            serde_json::to_string_pretty(&projects).unwrap(),
        )
        .unwrap();
        Self {
            root,
            hub,
            acme,
            homes,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_McpHub"));
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.join("user-home"))
            .env("MCPHUB_HOME", &self.hub)
            .env("MCPHUB_VAULT_BACKEND", "file")
            .env("MCPHUB_PROJECTS", self.hub.join("projects.json"))
            .env("MCPHUB_TENANT_HOMES", &self.homes)
            .env("LEAK", "daemon-only")
            .env("SSH_AUTH_SOCK", "/tmp/agent.sock");
        cmd
    }

    fn start(&self) -> Hub {
        self.start_with(self.command())
    }

    /// Comme `start`, avec une commande dont l'environnement a été complété.
    fn start_with(&self, mut command: Command) -> Hub {
        let mut child = command
            .arg("stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if std::env::var("MCPHUB_TEST_STDERR").is_ok() {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .spawn()
            .expect("McpHub stdio");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut hub = Hub {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 1,
        };
        hub.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {} }),
        );
        hub
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Hub {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Hub {
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let stdin = self.stdin.as_mut().expect("entree standard ouverte");
        writeln!(stdin, "{}", line).unwrap();
        stdin.flush().unwrap();
        loop {
            let mut buf = String::new();
            assert!(
                self.stdout.read_line(&mut buf).unwrap() > 0,
                "McpHub s'est arrete"
            );
            let Ok(msg) = serde_json::from_str::<Value>(&buf) else {
                continue;
            };
            if msg.get("id") == Some(&json!(id)) {
                return msg;
            }
        }
    }

    /// `mcphub_call` avec le dossier de l'appelant ; renvoie le texte ou l'erreur.
    fn call(
        &mut self,
        server: &str,
        working_dir: Option<&Path>,
        cwd: Option<&Path>,
    ) -> Result<String, String> {
        let mut ctx = serde_json::Map::new();
        if let Some(w) = working_dir {
            ctx.insert("working_dir".into(), json!(w));
        }
        if let Some(c) = cwd {
            ctx.insert("cwd".into(), json!(c));
        }
        let mut args = json!({ "server": server, "tool": "get_identity", "arguments": {} });
        if !ctx.is_empty() {
            args["_mcphub_context"] = Value::Object(ctx);
        }
        let resp = self.request(
            "tools/call",
            json!({ "name": "mcphub_call", "arguments": args }),
        );
        if let Some(err) = resp.get("error") {
            return Err(err["message"].as_str().unwrap_or_default().to_string());
        }
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if resp["result"]["isError"] == json!(true) {
            return Err(text);
        }
        Ok(text)
    }
}

impl Hub {
    /// Arrêt propre : fin de l'entrée standard, puis attente de la sortie du processus.
    fn finish(mut self) {
        drop(self.stdin.take());
        for _ in 0..100 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn direct_reads_require_a_workspace_for_project_owned_servers() {
    let fx = Fixture::new("read-policy");
    let path = fx.hub.join("projects.json");
    let mut projects = read_json(&path);
    projects["projects"]["sofapp"]["ownedServers"] = json!(["other"]);
    std::fs::write(path, projects.to_string()).unwrap();
    let mut hub = fx.start();
    for (method, field, value, expected) in [
        ("prompts/get", "name", "outline", "messages"),
        ("resources/read", "uri", "demo://example", "contents"),
    ] {
        let denied = hub.request(
            method,
            json!({(field): format!("OTHER__{value}"),
                "_mcphub_context": {"working_dir": fx.root.join("sofapp")}}),
        );
        assert_eq!(denied["error"]["code"], -32001, "{denied}");
        assert_eq!(denied["error"]["data"]["policy"], "project");
        assert!(denied.get("result").is_none());
        let allowed = hub.request(method, json!({(field): format!("svc__{value}")}));
        assert_eq!(allowed["result"][expected], json!([]), "{allowed}");
    }
    hub.finish();
}

#[test]
fn un_tenant_n_utilise_jamais_les_jetons_mcphub_et_inversement() {
    let fx = Fixture::new("isolation");
    let mut hub = fx.start();
    let sofapp = fx.root.join("sofapp");
    let acme_src = fx.acme.join("site").join("src");

    // Sans dossier connu, puis depuis un projet McpHub : comptes McpHub.
    for wd in [None, Some(sofapp.as_path())] {
        let out = hub.call("svc", wd, None).unwrap();
        assert!(out.contains("token=hub-secret"), "{}", out);
        assert!(!out.contains("acme-secret"), "{}", out);
    }

    // Direct stdio scripts pass the public workspace fields, without a native envelope.
    let scoped = hub.request("tools/call", json!({
        "name":"mcphub_call",
        "arguments": {"server":"svc", "tool":"get_identity", "arguments":{}, "working_dir": acme_src}
    }));
    let identity = scoped["result"]["content"][0]["text"].as_str().unwrap();
    assert!(identity.contains("token=acme-secret"));
    assert!(!identity.contains("hub-secret"));

    // Depuis le dossier du tenant : son instance, son jeton, rien du démon.
    let out = hub.call("svc", Some(&acme_src), None).unwrap();
    assert!(out.contains("token=acme-secret"), "{}", out);
    assert!(!out.contains("hub-secret"), "{}", out);
    assert!(
        out.contains(&format!(
            "home={}",
            fx.homes.join("acme").join("home").display()
        )),
        "{}",
        out
    );
    assert!(
        out.contains("p8= "),
        "cle .p8 McpHub non transmise : {}",
        out
    );
    assert!(
        out.contains("leak= "),
        "variable du demon non transmise : {}",
        out
    );
    assert!(out.ends_with("ssh="), "agent SSH non transmis : {}", out);

    // Lecture mise en cache : chaque périmètre garde la sienne.
    let again = hub.call("svc", None, None).unwrap();
    assert!(
        again.contains("token=hub-secret"),
        "cache partage avec le tenant : {}",
        again
    );
    let again = hub.call("svc", None, Some(&fx.acme)).unwrap();
    assert!(
        again.contains("token=acme-secret"),
        "dossier courant du client ignore : {}",
        again
    );

    // Depuis le tenant, un serveur qui n'est pas le sien est refusé (pas de repli McpHub).
    let err = hub.call("other", Some(&fx.acme), None).unwrap_err();
    assert!(err.contains("tenant acme"), "{}", err);

    // Une instance de tenant ne s'appelle jamais par son nom, d'où qu'on vienne.
    for wd in [None, Some(sofapp.as_path()), Some(fx.acme.as_path())] {
        let err = hub.call("svc@acme", wd, None).unwrap_err();
        assert!(err.contains("instance de tenant"), "{}", err);
    }

    // Un client lancé dans le dossier du tenant ne vise pas un autre dossier.
    let err = hub.call("svc", Some(&sofapp), Some(&fx.acme)).unwrap_err();
    assert!(err.contains("tenant acme"), "{}", err);
    hub.finish();

    // Journal d'audit : le tenant de chaque appel, jamais la valeur d'un secret. Écrit en
    // tâche de fond : on lui laisse quelques instants.
    let expected = |entries: &[Value]| {
        entries
            .iter()
            .any(|e| e["tenant"] == "acme" && e["status"] == "ok" && e["server"] == "svc")
            && entries
                .iter()
                .any(|e| e["tenant"] == "acme" && e["decision"] == "deny" && e["server"] == "other")
            && entries
                .iter()
                .any(|e| e.get("tenant").is_none() && e["status"] == "ok")
    };
    let mut audit = String::new();
    for _ in 0..50 {
        audit = std::fs::read_to_string(fx.hub.join("audit.jsonl")).unwrap_or_default();
        let entries: Vec<Value> = audit
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        if expected(&entries) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let entries: Vec<Value> = audit
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert!(expected(&entries), "{}", audit);
    assert!(!audit.contains("acme-secret") && !audit.contains("hub-secret"));
}

#[test]
fn serveurs_globaux_et_serveurs_a_compte_depuis_un_tenant() {
    let fx = Fixture::new("globaux");
    let path = fx.hub.join("config.json");
    let mut config = read_json(&path);
    let script = fx.root.join("fake-server.sh");
    // Sans aucun compte, marqué global.
    config["servers"]["outil"] = json!({
        "command": "/bin/sh",
        "args": [script.to_string_lossy()],
        "env": { "PATH": "/usr/bin:/bin" },
        "sandbox": false,
        "scope": "global"
    });
    // Sans aucun compte, mais il lit des fichiers : une instance par client.
    config["servers"]["fichiers"] = config["servers"]["outil"].clone();
    config["servers"]["fichiers"]["scope"] = json!("tenant");
    // Marqué global alors qu'il porte un secret de McpHub.
    config["servers"]["piege"] = config["servers"]["svc"].clone();
    config["servers"]["piege"]["scope"] = json!("global");
    // Marqué global alors qu'une de ses variables en dur porte un nom de secret.
    config["servers"]["faux"] = config["servers"]["outil"].clone();
    config["servers"]["faux"]["env"]["API_TOKEN"] = json!("en-dur");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut hub = fx.start();

    // Le garde-fou ferme le serveur aux tenants et dit pourquoi, sans citer la valeur.
    let err = hub.call("faux", Some(&fx.acme), None).unwrap_err();
    assert!(err.contains("refuse comme tel"), "{}", err);
    assert!(
        err.contains("API_TOKEN") && !err.contains("en-dur"),
        "{}",
        err
    );
    assert!(
        hub.call("faux", None, None).is_ok(),
        "hors tenant, inchange"
    );

    // Global : répond depuis le dossier du tenant, sans rien déclarer chez lui, par l'instance
    // McpHub (qui ne porte aucun jeton).
    let out = hub.call("outil", Some(&fx.acme), None).unwrap();
    assert!(out.starts_with("token= home="), "{}", out);
    assert!(
        !out.contains(&fx.homes.join("acme").display().to_string()),
        "{}",
        out
    );

    // Par client : sa propre instance, son propre dossier personnel. Ailleurs, celle de McpHub.
    if cfg!(target_os = "macos") {
        let own = format!("home={}", fx.homes.join("acme").join("home").display());
        let out = hub.call("fichiers", Some(&fx.acme), None).unwrap();
        assert!(out.contains(&own), "{}", out);
        let out = hub.call("fichiers", None, None).unwrap();
        assert!(!out.contains(&own), "{}", out);
    }

    // Le garde-fou : marqué global avec un secret McpHub, il ne répond jamais avec ce secret.
    let err = hub.call("piege", Some(&fx.acme), None).unwrap_err();
    assert!(!err.contains("hub-secret"), "{}", err);
    assert!(err.contains("tenant acme"), "{}", err);
    let out = hub.call("piege", None, None).unwrap();
    assert!(
        out.contains("token=hub-secret"),
        "hors tenant, inchange : {}",
        out
    );

    // Serveur à compte non déclaré par le tenant : refusé tant que son coffre n'a pas le secret,
    // puis sa propre instance avec ce secret. Jamais celui de McpHub.
    let err = hub.call("other", Some(&fx.acme), None).unwrap_err();
    assert!(err.contains("vault set --tenant acme TOKEN"), "{}", err);
    std::fs::write(
        fx.hub.join("tenants").join("acme").join("secrets.env"),
        "ACME_TOKEN=acme-secret\nTOKEN=acme-other\n",
    )
    .unwrap();
    let out = hub.call("other", Some(&fx.acme), None).unwrap();
    assert!(out.contains("token=acme-other"), "{}", out);
    assert!(!out.contains("hub-secret"), "{}", out);
    assert!(
        out.contains(&format!(
            "home={}",
            fx.homes.join("acme").join("home").display()
        )),
        "{}",
        out
    );
    hub.finish();
}

#[test]
fn export_d_un_tenant_vers_son_propre_mcphub() {
    let fx = Fixture::new("export");
    let path = fx.hub.join("config.json");
    let mut config = read_json(&path);
    let script = fx.root.join("fake-server.sh");
    config["servers"]["outil"] = json!({
        "command": "/bin/sh",
        "args": [script.to_string_lossy()],
        "env": { "PATH": "/usr/bin:/bin" },
        "sandbox": false,
        "scope": "global"
    });
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let file = fx.root.join("acme.sync.json");
    let pass = "une phrase de passe assez longue";

    let out = fx
        .command()
        .args(["tenant", "export", "acme"])
        .arg(&file)
        .env("MCPHUB_SYNC_PASSPHRASE", pass)
        .output()
        .unwrap();
    let summary = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{}{}",
        summary,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(summary.contains("outil, svc"), "{}", summary);
    assert!(summary.contains("tenant rm acme"), "{}", summary);

    // Jamais par-dessus un fichier existant, et lisible par son seul propriétaire.
    let again = fx
        .command()
        .args(["tenant", "export", "acme"])
        .arg(&file)
        .env("MCPHUB_SYNC_PASSPHRASE", pass)
        .output()
        .unwrap();
    assert!(!again.status.success(), "fichier existant ecrase");
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{:o}", mode);
    }

    // Le fichier : ni secret en clair, ni rien du coffre ou des réglages de McpHub.
    let text = std::fs::read_to_string(&file).unwrap();
    for absent in [
        "acme-secret",
        "hub-secret",
        "HUB_TOKEN",
        "private_keys",
        "LEAK",
    ] {
        assert!(!text.contains(absent), "{} dans le fichier", absent);
    }
    let bundle: Value = serde_json::from_str(&text).unwrap();
    let servers = bundle["config"]["mcpServers"].as_object().unwrap();
    assert!(
        !servers.contains_key("other"),
        "serveur sans secret du tenant"
    );
    assert_eq!(servers["svc"]["env"]["TOKEN"], "${TOKEN}");
    assert!(servers["outil"].get("scope").is_none());

    // Mauvaise phrase de passe : rien n'est importé.
    let hub2 = fx.root.join("hub-client");
    let import = |pass: &str| {
        let mut cmd = fx.command();
        cmd.env("MCPHUB_HOME", &hub2)
            .env("MCPHUB_PROJECTS", hub2.join("projects.json"))
            .env("MCPHUB_SYNC_PASSPHRASE", pass)
            .args(["sync", "import"])
            .arg(&file)
            .arg("--secrets");
        cmd.output().unwrap()
    };
    assert!(!import("une autre phrase de passe").status.success());
    assert!(!hub2.join("config.json").exists());
    assert!(!hub2.join("secrets.env").exists());

    // Chez le client : import, puis ses serveurs répondent avec ses clés, sans tenant.
    let done = import(pass);
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let mut cmd = fx.command();
    cmd.env("MCPHUB_HOME", &hub2)
        .env("MCPHUB_PROJECTS", hub2.join("projects.json"));
    let mut hub = fx.start_with(cmd);
    let out = hub.call("svc", None, None).unwrap();
    assert!(out.contains("token=acme-secret"), "{}", out);
    assert!(
        out.contains("p8= ") && out.contains("leak= "),
        "reglages de McpHub : {}",
        out
    );
    assert!(hub.call("outil", None, None).is_ok());
    assert!(hub.call("other", None, None).is_err());
    hub.finish();
}

#[test]
fn une_confirmation_ne_vaut_que_pour_son_perimetre() {
    let fx = Fixture::new("confirmation");
    let path = fx.hub.join("config.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["settings"]["permissions"] = json!({
        "confirmVia": "token",
        "rules": [{ "server": "svc", "tool": "get_identity", "action": "confirm" }]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut hub = fx.start();
    let call = |hub: &mut Hub, wd: Option<&Path>, token: Option<&str>| {
        let mut args = json!({ "server": "svc", "tool": "get_identity", "arguments": {} });
        if let Some(w) = wd {
            args["_mcphub_context"] = json!({ "working_dir": w });
        }
        if let Some(t) = token {
            args["confirmation_token"] = json!(t);
        }
        hub.request(
            "tools/call",
            json!({ "name": "mcphub_call", "arguments": args }),
        )
    };
    // Jeton délivré pour le compte McpHub.
    let asked = call(&mut hub, None, None);
    let token = asked["result"]["_meta"]["mcphub"]["confirmation_token"]
        .as_str()
        .unwrap()
        .to_string();
    // Présenté depuis le dossier du tenant : refusé, l'appel ne part pas.
    let reused = call(&mut hub, Some(&fx.acme), Some(&token));
    let text = reused.to_string();
    assert!(!text.contains("token=acme-secret"), "{}", text);
    assert!(text.contains("Jeton de confirmation invalide"), "{}", text);
    // La demande faite depuis le tenant nomme son instance : l'utilisateur sait quel compte.
    let tenant_ask = call(&mut hub, Some(&fx.acme), None).to_string();
    assert!(tenant_ask.contains("svc@acme"), "{}", tenant_ask);
}

#[test]
fn gestion_des_serveurs_par_l_agent() {
    let fx = Fixture::new("admin");
    let path = fx.hub.join("config.json");
    let mut config = read_json(&path);
    config["settings"]["permissions"] = json!({ "confirmVia": "token" });
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let projects_path = fx.hub.join("projects.json");
    let mut projects = read_json(&projects_path);
    projects["projects"]["acme"]["sharedServers"] = json!(["mcphub"]);
    std::fs::write(
        &projects_path,
        serde_json::to_string_pretty(&projects).unwrap(),
    )
    .unwrap();
    let mut hub = fx.start();
    let admin =
        |hub: &mut Hub, tool: &str, arguments: Value, wd: Option<&Path>, token: Option<&str>| {
            let mut args = json!({ "server": "mcphub", "tool": tool, "arguments": arguments });
            if let Some(w) = wd {
                args["_mcphub_context"] = json!({ "working_dir": w });
            }
            if let Some(t) = token {
                args["confirmation_token"] = json!(t);
            }
            hub.request(
                "tools/call",
                json!({ "name": "mcphub_call", "arguments": args }),
            )
        };
    let text = |resp: &Value| -> Value {
        serde_json::from_str(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("null"),
        )
        .unwrap_or(Value::Null)
    };

    // Liste : le serveur utilisé par le tenant est signalé, la valeur du jeton n'apparaît pas.
    let listed = admin(&mut hub, "servers_list", json!({}), None, None);
    let listed_text = listed.to_string();
    assert!(!listed_text.contains("hub-secret"), "{}", listed_text);
    let rows = text(&listed);
    let svc = rows["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "svc")
        .unwrap()
        .clone();
    assert_eq!(svc["tenants"], json!(["acme"]));
    let revision = rows["revision"].as_str().unwrap().to_string();

    // Désactiver : sans confirmation, avec sauvegarde.
    let off = admin(
        &mut hub,
        "server_disable",
        json!({ "name": "other", "revision": revision }),
        None,
        None,
    );
    assert_eq!(text(&off)["ok"], true, "{}", off);
    assert_eq!(read_json(&path)["servers"]["other"]["disabled"], true);
    assert!(std::fs::read_dir(fx.hub.join("backups")).unwrap().count() >= 1);

    // Même avec "mcphub" partagé, aucune modification depuis le dossier du tenant.
    let from_tenant = admin(
        &mut hub,
        "server_enable",
        json!({ "name": "other" }),
        Some(&fx.acme),
        None,
    )
    .to_string();
    assert!(from_tenant.contains("toujours refuse"), "{}", from_tenant);
    assert_eq!(read_json(&path)["servers"]["other"]["disabled"], true);
    let list_from_tenant =
        admin(&mut hub, "servers_list", json!({}), Some(&fx.acme), None).to_string();
    assert!(
        list_from_tenant.contains("toujours refuse"),
        "{}",
        list_from_tenant
    );

    // Ajouter : confirmation obligatoire, puis ajout avec le jeton.
    let add_args = json!({ "name": "extra", "command": "/bin/echo", "env": { "EXTRA_TOKEN": "${EXTRA_ABSENT_TOKEN}" } });
    let asked = admin(&mut hub, "server_add", add_args.clone(), None, None);
    assert_eq!(
        asked["result"]["_meta"]["mcphub"]["status"], "confirmation_required",
        "{}",
        asked
    );
    assert!(read_json(&path)["servers"].get("extra").is_none());
    let token = asked["result"]["_meta"]["mcphub"]["confirmation_token"]
        .as_str()
        .unwrap()
        .to_string();
    let added = text(&admin(&mut hub, "server_add", add_args, None, Some(&token)));
    assert_eq!(added["ok"], true, "{}", added);
    assert_eq!(added["missingVariables"], json!(["EXTRA_ABSENT_TOKEN"]));
    assert_eq!(read_json(&path)["servers"]["extra"]["sandbox"], "shield");

    // Secret en clair : refusé, même avec confirmation.
    let leak =
        json!({ "name": "leak", "command": "/bin/echo", "env": { "API_KEY": "plain-value-123" } });
    let asked = admin(&mut hub, "server_add", leak.clone(), None, None);
    let token = asked["result"]["_meta"]["mcphub"]["confirmation_token"]
        .as_str()
        .unwrap()
        .to_string();
    let refused = admin(&mut hub, "server_add", leak, None, Some(&token));
    assert_eq!(refused["result"]["isError"], true, "{}", refused);
    assert!(read_json(&path)["servers"].get("leak").is_none());
    hub.finish();
}

#[test]
fn secret_absent_bloque_l_instance_sans_repli() {
    let fx = Fixture::new("manquant");
    std::fs::write(fx.hub.join("tenants").join("acme").join("secrets.env"), "").unwrap();
    let mut hub = fx.start();
    let err = hub.call("svc", Some(&fx.acme), None).unwrap_err();
    assert!(err.contains("ACME_TOKEN"), "{}", err);
    assert!(!err.contains("hub-secret"), "{}", err);
}

#[test]
fn projects_json_invalide_refuse_les_appels_situes() {
    let fx = Fixture::new("invalide");
    std::fs::write(fx.hub.join("projects.json"), "{ pas du json").unwrap();
    let mut hub = fx.start();
    let err = hub.call("svc", Some(&fx.acme), None).unwrap_err();
    assert!(err.contains("projects.json invalide"), "{}", err);
}

#[test]
fn cli_tenant_et_coffre_du_tenant() {
    let fx = Fixture::new("cli");
    let beta = fx.root.join("clients").join("beta");
    std::fs::create_dir_all(&beta).unwrap();
    let run = |args: &[&str], stdin: Option<&str>| {
        let mut child = fx
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(input) = stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        )
    };

    let (ok, out) = run(
        &["tenant", "add", "beta", "--dir", beta.to_str().unwrap()],
        None,
    );
    assert!(ok, "{}", out);
    let backups = std::fs::read_dir(&fx.hub)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("projects.json.avant-tenant-beta-")
        })
        .count();
    assert_eq!(backups, 1, "sauvegarde de projects.json");

    // Secret du tenant : dans son coffre, pas dans celui de McpHub.
    let (ok, out) = run(
        &["vault", "set", "--tenant", "beta", "BETA_TOKEN"],
        Some("beta-secret\n"),
    );
    assert!(ok, "{}", out);
    assert!(!out.contains("beta-secret"), "valeur affichee : {}", out);
    let tenant_env =
        std::fs::read_to_string(fx.hub.join("tenants").join("beta").join("secrets.env")).unwrap();
    assert!(tenant_env.contains("BETA_TOKEN=beta-secret"));
    let hub_env = std::fs::read_to_string(fx.hub.join("secrets.env")).unwrap();
    assert!(!hub_env.contains("BETA_TOKEN"));

    // Tenant inconnu : refusé (pas de secret rangé au mauvais endroit).
    let (ok, _) = run(&["vault", "set", "--tenant", "gamma", "X"], Some("x\n"));
    assert!(!ok);

    let (ok, out) = run(&["tenant", "list"], None);
    assert!(ok, "{}", out);
    assert!(out.contains("beta") && out.contains("acme"), "{}", out);

    // rm efface tout le coffre du tenant et le retire de projects.json.
    let (ok, out) = run(&["tenant", "rm", "beta", "--yes"], None);
    assert!(ok, "{}", out);
    assert!(!fx.hub.join("tenants").join("beta").exists());
    let projects: Value =
        serde_json::from_str(&std::fs::read_to_string(fx.hub.join("projects.json")).unwrap())
            .unwrap();
    assert!(projects["projects"]["beta"].get("tenant").is_none());
    assert_eq!(
        projects["projects"]["acme"]["tenant"], "acme",
        "les autres tenants restent"
    );
    // Le coffre McpHub n'a pas bougé.
    assert_eq!(
        std::fs::read_to_string(fx.hub.join("secrets.env")).unwrap(),
        "HUB_TOKEN=hub-secret\n"
    );
}

// ---------------------------------------------------------------------------
// Écran Client accounts : routes HTTP du tableau de bord (`McpHub serve`)
// ---------------------------------------------------------------------------

struct Daemon {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Vrai dès que le démon répond en HTTP, faux s'il s'est arrêté (port déjà pris).
fn answers_http(child: &mut std::process::Child, port: u16) -> bool {
    use std::io::Read;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if child.try_wait().unwrap().is_some() {
            return false;
        }
        if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let probe = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", port);
            let mut head = [0u8; 5];
            if stream.write_all(probe.as_bytes()).is_ok()
                && stream.read_exact(&mut head).is_ok()
                && &head == b"HTTP/"
            {
                return true;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "le demon n'ecoute pas"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

impl Daemon {
    fn start(fx: &Fixture) -> Self {
        // Un port libre au moment du choix peut être repris par un autre test (plusieurs démons
        // tournent en parallèle), et une connexion vers ce port peut se connecter à elle-même :
        // on attend une vraie réponse HTTP de ce démon, et on relance sur un autre port s'il
        // s'est arrêté.
        let mut started = None;
        for _ in 0..5 {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut child = fx
                .command()
                .arg("serve")
                .env("MCPHUB_INSTANCE", "clienthttp")
                .env("MCPHUB_PORT", port.to_string())
                .env("MCPHUB_AUTO_UPDATE", "0")
                .env("MCPHUB_NO_DIALOG", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(if std::env::var("MCPHUB_TEST_STDERR").is_ok() {
                    Stdio::inherit()
                } else {
                    Stdio::null()
                })
                .spawn()
                .expect("McpHub serve");
            if answers_http(&mut child, port) {
                started = Some((child, port));
                break;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let (child, port) = started.expect("McpHub serve n'a démarré sur aucun des 5 ports");
        // Le jeton est créé par le démon à la première requête.
        let mut daemon = Self {
            child,
            port,
            token: String::new(),
        };
        let (status, _) = daemon.raw("GET", "/api/tenants", None, None, None);
        assert_eq!(status, 401);
        daemon.token = std::fs::read_to_string(fx.hub.join("auth-token"))
            .expect("jeton du demon")
            .trim()
            .to_string();
        daemon
    }

    /// Requête comme le tableau de bord : Host et Origin locaux, jeton Bearer.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, String) {
        let origin = format!("http://127.0.0.1:{}", self.port);
        self.raw(
            method,
            path,
            body.map(|b| b.to_string()),
            Some(&self.token),
            Some(&origin),
        )
    }

    fn json(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let (status, text) = self.call(method, path, body);
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn raw(
        &self,
        method: &str,
        path: &str,
        body: Option<String>,
        token: Option<&str>,
        origin: Option<&str>,
    ) -> (u16, String) {
        use std::io::Read;
        let body = body.unwrap_or_default();
        let mut request = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            method,
            path,
            self.port,
            body.len()
        );
        if let Some(t) = token {
            request.push_str(&format!("Authorization: Bearer {}\r\n", t));
        }
        if let Some(o) = origin {
            request.push_str(&format!("Origin: {}\r\n", o));
        }
        request.push_str("\r\n");
        request.push_str(&body);
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let status = response
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let text = response
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default();
        (status, text)
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn ecran_client_accounts_par_http() {
    let fx = Fixture::new("http");
    // Projets cf-orchestrator (lecture seule) : un projet du client, un projet McpHub.
    let cf_dir = fx.root.join("user-home").join(".cf-orchestrator");
    std::fs::create_dir_all(&cf_dir).unwrap();
    std::fs::write(
        cf_dir.join("projects.json"),
        json!({ "projects": {
            "acme-site": { "type": "pages", "cwd": "/x", "build_cmd": "b", "cf_project_name": "acme-pages", "tenant": "acme" },
            "hub-site": { "type": "pages", "cwd": "/y", "build_cmd": "b", "cf_project_name": "hub-pages" }
        }})
        .to_string(),
    )
    .unwrap();
    let daemon = Daemon::start(&fx);
    let projects_path = fx.hub.join("projects.json");
    let tenant_secrets = fx.hub.join("tenants").join("acme").join("secrets.env");

    // Sans jeton, ou depuis une autre origine : refusé avant toute action.
    let (status, _) = daemon.raw("GET", "/api/tenants", None, None, None);
    assert_eq!(status, 401);
    let evil = json!({ "value": "pirate" }).to_string();
    let (status, _) = daemon.raw(
        "PUT",
        "/api/tenants/acme/secrets/ACME_TOKEN",
        Some(evil),
        Some(&daemon.token),
        Some("http://evil.example"),
    );
    assert_eq!(status, 403);
    assert!(std::fs::read_to_string(&tenant_secrets)
        .unwrap()
        .contains("ACME_TOKEN=acme-secret"));

    // Export du client : phrase de passe exigée, client connu, et jamais sans l'accord donné
    // dans la fenêtre de confirmation (indisponible ici) : aucun secret ne sort.
    let export = |id: &str, pass: &str| {
        daemon.call(
            "POST",
            &format!("/api/tenants/{}/export", id),
            Some(&json!({ "passphrase": pass })),
        )
    };
    assert_eq!(export("acme", "courte").0, 400);
    assert_eq!(export("fantome", "une phrase de passe assez longue").0, 404);
    let (status, text) = export("acme", "une phrase de passe assez longue");
    assert_eq!(status, 403, "{}", text);
    assert!(text.contains("tenant export"), "{}", text);
    assert!(
        !text.contains("bundle") && !text.contains("acme-secret"),
        "{}",
        text
    );

    // Lecture : noms et états seulement, jamais une valeur.
    let (status, text) = daemon.call("GET", "/api/tenants", None);
    assert_eq!(status, 200, "{}", text);
    assert!(
        !text.contains("acme-secret") && !text.contains("hub-secret"),
        "valeur de secret renvoyee : {}",
        text
    );
    let snapshot: Value = serde_json::from_str(&text).unwrap();
    let acme = &snapshot["tenants"][0];
    assert_eq!(acme["id"], "acme");
    assert_eq!(
        acme["servers"][0]["secrets"][0],
        json!({ "var": "TOKEN", "name": "ACME_TOKEN", "present": true, "connector": null })
    );
    assert_eq!(
        acme["cf"]["projects"],
        json!([{ "name": "acme-site", "cf_project_name": "acme-pages", "type": "pages" }])
    );
    let svc = snapshot["available"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "svc")
        .unwrap();
    assert_eq!(svc["required"], json!(["TOKEN"]));
    assert_eq!(svc["optional"], json!(["P8"]));
    let version = snapshot["version"].as_str().unwrap().to_string();

    // Écriture d'un secret : la valeur part au coffre du client et ne revient jamais.
    let (status, text) = daemon.call(
        "PUT",
        "/api/tenants/acme/secrets/ACME_TOKEN",
        Some(&json!({ "value": "acme-rotated" })),
    );
    assert_eq!(status, 200, "{}", text);
    assert!(!text.contains("acme-rotated"));
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["replaced"],
        true
    );
    assert!(std::fs::read_to_string(&tenant_secrets)
        .unwrap()
        .contains("ACME_TOKEN=acme-rotated"));
    // Le coffre McpHub n'est pas touché.
    assert!(std::fs::read_to_string(fx.hub.join("secrets.env"))
        .unwrap()
        .contains("HUB_TOKEN=hub-secret"));

    // Seuls les secrets déclarés par les serveurs du client s'écrivent ici.
    for name in ["HUB_TOKEN", "MCPHUB_OAUTH_SVC", "bad-name"] {
        let (status, _) = daemon.call(
            "PUT",
            &format!("/api/tenants/acme/secrets/{}", name),
            Some(&json!({ "value": "x" })),
        );
        assert_eq!(status, 400, "{}", name);
    }
    let (status, _) = daemon.call(
        "PUT",
        "/api/tenants/acme/secrets/ACME_TOKEN",
        Some(&json!({ "value": "a\nb" })),
    );
    assert_eq!(status, 400);
    let big = json!({ "value": "x".repeat(17 * 1024) });
    let (status, _) = daemon.call("PUT", "/api/tenants/acme/secrets/ACME_TOKEN", Some(&big));
    assert_eq!(status, 413);

    // Serveurs du client : version périmée refusée, puis écriture avec sauvegarde.
    let servers =
        json!({ "servers": { "svc": ["TOKEN", "P8"] }, "shared": ["other"], "version": "0-0" });
    let (status, _) = daemon.json("PUT", "/api/tenants/acme/servers", Some(&servers));
    assert_eq!(status, 409);
    let unknown = json!({ "servers": { "nope": [] }, "shared": [], "version": version });
    let (status, _) = daemon.json("PUT", "/api/tenants/acme/servers", Some(&unknown));
    assert_eq!(status, 400);
    let servers =
        json!({ "servers": { "svc": ["TOKEN", "P8"] }, "shared": ["other"], "version": version });
    let (status, body) = daemon.json("PUT", "/api/tenants/acme/servers", Some(&servers));
    assert_eq!(status, 200, "{}", body);
    assert!(Path::new(body["backup"].as_str().unwrap()).exists());
    let saved = read_json(&projects_path);
    assert_eq!(
        saved["projects"]["acme"]["credentials"]["svc"],
        json!({ "TOKEN": "vault:acme/ACME_TOKEN", "P8": "vault:acme/P8" })
    );
    assert_eq!(saved["projects"]["acme"]["sharedServers"], json!(["other"]));

    // Vérification : le secret P8 manque, sans jamais citer de valeur.
    let (status, body) = daemon.json("POST", "/api/tenants/acme/check", None);
    assert_eq!(status, 200);
    let result = &body["results"][0];
    assert_eq!(result["ok"], false);
    assert!(result["message"].as_str().unwrap().contains("P8"));
    assert!(!body.to_string().contains("acme-rotated"));

    // Ajout d'un client : dossier existant et sans chevauchement.
    let (_, fresh) = daemon.json("GET", "/api/tenants", None);
    let version = fresh["version"].as_str().unwrap().to_string();
    let beta_dir = fx.root.join("clients").join("beta");
    std::fs::create_dir_all(&beta_dir).unwrap();
    let overlap =
        json!({ "id": "beta", "dir": fx.acme.join("sub").to_string_lossy(), "version": version });
    std::fs::create_dir_all(fx.acme.join("sub")).unwrap();
    let (status, _) = daemon.json("POST", "/api/tenants", Some(&overlap));
    assert_eq!(status, 400);
    let add = json!({ "id": "beta", "dir": beta_dir.to_string_lossy(), "version": version });
    let (status, body) = daemon.json("POST", "/api/tenants", Some(&add));
    assert_eq!(status, 200, "{}", body);
    assert_eq!(
        read_json(&projects_path)["projects"]["beta"]["tenant"],
        "beta"
    );

    // Retrait : version exigée, périmée refusée avant la fenêtre ; sans fenêtre validée, rien n'est effacé.
    let (status, _) = daemon.json("DELETE", "/api/tenants/acme", None);
    assert_eq!(status, 400);
    let (status, _) = daemon.json("DELETE", "/api/tenants/acme?version=0-0", None);
    assert_eq!(status, 409);
    let (_, fresh) = daemon.json("GET", "/api/tenants", None);
    let version = fresh["version"].as_str().unwrap().to_string();
    let (status, body) = daemon.json(
        "DELETE",
        &format!("/api/tenants/acme?version={}", version),
        None,
    );
    assert_eq!(status, 403, "{}", body);
    assert_eq!(
        read_json(&projects_path)["projects"]["acme"]["tenant"],
        "acme"
    );
    assert!(tenant_secrets.exists());

    // Audit : l'action et le nom du secret, jamais la valeur (écriture en tâche de fond).
    let audit = fx.hub.join("audit.jsonl");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let text = std::fs::read_to_string(&audit).unwrap_or_default();
        if text.contains("tenant.remove") {
            assert!(text.contains("tenant.secret_set ACME_TOKEN"));
            assert!(text.contains("tenant.servers_set"));
            assert!(!text.contains("acme-rotated"));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "audit incomplet : {}",
            text
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn connexion_des_services_par_http() {
    let fx = Fixture::new("connect");
    let daemon = Daemon::start(&fx);
    let hub_secrets = fx.hub.join("secrets.env");
    let projects_path = fx.hub.join("projects.json");

    // Jeton du compte McpHub : seulement une variable attendue par un serveur de config.json.
    let (status, _) = daemon.raw(
        "PUT",
        "/api/secrets/HUB_TOKEN",
        Some(json!({ "value": "pirate" }).to_string()),
        Some(&daemon.token),
        Some("http://evil.example"),
    );
    assert_eq!(status, 403);
    let (status, text) = daemon.call(
        "PUT",
        "/api/secrets/HUB_TOKEN",
        Some(&json!({ "value": "hub-rotated" })),
    );
    assert_eq!(status, 200, "{}", text);
    assert!(!text.contains("hub-rotated"));
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["replaced"], true);
    assert_eq!(body["written"], json!(["HUB_TOKEN"]));
    assert!(std::fs::read_to_string(&hub_secrets)
        .unwrap()
        .contains("HUB_TOKEN=hub-rotated"));
    for name in ["NOT_USED", "MCPHUB_OAUTH_SVC", "bad-name"] {
        let (status, _) = daemon.call(
            "PUT",
            &format!("/api/secrets/{}", name),
            Some(&json!({ "value": "x" })),
        );
        assert_eq!(status, 400, "{}", name);
    }
    let (status, _) = daemon.call(
        "PUT",
        "/api/secrets/HUB_TOKEN",
        Some(&json!({ "value": "  " })),
    );
    assert_eq!(status, 400);

    // Cartes des serveurs : états des jetons, jamais de valeur.
    let (status, text) = daemon.call("GET", "/api/servers", None);
    assert_eq!(status, 200);
    assert!(!text.contains("hub-rotated") && !text.contains("hub-secret"));
    let servers: Value = serde_json::from_str(&text).unwrap();
    let svc = servers["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "svc")
        .unwrap();
    assert_eq!(
        svc["keys"],
        json!([{ "var": "HUB_TOKEN", "present": true, "connector": null }])
    );
    assert_eq!(svc["oauth"]["capable"], false);

    // Adresse de retour OAuth collée : inconnue ou illisible, refusée.
    let (status, _) = daemon.call(
        "POST",
        "/api/oauth/manual",
        Some(&json!({ "url": "http://localhost:24680/oauth/callback?code=a&state=inconnu" })),
    );
    assert_eq!(status, 400);
    let (status, _) = daemon.call(
        "POST",
        "/api/oauth/manual",
        Some(&json!({ "url": "pas une adresse" })),
    );
    assert_eq!(status, 400);

    // Ouverture de page : HTTPS seulement.
    let (status, _) = daemon.call(
        "POST",
        "/api/open",
        Some(&json!({ "url": "file:///etc/passwd" })),
    );
    assert_eq!(status, 400);

    // Code d'appareil : réservé aux jetons GitHub attendus par le coffre.
    let (status, _) = daemon.call(
        "POST",
        "/api/connect/device",
        Some(&json!({ "name": "ACME_TOKEN", "tenant": "acme" })),
    );
    assert_eq!(status, 400);
    let (status, _) = daemon.call("GET", "/api/connect/device?id=inconnu", None);
    assert_eq!(status, 404);

    // Profil de navigateur du client : profil inconnu refusé, retour au navigateur par défaut.
    let (_, snapshot) = daemon.json("GET", "/api/tenants", None);
    assert_eq!(snapshot["tenants"][0]["browser"], Value::Null);
    let version = snapshot["version"].as_str().unwrap().to_string();
    let (status, _) = daemon.json(
        "PUT",
        "/api/tenants/acme/browser",
        Some(&json!({ "app": "Nope", "profile": "X", "version": version })),
    );
    assert_eq!(status, 400);
    let (status, body) = daemon.json(
        "PUT",
        "/api/tenants/acme/browser",
        Some(&json!({ "version": version })),
    );
    assert_eq!(status, 200, "{}", body);
    assert!(read_json(&projects_path)["projects"]["acme"]
        .get("browser")
        .is_none());

    // Échéance saisie à l'enregistrement : fiche sans valeur, alerte dans le tableau de bord.
    let (status, _) = daemon.call(
        "PUT",
        "/api/tenants/acme/secrets/ACME_TOKEN",
        Some(&json!({ "value": "acme-rotated", "expires_on": "31/12/2020" })),
    );
    assert_eq!(status, 400);
    let (status, text) = daemon.call(
        "PUT",
        "/api/tenants/acme/secrets/ACME_TOKEN",
        Some(&json!({ "value": "acme-rotated", "expires_on": "2020-12-31" })),
    );
    assert_eq!(status, 200, "{}", text);
    let meta = std::fs::read_to_string(fx.hub.join("tenants").join("acme").join("token-meta.json"))
        .unwrap();
    assert!(!meta.contains("acme-rotated"));
    let (status, alerts) = daemon.json("GET", "/api/token-alerts", None);
    assert_eq!(status, 200);
    let alert = alerts["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "ACME_TOKEN")
        .expect("alerte");
    assert_eq!(alert["tenant"], "acme");
    assert_eq!(alert["level"], "expired");
    assert_eq!(alert["servers"], json!(["svc"]));
    assert!(alert["message"]
        .as_str()
        .unwrap()
        .contains("expiré le 2020-12-31"));

    // Audit : le nom du secret, jamais la valeur.
    let audit = fx.hub.join("audit.jsonl");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let text = std::fs::read_to_string(&audit).unwrap_or_default();
        if text.contains("secret_set HUB_TOKEN") {
            assert!(!text.contains("hub-rotated"));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "audit incomplet : {}",
            text
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn un_agent_apprend_qu_un_jeton_va_expirer() {
    let fx = Fixture::new("expiry");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let meta = json!({ "ACME_TOKEN": {
        "var": "TOKEN",
        "service": "github",
        "expires_at": now + 2 * 86_400_000 - 60_000,
        "servers": ["svc"]
    }});
    std::fs::write(
        fx.hub.join("tenants").join("acme").join("token-meta.json"),
        meta.to_string(),
    )
    .unwrap();
    let mut hub = fx.start();
    let acme_src = fx.acme.join("site").join("src");
    let call = |hub: &mut Hub, wd: Option<&Path>| {
        let mut args = json!({ "server": "svc", "tool": "get_identity", "arguments": {} });
        if let Some(w) = wd {
            args["_mcphub_context"] = json!({ "working_dir": w });
        }
        hub.request(
            "tools/call",
            json!({ "name": "mcphub_call", "arguments": args }),
        )
        .to_string()
    };

    // Le compte McpHub n'est pas concerné par le jeton du client.
    assert!(!call(&mut hub, None).contains("expire dans"));
    // Depuis le dossier du client : l'agent lit quel jeton, quel compte, et où le renouveler.
    let first = call(&mut hub, Some(&acme_src));
    assert!(first.contains("token=acme-secret"), "{}", first);
    assert!(
        first.contains("GitHub ACME_TOKEN (client acme) : expire dans 2 jours"),
        "{}",
        first
    );
    assert!(
        first.contains("Client accounts, acme, secret ACME_TOKEN"),
        "{}",
        first
    );
    // Une fois par jour et par serveur, pas à chaque appel.
    assert!(!call(&mut hub, Some(&acme_src)).contains("expire dans"));
    hub.finish();
}

#[test]
fn bibliotheque_de_services_et_diagnostic() {
    let fx = Fixture::new("catalog");
    let mut hub = fx.start();
    let hub_tool = |hub: &mut Hub, tool: &str, args: Value, wd: Option<&Path>| -> (bool, Value) {
        let mut call = json!({ "server": "mcphub", "tool": tool, "arguments": args });
        if let Some(w) = wd {
            call["_mcphub_context"] = json!({ "working_dir": w });
        }
        let resp = hub.request(
            "tools/call",
            json!({ "name": "mcphub_call", "arguments": call }),
        );
        if let Some(err) = resp.get("error") {
            return (true, json!({ "error": err["message"] }));
        }
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let is_error = resp["result"]["isError"] == json!(true);
        (
            is_error,
            serde_json::from_str(&text).unwrap_or(json!({ "text": text })),
        )
    };

    // Le catalogue : services en sommeil, rien d'installé.
    let (err, list) = hub_tool(&mut hub, "catalog_list", json!({}), None);
    assert!(!err, "{}", list);
    let notion = list["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "notion")
        .unwrap();
    assert_eq!(notion["installed"], false);
    assert_eq!(notion["access"], "oauth");

    // Une recherche d'outil sans réponse propose le service à connecter, sans ses outils.
    let resp = hub.request(
        "tools/call",
        json!({ "name": "mcphub_search", "arguments": { "query": "créer une page notion" } }),
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let search: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(search["connectable"][0]["name"], "notion", "{}", text);
    assert!(search["connectable"][0]["connect"]
        .as_str()
        .unwrap()
        .contains("tool=connect"));

    // Service inconnu refusé ; depuis le dossier d'un client, connecter est refusé.
    let (err, out) = hub_tool(&mut hub, "connect", json!({ "name": "inconnu" }), None);
    assert!(
        err && out["error"].as_str().unwrap().contains("unknown service"),
        "{}",
        out
    );
    let (err, out) = hub_tool(
        &mut hub,
        "connect",
        json!({ "name": "notion" }),
        Some(&fx.acme),
    );
    assert!(err, "{}", out);
    assert!(!std::fs::read_to_string(fx.hub.join("config.json"))
        .unwrap()
        .contains("mcp.notion.com"));
    // Le diagnostic décrit les serveurs et jetons de McpHub : refusé aussi depuis un client.
    let (err, out) = hub_tool(
        &mut hub,
        "ready",
        json!({ "server": "svc" }),
        Some(&fx.acme),
    );
    assert!(err, "{}", out);

    // Diagnostic : un serveur prêt, un service pas encore connecté (avec la marche à suivre).
    let (err, ready) = hub_tool(&mut hub, "ready", json!({ "server": "svc" }), None);
    assert!(!err, "{}", ready);
    assert_eq!(ready["ready"], true, "{}", ready);
    let (_, missing) = hub_tool(&mut hub, "ready", json!({ "server": "notion" }), None);
    assert_eq!(missing["ready"], false);
    assert!(
        missing["issues"][0]["fix"]
            .as_str()
            .unwrap()
            .contains("tool=connect"),
        "{}",
        missing
    );
    hub.finish();
}

#[test]
fn deferred_reply_requires_the_original_project_rules() {
    let fx = Fixture::new("long-policy");
    let workspace = fx.root.join("sofapp");
    let config_path = fx.hub.join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["servers"]["svc"]["env"]["FAKE_SLOW"] = json!("3");
    config["settings"]["deferAfterSecs"] = json!(1);
    std::fs::write(config_path, config.to_string()).unwrap();
    let mut hub = fx.start();
    let first: Value =
        serde_json::from_str(&hub.call("svc", Some(&workspace), None).unwrap()).unwrap();
    assert_eq!(first["status"], "running");
    let read = json!({
        "name": "mcphub_call",
        "arguments": {
            "server": "mcphub", "tool": "job_result",
            "arguments": {"handle": first["handle"]},
            "_mcphub_context": {"working_dir": workspace}
        }
    });
    assert!(hub.request("tools/call", read.clone())["result"].is_object());
    let path = fx.hub.join("projects.json");
    let mut projects: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    projects["projects"]["sofapp"]["pinnedArgs"] = json!({"svc": {"account_id": "new"}});
    std::fs::write(path, projects.to_string()).unwrap();
    let refused = hub.request("tools/call", read);
    assert_eq!(refused["error"]["code"], -32001, "{refused}");
    assert!(refused.get("result").is_none());
    hub.finish();
}

#[test]
fn un_appel_long_continue_et_se_relit() {
    let fx = Fixture::new("long");
    // svc met 3 s à répondre ; McpHub rend la main après 1 s.
    let path = fx.hub.join("config.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["servers"]["svc"]["env"]["FAKE_SLOW"] = json!("3");
    config["settings"]["deferAfterSecs"] = json!(1);
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut hub = fx.start();
    let job_result = |hub: &mut Hub, handle: &str, wd: Option<&Path>| -> Value {
        let mut call =
            json!({ "server": "mcphub", "tool": "job_result", "arguments": { "handle": handle } });
        if let Some(w) = wd {
            call["_mcphub_context"] = json!({ "working_dir": w });
        }
        hub.request(
            "tools/call",
            json!({ "name": "mcphub_call", "arguments": call }),
        )
    };

    let first = hub.call("svc", None, None).unwrap();
    let running: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(running["status"], "running", "{}", first);
    assert!(running["note"]
        .as_str()
        .unwrap()
        .contains("must NOT be sent again"));
    let handle = running["handle"].as_str().unwrap().to_string();

    // Tout de suite : encore en cours. Depuis le dossier d'un client : inconnu.
    let now = job_result(&mut hub, &handle, None);
    assert!(
        now.to_string().contains("\\\"status\\\":\\\"running\\\""),
        "{}",
        now
    );
    let other = job_result(&mut hub, &handle, Some(&fx.acme));
    assert!(other.get("error").is_some(), "{}", other);

    // Après la fin réelle de l'appel : son résultat, une seule exécution.
    std::thread::sleep(std::time::Duration::from_secs(4));
    let done = job_result(&mut hub, &handle, None);
    assert!(
        done["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("token=hub-secret"),
        "{}",
        done
    );
    let unknown = job_result(&mut hub, "job-inconnu-1", None);
    assert!(unknown.get("error").is_some());
    hub.finish();
}

/// Deux skills dans le dossier des agents du hub jetable : un personnel avec un fichier
/// annexe, un de tiers avec sa provenance.
fn write_skills(fx: &Fixture) {
    let agents = fx.hub.join("agents");
    let write = |path: &str, text: &str| {
        let path = agents.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "skills/deploy/SKILL.md",
        "---\nname: deploy\ndescription: Ships the site\n---\n# Deploy\n",
    );
    write("skills/deploy/references/steps.md", "step one");
    write(
        "vendor/audit/SKILL.md",
        "---\nname: audit\ndescription: Audits a page\n---\n# Audit\n",
    );
    write(
        "vendor/audit/skill.source.json",
        r#"{"repo":"https://example.com/kit.git","commit":"abc1234"}"#,
    );
}

/// Un outil interne de McpHub, depuis `working_dir` s'il est donné : la réponse entière.
fn hub_tool(hub: &mut Hub, tool: &str, arguments: Value, working_dir: Option<&Path>) -> Value {
    let mut args = json!({ "server": "mcphub", "tool": tool, "arguments": arguments });
    if let Some(w) = working_dir {
        args["_mcphub_context"] = json!({ "working_dir": w });
    }
    hub.request(
        "tools/call",
        json!({ "name": "mcphub_call", "arguments": args }),
    )
}

/// Le JSON rendu par un outil interne, et s'il est marqué en erreur.
fn hub_tool_json(resp: &Value) -> (Value, bool) {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("reponse sans texte : {}", resp));
    (
        serde_json::from_str(text).unwrap(),
        resp["result"]["isError"] == json!(true),
    )
}

/// Les outils que `mcphub_search` rend pour `query`, en `serveur/outil`.
fn search_tools(hub: &mut Hub, query: &str, working_dir: Option<&Path>) -> Vec<String> {
    let mut args = json!({ "query": query });
    if let Some(w) = working_dir {
        args["_mcphub_context"] = json!({ "working_dir": w });
    }
    let resp = hub.request(
        "tools/call",
        json!({ "name": "mcphub_search", "arguments": args }),
    );
    let payload: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    payload["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            format!(
                "{}/{}",
                r["server"].as_str().unwrap(),
                r["tool"].as_str().unwrap()
            )
        })
        .collect()
}

/// Les instructions rendues à l'initialisation d'un client de ce nom.
fn instructions_for(hub: &mut Hub, client: &str) -> Option<String> {
    let resp = hub.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": client, "version": "1.0.0" }
        }),
    );
    resp["result"]["instructions"].as_str().map(String::from)
}

#[test]
fn les_skills_se_listent_et_se_lisent_par_le_hub() {
    let fx = Fixture::new("skills");
    write_skills(&fx);
    std::fs::write(
        fx.hub.join("agents/skills/deploy/big.md"),
        "x".repeat(300 * 1024),
    )
    .unwrap();
    let mut hub = fx.start();

    let (listed, is_error) = hub_tool_json(&hub_tool(&mut hub, "skills_list", json!({}), None));
    assert!(!is_error, "{}", listed);
    assert_eq!(listed["count"], 2);
    assert_eq!(
        listed["skills"],
        json!([
            {"name": "deploy", "description": "Ships the site", "origin": "perso"},
            {"name": "audit", "description": "Audits a page", "origin": "vendor"},
        ])
    );

    let (skill, _) = hub_tool_json(&hub_tool(
        &mut hub,
        "skill_read",
        json!({"name": "deploy"}),
        None,
    ));
    assert!(skill["content"].as_str().unwrap().contains("# Deploy"));
    assert_eq!(skill["files"], json!(["big.md", "references/steps.md"]));
    let (file, _) = hub_tool_json(&hub_tool(
        &mut hub,
        "skill_read",
        json!({"name": "deploy", "file": "references/steps.md"}),
        None,
    ));
    assert_eq!(file["content"], "step one");

    // Refus : chemin qui sort du dossier du skill, provenance d'un skill de tiers, fichier
    // au-delà de la taille d'un appel, skill inconnu, nom absent.
    let (vendor, _) = hub_tool_json(&hub_tool(
        &mut hub,
        "skill_read",
        json!({"name": "audit"}),
        None,
    ));
    assert_eq!(vendor["files"], json!([]));
    for (arguments, expected) in [
        (
            json!({"name": "deploy", "file": "../../../config.json"}),
            "must be a path inside the skill folder",
        ),
        (
            json!({"name": "deploy", "file": fx.hub.join("secrets.env")}),
            "must be a path inside the skill folder",
        ),
        (
            json!({"name": "audit", "file": "skill.source.json"}),
            "No file 'skill.source.json'",
        ),
        (json!({"name": "deploy", "file": "big.md"}), "KB limit"),
        (json!({"name": "missing"}), "No agent skill named 'missing'"),
        (json!({}), "name required"),
    ] {
        let (refused, is_error) =
            hub_tool_json(&hub_tool(&mut hub, "skill_read", arguments.clone(), None));
        assert!(is_error, "{} : {}", arguments, refused);
        let message = refused["error"].as_str().unwrap();
        assert!(message.contains(expected), "{} : {}", arguments, message);
        assert!(!message.contains("hub-secret"), "{}", message);
    }

    // Une recherche qui parle de skills trouve les deux opérations, une autre non.
    let found = search_tools(&mut hub, "read a skill", None);
    assert_eq!(
        &found[..2],
        ["mcphub/skills_list", "mcphub/skill_read"],
        "{:?}",
        found
    );
    assert!(!search_tools(&mut hub, "identity", None)
        .iter()
        .any(|tool| tool.starts_with("mcphub/")));

    // Depuis le dossier d'un client sans `mcphub` partagé : ni lecture, ni recherche.
    for tool in ["skills_list", "skill_read"] {
        let refused = hub_tool(&mut hub, tool, json!({"name": "deploy"}), Some(&fx.acme));
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("tenant acme")),
            "{} : {}",
            tool,
            refused
        );
    }
    assert!(!search_tools(&mut hub, "read a skill", Some(&fx.acme))
        .iter()
        .any(|tool| tool.starts_with("mcphub/")));
    hub.finish();
}

#[test]
fn les_skills_ne_sont_annonces_qu_aux_clients_qui_ne_les_ont_pas_sur_disque() {
    let fx = Fixture::new("skills-notice");
    // Aucun skill : rien à annoncer, à personne.
    let mut hub = fx.start();
    assert_eq!(instructions_for(&mut hub, "claude-ai"), None);
    hub.finish();

    write_skills(&fx);
    let mut hub = fx.start();
    // Rien de branché : tout client reçoit l'annonce, sauf le client McpHub, qui l'écrit
    // lui-même pour l'application qui l'a lancé.
    for client in ["claude-ai", "claude-code", "cursor-vscode", "some-new-app"] {
        let notice = instructions_for(&mut hub, client).unwrap_or_else(|| panic!("{}", client));
        assert!(
            notice.starts_with("The user has 2 agent skills "),
            "{}",
            notice
        );
        assert!(notice.contains("skills_list") && notice.contains("skill_read"));
        assert!(!notice.contains("deploy"), "{}", notice);
    }
    assert_eq!(instructions_for(&mut hub, "mcphub-client"), None);
    hub.finish();

    // Claude Code et Cursor branchés : ils lisent les skills sur leur disque.
    let setup = fx
        .command()
        .args(["agents", "setup", "--tools", "claude,cursor"])
        .output()
        .unwrap();
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let mut hub = fx.start();
    for client in ["claude-code", "cursor-vscode"] {
        assert_eq!(instructions_for(&mut hub, client), None, "{}", client);
    }
    for client in ["claude-ai", "some-new-app", "codex-mcp-client", ""] {
        assert!(instructions_for(&mut hub, client).is_some(), "{}", client);
    }
    hub.finish();
}

#[test]
fn une_regle_ou_un_profil_ferme_les_skills_et_leur_annonce() {
    let fx = Fixture::new("skills-deny");
    write_skills(&fx);
    let path = fx.hub.join("config.json");
    let mut config = read_json(&path);
    config["settings"]["permissions"] = json!({
        "rules": [{ "server": "mcphub", "tool": "skill_read", "action": "deny" }]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut hub = fx.start();
    let refused = hub_tool(&mut hub, "skill_read", json!({"name": "deploy"}), None);
    assert!(refused.get("error").is_some(), "{}", refused);
    assert!(!refused.to_string().contains("# Deploy"), "{}", refused);
    // La liste reste permise et la recherche ne propose que ce qui peut être appelé.
    let (listed, is_error) = hub_tool_json(&hub_tool(&mut hub, "skills_list", json!({}), None));
    assert!(!is_error && listed["count"] == 2, "{}", listed);
    let found = search_tools(&mut hub, "read a skill", None);
    assert!(
        found.contains(&"mcphub/skills_list".to_string()),
        "{:?}",
        found
    );
    assert!(
        !found.contains(&"mcphub/skill_read".to_string()),
        "{:?}",
        found
    );
    // Pas d'annonce pour des skills que l'agent ne pourrait pas lire.
    assert_eq!(instructions_for(&mut hub, "claude-ai"), None);
    hub.finish();

    // Un profil qui exclut l'outil : refusé avant toute lecture.
    config["settings"]["permissions"] = json!({});
    config["settings"]["profiles"] = json!({ "desk": { "excludeTools": ["mcphub/skill*"] } });
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut child = fx.command();
    child.env("MCPHUB_PROFILE", "desk");
    let mut hub = fx.start_with(child);
    for tool in ["skills_list", "skill_read"] {
        let refused = hub_tool(&mut hub, tool, json!({"name": "deploy"}), None);
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("profil 'desk'")),
            "{} : {}",
            tool,
            refused
        );
    }
    assert!(!search_tools(&mut hub, "read a skill", None)
        .iter()
        .any(|tool| tool.starts_with("mcphub/")));
    assert_eq!(instructions_for(&mut hub, "claude-ai"), None);
    hub.finish();
}

/// Les résultats de `mcphub_search` pour `query`, avec le contexte que transmet le client McpHub
/// (`working_dir`, conversation, nom de l'application).
fn search_results(hub: &mut Hub, query: &str, context: Value) -> Vec<Value> {
    let resp = hub.request(
        "tools/call",
        json!({ "name": "mcphub_search", "arguments": { "query": query, "_mcphub_context": context } }),
    );
    let payload: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    payload["results"].as_array().unwrap().clone()
}

/// Les skills que la recherche propose de lire : le nom passé à `skill_read`.
fn skills_found(results: &[Value]) -> Vec<String> {
    results
        .iter()
        .filter(|entry| entry["server"] == "mcphub" && entry["tool"] == "skill_read")
        .filter_map(|entry| entry["arguments"]["name"].as_str().map(String::from))
        .collect()
}

/// Les skills de `write_skills`, un skill de plugin (`demo:demo`) et un catalogue en cache :
/// la recherche passe par l'index.
fn write_searchable_skills(fx: &Fixture) {
    write_skills(fx);
    let plugin = fx.hub.join("agents/plugins/demo/skills/demo");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("SKILL.md"),
        "---\nname: demo\ndescription: Polishes a landing page before a release\n---\n# Demo\n",
    )
    .unwrap();
    let tool = json!({ "name": "get_identity", "description": "Identity", "inputSchema": { "type": "object" } });
    std::fs::write(
        fx.hub.join("schema-cache.json"),
        json!({ "version": "test", "servers": { "svc": [tool], "other": [] } }).to_string(),
    )
    .unwrap();
}

#[test]
fn dashboard_categories_scope_tools_and_skills() {
    let fx = Fixture::new("category-search");
    write_searchable_skills(&fx);
    let path = fx.hub.join("config.json");
    let mut config = read_json(&path);
    config["servers"]["svc"]["category"] = json!("design");
    config["settings"]["skillCategories"] = json!({"demo:demo":"design","audit":"system"});
    std::fs::write(&path, config.to_string()).unwrap();
    let mut hub = fx.start();
    let context = json!({"session":"window","client":"codex"});
    let all = search_results(&mut hub, "category:design", context.clone());
    assert_eq!(skills_found(&all), ["demo:demo"]);
    assert!(all.iter().any(|r| r["server"] == "svc"), "{all:?}");
    assert!(search_results(&mut hub, "category:design deploy", context.clone()).is_empty());
    let (listed, err) = hub_tool_json(&hub_tool(
        &mut hub,
        "skills_list",
        json!({"category":"design"}),
        None,
    ));
    assert!(!err, "{listed}");
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["skills"][0]["name"], "demo:demo");
    let page=hub.request("tools/call",json!({"name":"mcphub_search","arguments":{"query":"category:design","offset":1,"top_k":1}}));
    let p: Value =
        serde_json::from_str(page["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(p["results"][0], all[1]);
    let restricted = hub.request(
        "tools/call",
        json!({
        "name":"mcphub_search","arguments":{"query":"category:design","top_k":1,
        "_mcphub_context":{"category_scope":{"allow":["mcphub"],"deny":["svc"]}}}
        }),
    );
    let p: Value =
        serde_json::from_str(restricted["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(p["results"][0]["arguments"]["name"], "demo:demo");
    assert_eq!(p["total_servers"], 0);
    assert_eq!(p["pagination"]["has_more"], false);
    config["settings"]["skillCategories"]["demo:demo"] = json!("system");
    std::fs::write(&path, config.to_string()).unwrap();
    assert!(skills_found(&search_results(
        &mut hub,
        "category:design",
        context.clone()
    ))
    .is_empty());
    assert!(
        skills_found(&search_results(&mut hub, "category:system", context))
            .contains(&"demo:demo".into())
    );
    let bad = hub.request(
        "tools/call",
        json!({"name":"mcphub_search","arguments":{"query":"category:missing"}}),
    );
    assert!(bad.get("error").is_some(), "{bad}");
    let tenant=hub.request("tools/call",json!({"name":"mcphub_search","arguments":{"query":"category:*","_mcphub_context":{"working_dir":fx.acme}}}));
    assert!(tenant.get("error").is_some(), "{tenant}");
    hub.finish();
}
#[test]
fn la_recherche_trouve_un_skill_par_son_nom_et_sa_description() {
    let fx = Fixture::new("skills-search");
    write_searchable_skills(&fx);
    let app = json!({ "session": "conv-1", "client": "claude-ai" });
    let mut hub = fx.start();

    // Par le nom nu d'un skill de plugin : l'appel exact qui le lit.
    let results = search_results(&mut hub, "demo", app.clone());
    assert_eq!(
        results[0],
        json!({
            "server": "mcphub",
            "tool": "skill_read",
            "arguments": { "name": "demo:demo" },
            "description": "Skill, read first. Polishes a landing page before a release",
        }),
        "{:?}",
        results
    );
    let call = &results[0];
    let (read, is_error) = hub_tool_json(&hub_tool(
        &mut hub,
        call["tool"].as_str().unwrap(),
        call["arguments"].clone(),
        None,
    ));
    assert!(!is_error && read["content"].as_str().unwrap().contains("# Demo"));
    // Par le nom complet, par un nom perso, par un mot de la description ; le skill qui porte
    // les deux mots de la demande passe devant celui qui n'en porte qu'un.
    for (query, expected) in [
        ("demo:demo", vec!["demo:demo"]),
        ("deploy", vec!["deploy"]),
        ("use the audit skill on my shop", vec!["audit"]),
        ("ships", vec!["deploy"]),
        ("landing page", vec!["demo:demo", "audit"]),
    ] {
        assert_eq!(
            skills_found(&search_results(&mut hub, query, app.clone())),
            expected,
            "{}",
            query
        );
    }
    let long = fx.hub.join("agents/skills/long");
    std::fs::create_dir_all(&long).unwrap();
    std::fs::write(
        long.join("SKILL.md"),
        format!("---\ndescription: {} facturation\n---\n", "é".repeat(120)),
    )
    .unwrap();
    assert_eq!(
        skills_found(&search_results(&mut hub, "facturation", app.clone())),
        ["long"]
    );
    // Un outil qui répond reste rendu, sans skill qui n'a rien à voir ; un appelant sans nom
    // d'application (connexion directe) est servi comme une application inconnue.
    let tools = search_results(&mut hub, "identity", app.clone());
    assert_eq!(tools[0]["tool"], "get_identity", "{:?}", tools);
    assert!(skills_found(&tools).is_empty(), "{:?}", tools);
    assert_eq!(
        skills_found(&search_results(&mut hub, "deploy", json!({}))),
        ["deploy"]
    );
    // Le filtre sur un autre serveur écarte les skills, la pagination les compte une fois.
    let resp = hub.request(
        "tools/call",
        json!({ "name": "mcphub_search", "arguments": { "query": "deploy", "server": "svc" } }),
    );
    assert!(!resp.to_string().contains("skill_read"), "{}", resp);
    let resp = hub.request(
        "tools/call",
        json!({ "name": "mcphub_search", "arguments": { "query": "deploy", "offset": 1 } }),
    );
    assert!(!resp.to_string().contains("skill_read"), "{}", resp);

    // Un skill au nom d'un serveur reste trouvé dans l'index : le filtre déduit de la demande ne
    // l'écarte pas.
    let named = fx.hub.join("agents/skills/svc");
    std::fs::create_dir_all(&named).unwrap();
    std::fs::write(
        named.join("SKILL.md"),
        "---\nname: svc\ndescription: How to use the svc service\n---\n",
    )
    .unwrap();
    assert_eq!(
        skills_found(&search_results(&mut hub, "svc", app.clone())),
        ["svc"]
    );
    // Depuis le dossier d'un client sans `mcphub` partagé : aucun skill.
    let tenant = json!({ "working_dir": fx.acme, "session": "conv-2", "client": "claude-ai" });
    assert!(skills_found(&search_results(&mut hub, "deploy", tenant)).is_empty());
    hub.finish();

    // Index pas encore chargé (aucun catalogue en cache) : le skill est rendu quand même.
    std::fs::remove_file(fx.hub.join("schema-cache.json")).unwrap();
    let mut hub = fx.start();
    assert_eq!(
        skills_found(&search_results(&mut hub, "demo", app.clone())),
        ["demo:demo"]
    );
    let resp = hub.request(
        "tools/call",
        json!({ "name": "mcphub_search", "arguments": { "query": "demo", "offset": 1 } }),
    );
    assert!(!resp.to_string().contains("skill_read"), "{}", resp);
    hub.finish();
}

#[test]
fn la_recherche_ne_rend_aucun_skill_a_qui_ne_peut_pas_ou_n_a_pas_a_les_lire() {
    let fx = Fixture::new("skills-search-closed");
    write_searchable_skills(&fx);
    let app = json!({ "session": "conv-1", "client": "claude-ai" });

    // Claude Code et Cursor branchés : ils ont les skills sur leur disque, pas l'application
    // Claude ni une application inconnue.
    let setup = fx
        .command()
        .args(["agents", "setup", "--tools", "claude,cursor"])
        .output()
        .unwrap();
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let mut hub = fx.start();
    for client in ["claude-code", "cursor-vscode"] {
        let wired = json!({ "session": "conv-3", "client": client });
        let targeted=hub.request("tools/call",json!({"name":"mcphub_search","arguments":{"query":"demo","server":"mcphub","_mcphub_context":wired}}));
        assert!(targeted.to_string().contains("demo:demo"), "{targeted}");
        for query in ["demo", "deploy", "landing page"] {
            assert!(
                skills_found(&search_results(&mut hub, query, wired.clone())).is_empty(),
                "{} : {}",
                client,
                query
            );
        }
    }
    for client in ["claude-ai", "some-new-app"] {
        let unwired = json!({ "session": "conv-4", "client": client });
        assert_eq!(
            skills_found(&search_results(&mut hub, "demo", unwired)),
            ["demo:demo"],
            "{}",
            client
        );
    }
    hub.finish();

    // Une règle qui refuse `skill_read` : rien à proposer de lire.
    let path = fx.hub.join("config.json");
    let mut config = read_json(&path);
    config["settings"]["permissions"] = json!({
        "rules": [{ "server": "mcphub", "tool": "skill_read", "action": "deny" }]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut hub = fx.start();
    assert!(skills_found(&search_results(&mut hub, "demo", app.clone())).is_empty());
    hub.finish();

    // Un profil qui exclut l'outil : pareil.
    config["settings"]["permissions"] = json!({});
    config["settings"]["profiles"] = json!({ "desk": { "excludeTools": ["mcphub/skill*"] } });
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut child = fx.command();
    child.env("MCPHUB_PROFILE", "desk");
    let mut hub = fx.start_with(child);
    assert!(skills_found(&search_results(&mut hub, "demo", app)).is_empty());
    hub.finish();
}

#[test]
fn un_nom_de_skill_approximatif_est_corrige_dans_l_erreur_jamais_lu_a_la_place() {
    let fx = Fixture::new("skills-close");
    write_searchable_skills(&fx);
    let mut hub = fx.start();
    for (asked, expected) in [
        ("deplyo", json!(["deploy"])),
        ("Deploy", json!(["deploy"])),
        ("deploy-site", json!(["deploy"])),
        ("demo:dem", json!(["demo:demo"])),
        ("demos", json!(["demo:demo"])),
        ("kit:demo", json!(["demo:demo"])),
    ] {
        let (refused, is_error) = hub_tool_json(&hub_tool(
            &mut hub,
            "skill_read",
            json!({ "name": asked }),
            None,
        ));
        assert!(is_error, "{} : {}", asked, refused);
        assert_eq!(refused["did_you_mean"], expected, "{} : {}", asked, refused);
        let message = refused["error"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("No agent skill named '{}'. Did you mean '", asked))
                && message.ends_with("Nothing was read."),
            "{}",
            message
        );
        assert!(refused.get("content").is_none(), "{}", refused);
    }
    // Rien de proche : l'erreur d'avant, sans proposition.
    let (refused, _) = hub_tool_json(&hub_tool(
        &mut hub,
        "skill_read",
        json!({ "name": "missing" }),
        None,
    ));
    assert_eq!(
        refused,
        json!({ "error": "No agent skill named 'missing'." })
    );
    // Le nom nu d'un skill de plugin qu'un seul plugin porte désigne ce skill, sans approximation :
    // la réponse dit son nom complet.
    let (read, is_error) = hub_tool_json(&hub_tool(
        &mut hub,
        "skill_read",
        json!({ "name": "demo" }),
        None,
    ));
    assert!(!is_error && read["name"] == "demo:demo", "{}", read);
    // Un fichier absent d'un skill qui existe : pas de proposition de nom.
    let (refused, _) = hub_tool_json(&hub_tool(
        &mut hub,
        "skill_read",
        json!({ "name": "deploy", "file": "nope.md" }),
        None,
    ));
    assert!(refused.get("did_you_mean").is_none(), "{}", refused);
    hub.finish();
}

#[test]
fn recherche_sans_diagnostic_par_defaut() {
    let fx = Fixture::new("search-lean");
    let mut hub = fx.start();
    let search = |hub: &mut Hub, args: Value| -> Value {
        let resp = hub.request(
            "tools/call",
            json!({ "name": "mcphub_search", "arguments": args }),
        );
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        serde_json::from_str(&text).unwrap_or(json!({ "text": text }))
    };
    let lean = |payload: &Value| {
        payload.get("available_servers").is_none() && payload.get("routing").is_none()
    };

    // Recherche en direct sur un serveur pas encore indexé : des résultats, pas de diagnostic.
    let live = search(&mut hub, json!({ "query": "identity", "server": "svc" }));
    assert_eq!(live["results"][0]["tool"], "get_identity", "{}", live);
    assert!(lean(&live), "{}", live);
    hub.finish();

    // Recherche indexée avec résultats (catalogue en cache) : pas de diagnostic non plus.
    let tool = json!({ "name": "get_identity", "description": "Identity", "inputSchema": { "type": "object" } });
    std::fs::write(
        fx.hub.join("schema-cache.json"),
        json!({ "version": "test", "servers": { "svc": [tool], "other": [] } }).to_string(),
    )
    .unwrap();
    let mut hub = fx.start();
    let indexed = search(&mut hub, json!({ "query": "identity" }));
    assert_eq!(indexed["results"][0]["tool"], "get_identity", "{}", indexed);
    assert!(lean(&indexed), "{}", indexed);
    // debug=true le rend.
    let debug = search(&mut hub, json!({ "query": "identity", "debug": true }));
    assert!(debug["available_servers"].is_array(), "{}", debug);
    assert!(debug["routing"].is_object(), "{}", debug);
    // Aucun résultat : la liste des serveurs aide à reformuler.
    let empty = search(&mut hub, json!({ "query": "zzqx" }));
    assert!(empty["available_servers"].is_array(), "{}", empty);
    hub.finish();
}

#[test]
fn tenant_rm_en_terminal_arrete_les_instances_du_demon() {
    let fx = Fixture::new("rm-demon");
    let daemon = Daemon::start(&fx);
    let out = fx
        .command()
        .args(["tenant", "rm", "acme", "--yes"])
        .env("MCPHUB_INSTANCE", "clienthttp")
        .env("MCPHUB_PORT", daemon.port.to_string())
        .output()
        .expect("McpHub tenant rm");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", text);
    assert!(
        text.contains("Instances du tenant acme arretees dans le demon"),
        "{}",
        text
    );
    assert!(!fx.hub.join("tenants").join("acme").exists());

    // Démon arrêté : le retrait se fait quand même, sans message sur le démon.
    drop(daemon);
    let fx = Fixture::new("rm-sans-demon");
    std::fs::write(fx.hub.join("auth-token"), "jeton").unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let out = fx
        .command()
        .args(["tenant", "rm", "acme", "--yes"])
        .env("MCPHUB_INSTANCE", "clienthttp")
        .env("MCPHUB_PORT", port.to_string())
        .output()
        .expect("McpHub tenant rm");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", text);
    assert!(!text.contains("le demon"), "{}", text);
}

#[test]
fn plugin_policy_filters_search_listing_and_direct_reads() {
    let fx = Fixture::new("plugin-scope");
    write_searchable_skills(&fx);
    let plugin = fx.hub.join("agents/plugins/demo/.claude-plugin");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    let setup = fx
        .command()
        .args(["agents", "setup", "--tools", "codex"])
        .output()
        .unwrap();
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let path = fx.hub.join("config.json");
    let mut config = read_json(&path);
    config["settings"]["skillCategories"] = json!({"demo:demo":"design"});
    config["settings"]["pluginSwitches"] = json!({"demo":{"*":{"*":false,"codex":true}}});
    std::fs::write(&path, config.to_string()).unwrap();
    let mut hub = fx.start();
    assert_eq!(
        skills_found(&search_results(
            &mut hub,
            "demo",
            json!({"session":"window","client":"codex"})
        )),
        ["demo:demo"]
    );
    for client in ["cursor", "other"] {
        assert!(skills_found(&search_results(
            &mut hub,
            "category:design",
            json!({"session":"window","client":client})
        ))
        .is_empty());
    }
    assert_eq!(
        skills_found(&search_results(
            &mut hub,
            "category:design",
            json!({"session":"window","client":"codex"})
        )),
        ["demo:demo"]
    );
    for arg in [json!({}), json!({"category":"design"})] {
        let (listed, err) = hub_tool_json(&hub_tool(&mut hub, "skills_list", arg, None));
        assert!(
            !err && !listed.to_string().contains("demo:demo"),
            "{listed}"
        );
    }
    for name in ["demo", "demo:demo"] {
        let (doc, err) = hub_tool_json(&hub_tool(
            &mut hub,
            "skill_read",
            json!({"name":name}),
            None,
        ));
        assert!(err && !doc.to_string().contains("# Demo"), "{doc}");
    }
    let (_, err) = hub_tool_json(&hub_tool(
        &mut hub,
        "skill_read",
        json!({"name":"deploy"}),
        None,
    ));
    assert!(!err);
}
