//! Routes `/api/agents/*` de bout en bout : le vrai binaire (`McpHub serve`) sur un port libre,
//! avec un HOME, un dossier McpHub et un dossier d'agents jetables. Jamais `~/.McpHub`,
//! `~/.MemoryPilot` ni le réseau : le dépôt « amont » est un dépôt Git local, que le Git du
//! HOME d'essai substitue à une adresse https (`url.<chemin>.insteadOf`), comme un miroir.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const BIN: &str = env!("CARGO_BIN_EXE_McpHub");
const TOKEN: &str = "mcphub_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// L'adresse que la page donnerait ; Git la remplace par le dépôt local de l'essai.
const UPSTREAM: &str = "https://skills.test.invalid/demo/upstream";

/// Un HOME jetable et ce qui tourne dessus.
struct Sandbox {
    root: PathBuf,
    child: Option<Child>,
    port: u16,
    session: String,
    /// Faux : `MCPHUB_AGENTS_DIR` n'est pas fixé, le dossier est résolu comme chez un utilisateur.
    custom_agents: bool,
    /// Période de la synchronisation de fond, en secondes (sinon celle du démon).
    sync_every: Option<u64>,
}

#[test]
fn executable_routes_require_a_page_and_only_run_a_known_version_command() {
    let mut sandbox = Sandbox::new("executables");
    let file = "home/.nvm/versions/node/v22.5.0/bin/claude";
    sandbox.executable(
        file,
        r#"#!/bin/sh
test "$#" = 1 && test "$1" = "--version" || exit 1
echo '1.2.3 (Test only)'
"#,
    );
    sandbox.serve();
    let route = "/api/agents/executables";
    let check = "/api/agents/executables/test";
    assert_eq!(sandbox.get(route).0, 403);
    let (status, list) = sandbox.request("GET", route, Some(&sandbox.session), None);
    assert_eq!(status, 200, "{}", list);
    assert!(list["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["id"] == "claude"));
    let trusted = sandbox.p(file);
    let (status, saved) = sandbox.page("PUT", route, json!({"id":"claude","path":trusted}));
    assert_eq!(status, 200, "{}", saved);
    let (status, reply) = sandbox.page("POST", check, json!({"id":"claude"}));
    assert_eq!(status, 200, "{}", reply);
    assert_eq!(reply["version"], "1.2.3");
    assert_eq!(reply["resolved"], json!(trusted));
    assert!(!reply.to_string().contains("Test only"));
    assert_ne!(
        sandbox
            .page("PUT", route, json!({"id":"claude","path":"/bin/sh"}))
            .0,
        200
    );
    assert_ne!(sandbox.page("POST", check, json!({"id":"unknown"})).0, 200);
    assert_ne!(
        sandbox
            .request("POST", check, Some(TOKEN), Some(&json!({"id":"claude"})))
            .0,
        200
    );
    let (status, auto) = sandbox.page("PUT", route, json!({"id":"claude","path":""}));
    assert_eq!(status, 200, "{}", auto);
    assert!(auto["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == "claude" && row["manual"].is_null()));
    let (status, info) = sandbox.get("/api/servers");
    assert_eq!(status, 200);
    assert_eq!(info["daemon"], true);
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
    let (status, summary) = sandbox.get("/api/agents/status?summary=1");
    assert_eq!(status, 200);
    assert!(summary.get("cost").is_none());
    assert!(summary["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == "claude" && row["detected"] == true));
}

impl Sandbox {
    fn new(tag: &str) -> Sandbox {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mcphub-agents-http-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        for dir in ["hub", "home/.claude", "bin", "mp/agents"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        // canonicalize : /var contre /private/var sous macOS.
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("hub/auth-token"), TOKEN).unwrap();
        std::fs::write(
            root.join("hub/config.json"),
            r#"{"servers":{},"settings":{"preload":"none"}}"#,
        )
        .unwrap();
        Sandbox {
            root,
            child: None,
            port: 0,
            session: String::new(),
            custom_agents: true,
            sync_every: None,
        }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn agents(&self, rel: &str) -> PathBuf {
        self.root.join("mp/agents").join(rel)
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.p(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn write_agents(&self, rel: &str, content: &str) {
        self.write(&format!("mp/agents/{}", rel), content);
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.p(rel)).unwrap_or_else(|e| panic!("{}: {}", rel, e))
    }

    /// Le journal d'audit, une fois que chaque texte de `expected` y figure. Le démon écrit le
    /// journal après avoir répondu : le lire aussitôt la réponse reçue peut le trouver incomplet.
    /// Passé cinq secondes, rend le journal tel qu'il est : c'est l'assertion de l'appelant qui dit
    /// ce qui manque.
    fn audit<S: AsRef<str>>(&self, expected: &[S]) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let audit = std::fs::read_to_string(self.p("hub/audit.jsonl")).unwrap_or_default();
            let complete = expected.iter().all(|text| audit.contains(text.as_ref()));
            if complete || std::time::Instant::now() >= deadline {
                return audit;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    fn executable(&self, rel: &str, script: &str) {
        self.write(rel, script);
        std::fs::set_permissions(self.p(rel), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// L'environnement de tout ce qui est lancé : rien de l'utilisateur, tout dans `root`.
    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.p("bin").display()))
            .env("HOME", self.p("home"))
            .env("TMPDIR", std::env::temp_dir())
            .env("MCPHUB_HOME", self.p("hub"))
            .env("MCPHUB_VAULT_BACKEND", "file")
            .env("MCPHUB_PROJECTS", self.p("hub/projects.json"))
            .env("MCPHUB_AUTO_UPDATE", "0");
        if self.custom_agents {
            command.env("MCPHUB_AGENTS_DIR", self.p("mp/agents"));
        }
        if let Some(secs) = self.sync_every {
            command.env("MCPHUB_AGENTS_SYNC_EVERY", secs.to_string());
        }
        command
    }

    /// `McpHub agents ...` en ligne de commande, dans le même environnement que le serveur.
    fn cli(&self, args: &[&str]) -> (i32, String, String) {
        let out = self.command(BIN).arg("agents").args(args).output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn git(&self, dir: &Path, args: &[&str]) {
        let out = self
            .command("/usr/bin/git")
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Branche Claude Code sur le dossier d'agents (`agents setup`).
    fn setup(&self) {
        let (code, out, err) = self.cli(&["setup", "--tools", "claude"]);
        assert_eq!(code, 0, "{}{}", out, err);
    }

    /// Un `claude` d'essai : il note ses appels et tient les fichiers que Claude Code tient.
    fn fake_claude(&self) {
        self.executable(
            "bin/claude",
            r#"#!/bin/sh
PATH=/bin:/usr/bin
P="$HOME/.claude/plugins"
mkdir -p "$P"
echo "$*" >> "$HOME/claude-calls.log"
case "$1 $2 $3" in
  "plugin marketplace add") echo '{"memorypilot":{}}' > "$P/known_marketplaces.json" ;;
esac
case "$1 $2" in
  "plugin install") echo "$3" >> "$P/installed.list" ;;
  "plugin uninstall") grep -vx "$3" "$P/installed.list" > "$P/installed.tmp"; mv "$P/installed.tmp" "$P/installed.list" ;;
  "plugin update") [ -f "$HOME/same-version" ] && echo '{"command":"update","updateOutcome":"up_to_date"}' ;;
esac
{ printf '{"plugins":{'; sep=""; while read -r id; do printf '%s"%s":[{}]' "$sep" "$id"; sep=","; done < "$P/installed.list"; printf '}}'; } > "$P/installed_plugins.json" 2>/dev/null
exit 0
"#,
        );
    }

    /// Un dépôt Git local qui tient lieu d'amont, et la règle Git qui le substitue à `UPSTREAM`.
    fn upstream(&self, body: &str) -> PathBuf {
        let repo = self.p("upstream");
        std::fs::create_dir_all(&repo).unwrap();
        self.git(&repo, &["init", "--quiet", "--initial-branch", "main"]);
        self.upstream_commit(body);
        self.write(
            "home/.gitconfig",
            &format!(
                "[url \"file://{}\"]\n\tinsteadOf = {}\n",
                repo.display(),
                UPSTREAM
            ),
        );
        repo
    }

    fn upstream_commit(&self, body: &str) {
        self.write(
            "upstream/skills/alpha/SKILL.md",
            &format!("---\nname: alpha\ndescription: First.\n---\n{}\n", body),
        );
        let repo = self.p("upstream");
        self.git(&repo, &["add", "-A"]);
        self.git(&repo, &["commit", "--quiet", "-m", body]);
    }

    /// Démarre `McpHub serve` et ouvre une session de page.
    fn serve(&mut self) {
        // Un port libre au moment du choix peut être repris aussitôt : on attend une vraie
        // réponse HTTP, et on relance sur un autre port si le serveur s'est arrêté.
        for _ in 0..5 {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut child = self
                .command(BIN)
                .arg("serve")
                .env("MCPHUB_INSTANCE", "agents-http-test")
                .env("MCPHUB_PORT", port.to_string())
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
                self.child = Some(child);
                self.port = port;
                self.session = self.open_session();
                return;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("McpHub serve did not start on any of 5 ports");
    }

    /// Secret de session du tableau de bord, par le lien à usage unique (comme `McpHub dashboard`).
    fn open_session(&self) -> String {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(self.p("hub/dashboard-login"), format!("nonce-test {}", now)).unwrap();
        let page = self.raw(&format!(
            "GET /login?nonce=nonce-test HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
            self.port
        ));
        let start = page.find("'dash_").expect(&page) + 1;
        let end = start + page[start..].find('\'').unwrap();
        page[start..end].to_string()
    }

    fn raw(&self, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Une requête : le code HTTP et le corps JSON de la réponse.
    fn request(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, Value) {
        request(self.port, method, path, auth, body)
    }

    /// Lecture avec le jeton principal.
    fn get(&self, path: &str) -> (u16, Value) {
        self.request("GET", path, Some(TOKEN), None)
    }

    /// Écriture depuis la page (session).
    fn page(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        self.request(method, path, Some(&self.session), Some(&body))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&Value>,
) -> (u16, Value) {
    let revision = if method == "PUT" && path == "/api/settings" {
        let (_, v) = request(port, "GET", "/api/settings/view", auth, None);
        Some(v["revision"].as_str().unwrap().to_string())
    } else {
        None
    };
    request_version(port, method, path, auth, body, revision.as_deref())
}
fn request_version(
    port: u16,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&Value>,
    revision: Option<&str>,
) -> (u16, Value) {
    let revision = revision
        .map(|v| format!("X-Config-Revision: {v}\r\n"))
        .unwrap_or_default();
    let body = body.map(Value::to_string).unwrap_or_default();
    let auth = auth
        .map(|token| format!("Authorization: Bearer {}\r\n", token))
        .unwrap_or_default();
    let request = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}{revision}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        method,
        path,
        port,
        auth,
        body.len(),
        body
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut out = Vec::new();
    let _ = stream.read_to_end(&mut out);
    let response = String::from_utf8_lossy(&out).into_owned();
    let status: u16 = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {:?}", response));
    let text = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("");
    (status, serde_json::from_str(text).unwrap_or(Value::Null))
}

/// Vrai dès que le serveur répond en HTTP, faux s'il s'est arrêté (port déjà pris).
fn answers_http(child: &mut Child, port: u16) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if child.try_wait().unwrap().is_some() {
            return false;
        }
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let probe = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", port);
            let mut head = [0u8; 5];
            if stream.write_all(probe.as_bytes()).is_ok()
                && stream.read_exact(&mut head).is_ok()
                && &head == b"HTTP/"
            {
                return true;
            }
        }
        assert!(Instant::now() < deadline, "McpHub serve did not answer");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn is_link_to(link: &Path, target: &Path) -> bool {
    match (link.canonicalize(), target.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn skill_md(name: &str, description: &str, body: &str) -> String {
    format!(
        "---\nname: {}\ndescription: {}\n---\n{}\n",
        name, description, body
    )
}

/// Deux skills personnels, un skill de tiers suivi, un plugin de tiers et des règles.
fn fixture(tag: &str) -> Sandbox {
    let sandbox = Sandbox::new(tag);
    sandbox.fake_claude();
    sandbox.setup();
    sandbox.write_agents("rules/AGENTS.md", "# Rules\n\nAlways answer in French.\n");
    sandbox.write_agents(
        "skills/release/SKILL.md",
        &skill_md("release", "Ship a release.", "Tag, then publish."),
    );
    sandbox.write_agents("skills/release/references/guide.md", "The long guide.\n");
    sandbox.write_agents(
        "skills/review/SKILL.md",
        &skill_md("review", "Review a diff.", "Read every line."),
    );
    sandbox.write_agents(
        "vendor/demo/SKILL.md",
        &skill_md("demo", "A third-party skill.", "Demo v1"),
    );
    sandbox.write_agents(
        "vendor/demo/skill.source.json",
        r#"{"repo":"https://skills.test.invalid/demo/other","commit":"1111111aaaaaaa","path":"."}"#,
    );
    sandbox.write_agents(
        "plugins/kit/.claude-plugin/plugin.json",
        r#"{"name":"kit","version":"1.2.0","description":"A kit of skills."}"#,
    );
    sandbox.write_agents(
        "plugins/kit/skills/audit/SKILL.md",
        &skill_md("audit", "Audit a page.", "Look at it."),
    );
    sandbox.write_agents(
        "plugins/kit/plugin.source.json",
        r#"{"repo":"https://skills.test.invalid/demo/kit","commit":"2222222bbbbbbb","claude":"."}"#,
    );
    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{}{}", out, err);
    sandbox
}

#[test]
fn l_etat_et_le_contenu_se_lisent_avec_le_jeton_ou_la_session() {
    let mut sandbox = fixture("read");
    // Ce que les passes automatiques ont laissé : une version en attente, une retenue, une
    // annulée, un compte rendu pas encore dit, une erreur au journal de synchronisation.
    sandbox.write(
        "mp/state/agents-updates.json",
        &json!({
            "last_run": 1_795_000_000u64,
            "items": {
                "skill:demo": {"checked": "c1", "candidate": "f1", "first_seen": 1_795_000_000u64},
                "plugin:kit": {"checked": "c2", "candidate": "f2", "first_seen": 1_794_000_000u64,
                    "held": "adds scripts/run.sh"},
                "skill:old": {"checked": "c3", "rejected": "f3"}
            }
        })
        .to_string(),
    );
    sandbox.write(
        "mp/state/agents-updates-report.json",
        r#"{"updated":["demo"],"held":[{"name":"kit","reason":"adds scripts/run.sh"}]}"#,
    );
    sandbox.write(
        "mp/logs/agents-sync.log",
        "2026-12-01 10:00:00 sync: linked release\n2026-12-01 10:00:01 sync error: claude plugin install kit: boom\n",
    );
    sandbox.serve();

    let (status, _) = sandbox.request("GET", "/api/agents/status", None, None);
    assert_eq!(status, 401, "sans jeton");
    let (status, with_session) =
        sandbox.request("GET", "/api/agents/status", Some(&sandbox.session), None);
    assert_eq!(status, 200, "{}", with_session);
    let (status, state) = sandbox.get("/api/agents/status");
    assert_eq!(status, 200, "{}", state);
    assert_eq!(state, with_session, "même réponse avec le jeton principal");

    assert_eq!(
        state["agents_dir"],
        sandbox.p("mp/agents").display().to_string()
    );
    assert_eq!(state["set_up"], true);
    let claude = state["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["id"] == "claude")
        .expect("Claude Code");
    assert_eq!(claude["name"], "Claude Code");
    assert_eq!(claude["wired"], true);
    assert_eq!(
        state["auto_update"],
        json!({"auto": true, "auto_forced": false, "delay_days": 3, "max_delay_days": 30,
            "trusted": [], "last_run": 1_795_000_000u64})
    );
    assert_eq!(state["updates"]["waiting"][0]["name"], "demo");
    assert_eq!(
        state["updates"]["waiting"][0]["installs_after"],
        1_795_000_000u64 + 3 * 86_400
    );
    assert_eq!(state["updates"]["held"][0]["name"], "kit");
    assert_eq!(state["updates"]["held"][0]["reason"], "adds scripts/run.sh");
    assert_eq!(state["updates"]["rejected"][0]["name"], "old");
    assert_eq!(
        state["last_report"],
        json!({"updated": ["demo"], "held": [{"name": "kit", "reason": "adds scripts/run.sh"}]})
    );
    assert_eq!(
        state["sync_errors"],
        json!(["2026-12-01 10:00:01 sync error: claude plugin install kit: boom"])
    );
    let (page_status, page_state) = sandbox.request(
        "GET",
        "/api/agents/status?errors=summary",
        Some(&sandbox.session),
        None,
    );
    assert_eq!(page_status, 200);
    assert_eq!(
        page_state["sync_errors"],
        json!(["Previous synchronization error"])
    );
    assert!(!page_state.to_string().contains("plugin install kit: boom"));
    let third: Vec<(&str, &str)> = state["third_party"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["kind"].as_str().unwrap(),
                item["name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(third, vec![("skill", "demo"), ("plugin", "kit")]);
    assert_eq!(
        state["third_party"][0]["repo"],
        "https://skills.test.invalid/demo/other"
    );
    assert_eq!(state["third_party"][0]["update_ready"], false);
    assert_eq!(state["third_party"][0]["has_backup"], false);
    // Lire l'état ne consomme pas le compte rendu.
    assert!(sandbox.p("mp/state/agents-updates-report.json").is_file());

    // Un skill : son SKILL.md et la liste de ses autres fichiers, puis un de ces fichiers.
    let (status, skill) = sandbox.get("/api/agents/item?type=skill&name=release");
    assert_eq!(status, 200, "{}", skill);
    assert!(skill["content"]
        .as_str()
        .unwrap()
        .contains("Tag, then publish."));
    assert_eq!(skill["files"], json!(["references/guide.md"]));
    assert_eq!(skill["origin"], "perso");
    let (status, file) =
        sandbox.get("/api/agents/item?type=skill&name=release&file=references%2Fguide.md");
    assert_eq!(status, 200, "{}", file);
    assert_eq!(file["content"], "The long guide.\n");
    let (status, vendor) = sandbox.get("/api/agents/item?type=skill&name=demo");
    assert_eq!(status, 200, "{}", vendor);
    assert_eq!(vendor["source"]["commit"], "1111111aaaaaaa");
    assert_eq!(vendor["update"], Value::Null);

    let (status, rule) = sandbox.get("/api/agents/item?type=rule&name=AGENTS.md");
    assert_eq!(status, 200, "{}", rule);
    assert!(rule["content"]
        .as_str()
        .unwrap()
        .contains("Always answer in French."));

    let (status, plugin) = sandbox.get("/api/agents/item?type=plugin&name=kit");
    assert_eq!(status, 200, "{}", plugin);
    assert!(plugin["manifest"]
        .as_str()
        .unwrap()
        .contains("\"version\":\"1.2.0\""));
    assert_eq!(plugin["version"], "1.2.0");
    assert_eq!(
        plugin["source"]["repo"],
        "https://skills.test.invalid/demo/kit"
    );
    assert_eq!(plugin["skills"][0]["name"], "kit:audit");

    // Noms et chemins invalides : refusés avant toute lecture.
    std::os::unix::fs::symlink("/etc/hosts", sandbox.agents("skills/release/hosts.md")).unwrap();
    sandbox.write_agents("skills/release/big.md", &"x".repeat(256 * 1024 + 1));
    for (query, expected) in [
        ("type=skill", 400),
        ("name=release", 400),
        ("type=bogus&name=release", 400),
        ("type=skill&name=..%2Frelease", 400),
        ("type=skill&name=%2Fetc%2Fpasswd", 400),
        ("type=skill&name=.hidden", 400),
        ("type=plugin&name=..", 400),
        (
            "type=skill&name=release&file=..%2F..%2Frules%2FAGENTS.md",
            400,
        ),
        ("type=skill&name=release&file=%2Fetc%2Fhosts", 400),
        (
            "type=skill&name=release&file=references%2F..%2F..%2Freview%2FSKILL.md",
            400,
        ),
        ("type=skill&name=release&file=hosts.md", 400),
        ("type=rule&name=AGENTS.md&file=x.md", 400),
        ("type=skill&name=release&file=big.md", 413),
        ("type=skill&name=release&file=absent.md", 404),
        ("type=skill&name=absent", 404),
        ("type=rule&name=OTHER.md", 404),
        ("type=plugin&name=absent", 404),
    ] {
        let (status, body) = sandbox.get(&format!("/api/agents/item?{}", query));
        assert_eq!(status, expected, "{} -> {}", query, body);
        assert!(body["error"].is_string(), "{} -> {}", query, body);
        assert!(
            !body.to_string().contains("localhost"),
            "le contenu de /etc/hosts ne sort pas : {}",
            body
        );
    }
}

#[test]
fn l_etat_donne_le_cout_estime_au_demarrage() {
    let mut sandbox = fixture("cost");
    sandbox.write_agents(
        "skills/release/SKILL.md",
        &format!(
            "---\nname: release\ndescription: {}\nwhen_to_use: Before a tag.\n---\nTag, then publish.\n",
            "r".repeat(1600)
        ),
    );
    sandbox.serve();
    let (status, _) = sandbox.request("GET", "/api/agents/status", None, None);
    assert_eq!(status, 401, "sans jeton");
    let (status, state) = sandbox.get("/api/agents/status");
    assert_eq!(status, 200, "{}", state);
    let cost = &state["cost"];
    assert_eq!(cost["estimated"], true);
    assert!(cost["method"].as_str().unwrap().contains("estimates"));
    assert!(cost["real_cost"].as_str().unwrap().contains("/context"));
    assert_eq!(cost["rules"]["chars"], 34);
    assert_eq!(cost["rules"]["tokens_estimated"], 9);
    assert_eq!(
        cost["rules"]["loaded"],
        "in full at the start of every conversation"
    );
    let rows: Vec<(&str, u64, u64)> = cost["skills"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["name"].as_str().unwrap(),
                item["startup_chars"].as_u64().unwrap(),
                item["truncated_chars"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("release", 7 + 1600 + 1 + 13, 1614 - 1536),
            ("demo", 24, 0),
            ("kit:audit", 22, 0),
            ("review", 20, 0),
        ]
    );
    assert_eq!(cost["skills"]["count"], 4);
    assert_eq!(cost["skills"]["startup_chars"], 1621 + 24 + 22 + 20);
    assert_eq!(cost["skills"]["startup_tokens_estimated"], 422);
    assert_eq!(cost["startup_tokens_estimated"], 431, "1 687 + 34 octets");
    assert_eq!(cost["budgets"][0]["tool"], "claude_code");
    assert_eq!(cost["budgets"][0]["listing_chars"], 1687 - 78);
    assert_eq!(cost["budgets"][1]["tool"], "codex");
    assert_eq!(cost["budgets"][2]["note"], "no documented budget");
    assert_eq!(cost["findings"][0]["kind"], "truncated");
    assert_eq!(cost["findings"][0]["skills"], json!(["release"]));
    assert_eq!(cost["findings"].as_array().unwrap().len(), 1);
}

#[test]
fn les_ecritures_sont_reservees_a_la_page() {
    let mut sandbox = fixture("forbidden");
    sandbox.serve();
    let writes = [
        ("POST", "/api/agents/sync", json!({})),
        ("POST", "/api/agents/updates/check", json!({})),
        (
            "POST",
            "/api/agents/updates/apply",
            json!({"kind": "skill", "name": "demo"}),
        ),
        (
            "POST",
            "/api/agents/skills/stage",
            json!({"repo": "owner/repo"}),
        ),
        (
            "POST",
            "/api/agents/skills/apply",
            json!({"name": "alpha", "repo": "owner/repo"}),
        ),
        ("POST", "/api/agents/rollback", json!({"name": "demo"})),
        ("PUT", "/api/agents/settings", json!({"auto": true})),
        (
            "POST",
            "/api/agents/enforced/deny",
            json!({"rule": "mcp__Example_Server"}),
        ),
        (
            "POST",
            "/api/agents/enforced/deny/remove",
            json!({"rule": "mcp__Example_Server"}),
        ),
        (
            "POST",
            "/api/agents/enforced/codex",
            json!({"form": "server", "server": "example"}),
        ),
        (
            "POST",
            "/api/agents/enforced/codex/remove",
            json!({"form": "server", "server": "example"}),
        ),
        (
            "POST",
            "/api/agents/tools/connect",
            json!({"tool": "codex"}),
        ),
        (
            "POST",
            "/api/agents/tools/disconnect",
            json!({"tool": "claude"}),
        ),
        (
            "PUT",
            "/api/agents/profiles",
            json!({"action": "family_save", "family": "mobile"}),
        ),
        ("POST", "/api/agents/profiles/preview", json!({})),
        ("POST", "/api/agents/profiles/apply", json!({})),
        ("POST", "/api/agents/profiles/clear", json!({})),
    ];
    for (method, path, body) in &writes {
        // Le jeton principal (celui des clients MCP) lit, mais n'écrit pas.
        let (status, answer) = sandbox.request(method, path, Some(TOKEN), Some(body));
        assert_eq!(status, 403, "{} {} -> {}", method, path, answer);
        assert_eq!(answer["code"], "forbidden");
        let (status, _) = sandbox.request(method, path, None, Some(body));
        assert_eq!(status, 401, "{} {} sans jeton", method, path);
        // La mauvaise méthode n'est pas une écriture, même depuis la page.
        let other = if *method == "POST" { "PUT" } else { "POST" };
        let (status, _) = sandbox.request(other, path, Some(&sandbox.session), Some(body));
        assert_eq!(status, 405, "{} {}", other, path);
    }
    let (status, _) = sandbox.page("POST", "/api/agents/unknown", json!({}));
    assert_eq!(status, 404);
    // Rien n'a été écrit ni préparé.
    assert!(!sandbox.p("mp/config/agents-updates.json").exists());
    assert!(!sandbox.agents("vendor/.updates").exists());
    assert!(!sandbox.agents("vendor/.backups").exists());
    assert!(!sandbox.agents("enforced.json").exists());
    assert!(!sandbox.agents("profiles.json").exists());
    assert!(!sandbox.p("home/.claude/settings.json").exists());
    // Aucun outil n'a été branché ni débranché.
    assert!(!sandbox.p("home/.codex").exists());
    let (_, state) = sandbox.get("/api/agents/status");
    let wired: Vec<&str> = state["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["wired"] == true)
        .filter_map(|tool| tool["id"].as_str())
        .collect();
    assert_eq!(wired, ["claude"]);
    // Chaque refus est au journal d'audit.
    let actions = [
        "agents.sync",
        "agents.updates.check",
        "agents.updates.apply",
        "agents.skills.stage",
        "agents.skills.apply",
        "agents.rollback",
        "agents.settings",
        "agents.enforced.deny.add",
        "agents.enforced.deny.remove",
        "agents.enforced.codex.add",
        "agents.enforced.codex.remove",
        "agents.tools.connect",
        "agents.tools.disconnect",
        "agents.profiles.edit",
        "agents.profiles.preview",
        "agents.profiles.apply",
        "agents.profiles.clear",
    ];
    let audit = sandbox.audit(&actions);
    for action in actions {
        assert!(
            audit
                .lines()
                .any(|line| line.contains(&format!("\"{}\"", action)) && line.contains("\"error\"")),
            "{} absent du journal d'audit :\n{}",
            action,
            audit
        );
    }
}

#[test]
fn stale_category_edit_is_rejected_and_sync_preserves_assignments() {
    let mut sandbox = fixture("categories");
    sandbox.serve();
    let (_, loaded) = sandbox.get("/api/servers");
    let edit = |method, path, rev: &Value, body: Value| {
        request_version(
            sandbox.port,
            method,
            path,
            Some(&sandbox.session),
            Some(&body),
            rev["revision"].as_str(),
        )
    };
    assert_eq!(
        edit(
            "PUT",
            "/api/settings",
            &loaded,
            json!({"skillCategories":{"demo:one":"code","other:one":"web"}})
        )
        .0,
        200
    );
    assert_eq!(
        edit(
            "PUT",
            "/api/settings",
            &loaded,
            json!({"skillCategories":{"demo:one":"design"}})
        )
        .0,
        409
    );
    assert_eq!(sandbox.page("POST", "/api/agents/sync", json!({})).0, 200);
    let (_, now) = sandbox.get("/api/settings/view");
    assert_eq!(now["skillCategories"]["demo:one"], "code");
    let (status, result) = edit(
        "POST",
        "/api/categories/transfer",
        &now,
        json!({"old":"code","new":"design"}),
    );
    assert_eq!(status, 200, "{result}");
    let (_, after) = sandbox.get("/api/settings/view");
    assert_eq!(
        after["skillCategories"],
        json!({"demo:one":"design","other:one":"web"})
    );
    let ids = |config: &Value| {
        config["categories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|group| group["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&now),
        json!(["design", "code", "system", "business", "web", "security", "agents"])
            .as_array()
            .unwrap()
            .clone()
    );
    assert_eq!(
        ids(&after),
        ids(&now)
            .into_iter()
            .filter(|id| id != "code")
            .collect::<Vec<_>>()
    );
}

#[test]
fn la_page_synchronise_et_change_les_reglages() {
    let mut sandbox = fixture("sync");
    sandbox.serve();

    // Un nouveau skill personnel : la synchronisation le branche et dit ce qu'elle a fait.
    sandbox.write_agents(
        "skills/fresh/SKILL.md",
        &skill_md("fresh", "A new skill.", "Do it."),
    );
    let (status, done) = sandbox.page("POST", "/api/agents/sync", json!({}));
    assert_eq!(status, 200, "{}", done);
    assert_eq!(done["ok"], true, "{}", done);
    assert!(
        done["done"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("fresh")),
        "{}",
        done
    );
    assert!(is_link_to(
        &sandbox.p("home/.claude/skills/fresh"),
        &sandbox.agents("skills/fresh")
    ));
    // Le corps peut être vide : rien à faire la deuxième fois.
    let (status, again) = sandbox.request("POST", "/api/agents/sync", Some(&sandbox.session), None);
    assert_eq!(status, 200, "{}", again);
    assert_eq!(again["done"], json!([]));
    assert_eq!(again["errors"], json!([]));

    // Réglages : validés, écrits en gardant les clés que McpHub ne connaît pas.
    sandbox.write("mp/config/agents-updates.json", r#"{"kept": "as is"}"#);
    let (status, saved) = sandbox.page(
        "PUT",
        "/api/agents/settings",
        json!({"auto": true, "delay_days": 5, "trusted": ["demo"]}),
    );
    assert_eq!(status, 200, "{}", saved);
    assert_eq!(saved["auto_update"]["auto"], true);
    assert_eq!(saved["auto_update"]["delay_days"], 5);
    assert_eq!(saved["auto_update"]["trusted"], json!(["demo"]));
    let file: Value = serde_json::from_str(&sandbox.read("mp/config/agents-updates.json")).unwrap();
    // La confiance est liée à l'origine rangée sous ce nom à cet instant.
    assert_eq!(
        file,
        json!({
            "kept": "as is", "auto": true, "delay_days": 5, "trusted": ["demo"],
            "trusted_origins": {
                "skill:demo": {"repo": "https://skills.test.invalid/demo/other", "path": "."}
            }
        })
    );
    let (status, one) = sandbox.page("PUT", "/api/agents/settings", json!({"delay_days": 0}));
    assert_eq!(status, 200, "{}", one);
    assert_eq!(
        one["auto_update"]["auto"], true,
        "les autres réglages restent"
    );
    let (_, state) = sandbox.get("/api/agents/status");
    assert_eq!(state["auto_update"]["delay_days"], 0);
    assert_eq!(state["third_party"][0]["trusted"], true);

    for body in [
        json!({}),
        json!({"auto": 1}),
        json!({"delay_days": 31}),
        json!({"delay_days": -2}),
        json!({"delay_days": 1.5}),
        json!({"trusted": ["absent"]}),
        json!({"trusted": ["release"]}),
        json!({"trusted": ["../demo"]}),
        json!({"trusted": "demo"}),
        json!({"surprise": true}),
        json!([1, 2]),
    ] {
        let (status, refused) = sandbox.page("PUT", "/api/agents/settings", body.clone());
        assert_eq!(status, 400, "{} -> {}", body, refused);
        assert!(refused["error"].is_string(), "{}", refused);
    }
    let (status, _) = request(
        sandbox.port,
        "PUT",
        "/api/agents/settings",
        Some(&sandbox.session),
        Some(&Value::String("not an object".into())),
    );
    assert_eq!(status, 400);
    let file: Value = serde_json::from_str(&sandbox.read("mp/config/agents-updates.json")).unwrap();
    assert_eq!(file["delay_days"], 0, "un refus n'écrit rien");
    assert_eq!(file["trusted"], json!(["demo"]));

    let audit = sandbox.audit(&["\"agents.sync\"", "agents.settings:auto,delay_days,trusted"]);
    assert!(
        audit
            .lines()
            .any(|line| line.contains("\"agents.sync\"") && line.contains("\"ok\"")),
        "{}",
        audit
    );
    assert!(
        audit.contains("agents.settings:auto,delay_days,trusted"),
        "{}",
        audit
    );
}

#[test]
fn la_page_impose_et_retire_un_outil_refuse() {
    let mut sandbox = fixture("enforced");
    let settings = "{\n  \"model\": \"opus\",\n  \"permissions\": {\n    \"deny\": [\n      \"mcp__Example_Server\"\n    ]\n  }\n}\n";
    sandbox.write("home/.claude/settings.json", settings);
    sandbox.serve();
    let deny = |sandbox: &Sandbox| -> Value {
        let (status, state) = sandbox.get("/api/agents/status");
        assert_eq!(status, 200, "{}", state);
        state["enforced"]["clients"][0]["deny"].clone()
    };

    // Rien d'imposé : l'état le dit, avec le fichier source et celui du client.
    let (_, state) = sandbox.get("/api/agents/status");
    let enforced = &state["enforced"];
    assert_eq!(enforced["available"], true, "{}", enforced);
    assert_eq!(enforced["source_error"], Value::Null);
    assert!(enforced["source"]
        .as_str()
        .unwrap()
        .ends_with("/mp/agents/enforced.json"));
    assert_eq!(enforced["clients"][0]["id"], "claude");
    assert_eq!(enforced["clients"][0]["wired"], true);
    assert_eq!(enforced["clients"][0]["file"], "~/.claude/settings.json");
    assert_eq!(enforced["clients"][0]["deny"], json!([]));

    // Une ligne déjà là est adoptée, une nouvelle est posée.
    let (status, added) = sandbox.page(
        "POST",
        "/api/agents/enforced/deny",
        json!({"rule": "mcp__Example_Server"}),
    );
    assert_eq!(status, 200, "{}", added);
    assert_eq!(added["state"], "adopted", "{}", added);
    assert_eq!(sandbox.read("home/.claude/settings.json"), settings);
    let (status, added) = sandbox.page(
        "POST",
        "/api/agents/enforced/deny",
        json!({"rule": "  WebSearch  "}),
    );
    assert_eq!(status, 200, "{}", added);
    assert_eq!(added["rule"], "WebSearch");
    assert_eq!(added["state"], "applied", "{}", added);
    assert_eq!(added["sync"]["errors"], json!([]));
    let with_rule = settings.replace(
        "\"mcp__Example_Server\"\n",
        "\"mcp__Example_Server\",\n      \"WebSearch\"\n",
    );
    assert_eq!(sandbox.read("home/.claude/settings.json"), with_rule);
    assert_eq!(
        deny(&sandbox),
        json!([
            {"rule": "mcp__Example_Server", "state": "adopted", "detail": null},
            {"rule": "WebSearch", "state": "applied", "detail": null},
        ])
    );

    // Refus : sans effet, vide, en double, d'un autre type, trop longue.
    for (body, said) in [
        (json!({"rule": "mcp__example__tool(a:b)"}), "parentheses"),
        (json!({"rule": "   "}), "cannot be empty"),
        (json!({"rule": "WebSearch"}), "already in the list"),
        (json!({"rule": 3}), "rule must be a non-empty string"),
        (json!({}), "rule is required"),
        (json!({"rule": "--json"}), "cannot start with --"),
        (json!({"rule": "x".repeat(301)}), "at most 300 characters"),
    ] {
        let (status, refused) = sandbox.page("POST", "/api/agents/enforced/deny", body.clone());
        assert_eq!(status, 400, "{} -> {}", body, refused);
        assert_eq!(refused["code"], "invalid", "{}", refused);
        assert!(
            refused["error"].as_str().unwrap().contains(said),
            "{}",
            refused
        );
    }
    assert_eq!(sandbox.read("home/.claude/settings.json"), with_rule);

    // Retraits : la règle posée part, la règle adoptée reste chez le client et la page le sait.
    let (status, removed) = sandbox.page(
        "POST",
        "/api/agents/enforced/deny/remove",
        json!({"rule": "WebSearch"}),
    );
    assert_eq!(status, 200, "{}", removed);
    assert_eq!(removed["left_in_place"], false, "{}", removed);
    assert_eq!(sandbox.read("home/.claude/settings.json"), settings);
    let (status, removed) = sandbox.page(
        "POST",
        "/api/agents/enforced/deny/remove",
        json!({"rule": "mcp__Example_Server"}),
    );
    assert_eq!(status, 200, "{}", removed);
    assert_eq!(removed["left_in_place"], true, "{}", removed);
    assert_eq!(removed["file"], "~/.claude/settings.json");
    assert_eq!(sandbox.read("home/.claude/settings.json"), settings);
    assert_eq!(deny(&sandbox), json!([]));
    assert!(!sandbox.agents("enforced.json").exists());
    let (status, missing) = sandbox.page(
        "POST",
        "/api/agents/enforced/deny/remove",
        json!({"rule": "WebSearch"}),
    );
    assert_eq!(status, 404, "{}", missing);
    assert_eq!(missing["code"], "not_found");

    // Des réglages illisibles : la règle est gardée dans la liste, l'état dit pourquoi elle
    // n'est pas posée, et le fichier n'est pas écrit.
    sandbox.write("home/.claude/settings.json", "{ not json");
    let (status, added) = sandbox.page(
        "POST",
        "/api/agents/enforced/deny",
        json!({"rule": "WebSearch"}),
    );
    assert_eq!(status, 200, "{}", added);
    assert_eq!(added["state"], "error", "{}", added);
    assert!(
        added["sync"]["errors"]
            .to_string()
            .contains("not valid JSON"),
        "{}",
        added
    );
    assert_eq!(sandbox.read("home/.claude/settings.json"), "{ not json");
    let (_, state) = sandbox.get("/api/agents/status");
    assert!(
        state["enforced"]["clients"][0]["error"]
            .as_str()
            .unwrap()
            .contains("not valid JSON"),
        "{}",
        state["enforced"]
    );

    // Au journal d'audit : l'action et la règle validée.
    let actions = [
        "agents.enforced.deny.add:WebSearch",
        "agents.enforced.deny.add:mcp__Example_Server",
        "agents.enforced.deny.remove:WebSearch",
        "agents.enforced.deny.remove:mcp__Example_Server",
    ];
    let audit = sandbox.audit(&actions);
    for action in actions {
        assert!(audit.contains(action), "{} absent :\n{}", action, audit);
    }
    assert!(
        !audit.contains("agents.enforced.deny.add:mcp__example__tool"),
        "une règle refusée n'est pas le sujet d'une action"
    );
}

#[test]
fn la_page_coupe_et_retablit_un_serveur_un_outil_et_un_plugin_de_codex() {
    let mut sandbox = fixture("enforced-codex");
    let config = "# Codex\nmodel = \"example-model\"\n\n[mcp_servers.example]\ncommand = \"npx\" # lanceur\n\n[mcp_servers.already-off]\ncommand = \"example\"\nenabled = false\n\n[plugins.\"example-plugin@example-market\"]\nenabled = true\n";
    sandbox.write("home/.codex/config.toml", config);
    let (code, out, err) = sandbox.cli(&["setup", "--tools", "claude,codex"]);
    assert_eq!(code, 0, "{}{}", out, err);
    sandbox.serve();
    let codex = |sandbox: &Sandbox| -> Value {
        let (status, state) = sandbox.get("/api/agents/status");
        assert_eq!(status, 200, "{}", state);
        state["enforced"]["clients"][1].clone()
    };
    let add = "/api/agents/enforced/codex";
    let remove = "/api/agents/enforced/codex/remove";

    // Rien d'imposé : l'état nomme Codex et son fichier, après Claude Code.
    let client = codex(&sandbox);
    assert_eq!(client["id"], "codex", "{}", client);
    assert_eq!(client["wired"], true);
    assert_eq!(client["file"], "~/.codex/config.toml");
    assert_eq!(client["settings"], json!([]));
    assert_eq!(sandbox.read("home/.codex/config.toml"), config);

    // Les trois formes sont posées, un réglage déjà là est adopté, une cible absente attend.
    let (status, added) = sandbox.page(
        "POST",
        add,
        json!({"form": "server", "server": " example "}),
    );
    assert_eq!(status, 200, "{}", added);
    assert_eq!(
        added["setting"],
        json!({"form": "server", "server": "example"})
    );
    assert_eq!(added["label"], "server \"example\"");
    assert_eq!(added["state"], "applied", "{}", added);
    assert_eq!(added["sync"]["errors"], json!([]));
    let (status, added) = sandbox.page(
        "POST",
        add,
        json!({"form": "tool", "server": "example", "tool": "delete_item"}),
    );
    assert_eq!(
        (status, added["state"].as_str()),
        (200, Some("applied")),
        "{}",
        added
    );
    let (status, added) = sandbox.page(
        "POST",
        add,
        json!({"form": "plugin", "plugin": "example-plugin@example-market"}),
    );
    assert_eq!(
        (status, added["state"].as_str()),
        (200, Some("applied")),
        "{}",
        added
    );
    let (status, added) = sandbox.page(
        "POST",
        add,
        json!({"form": "server", "server": "already-off"}),
    );
    assert_eq!(
        (status, added["state"].as_str()),
        (200, Some("adopted")),
        "{}",
        added
    );
    let (status, added) = sandbox.page("POST", add, json!({"form": "server", "server": "later"}));
    assert_eq!(
        (status, added["state"].as_str()),
        (200, Some("missing")),
        "{}",
        added
    );
    assert!(
        added["detail"]
            .as_str()
            .unwrap()
            .contains("Codex has no MCP server \"later\""),
        "{}",
        added
    );
    let posed = config
        .replace(
            "command = \"npx\" # lanceur\n",
            "command = \"npx\" # lanceur\nenabled = false\ndisabled_tools = [\"delete_item\"]\n",
        )
        .replace(
            "[plugins.\"example-plugin@example-market\"]\nenabled = true",
            "[plugins.\"example-plugin@example-market\"]\nenabled = false",
        );
    assert_eq!(sandbox.read("home/.codex/config.toml"), posed);
    let rows = codex(&sandbox)["settings"].clone();
    assert_eq!(
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| (
                row["label"].as_str().unwrap(),
                row["state"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            ("server \"example\"", "applied"),
            ("server \"already-off\"", "adopted"),
            ("server \"later\"", "missing"),
            ("tool \"delete_item\" of server \"example\"", "applied"),
            ("plugin \"example-plugin@example-market\"", "applied"),
        ]
    );
    assert_eq!(rows[3]["form"], "tool");
    assert_eq!(rows[3]["server"], "example");
    assert_eq!(rows[3]["tool"], "delete_item");

    // Refus : forme inconnue, nom manquant, vide, d'un autre type, en double, mal nommé.
    for (body, said) in [
        (json!({}), "form is required"),
        (
            json!({"form": "feature", "server": "example"}),
            "form must be server, tool or plugin",
        ),
        (json!({"form": "server"}), "server is required"),
        (
            json!({"form": "tool", "server": "example"}),
            "tool is required",
        ),
        (
            json!({"form": "server", "server": 3}),
            "server must be a non-empty string",
        ),
        (
            json!({"form": "server", "server": "   "}),
            "cannot be empty",
        ),
        (
            json!({"form": "server", "server": "a\tb"}),
            "server must be one line",
        ),
        (
            json!({"form": "server", "server": "--json"}),
            "server cannot start with --",
        ),
        (
            json!({"form": "tool", "server": "example", "tool": "--apply"}),
            "tool cannot start with --",
        ),
        (
            json!({"form": "server", "server": "x".repeat(301)}),
            "at most 300 characters",
        ),
        (
            json!({"form": "server", "server": "example"}),
            "already in the list",
        ),
        (
            json!({"form": "plugin", "plugin": "example-plugin"}),
            "plugin-name@marketplace-name",
        ),
    ] {
        let (status, refused) = sandbox.page("POST", add, body.clone());
        assert_eq!(status, 400, "{} -> {}", body, refused);
        assert_eq!(refused["code"], "invalid", "{}", refused);
        assert!(
            refused["error"].as_str().unwrap().contains(said),
            "{} -> {}",
            body,
            refused
        );
    }
    assert_eq!(sandbox.read("home/.codex/config.toml"), posed);

    // Retraits : ce que McpHub a posé est défait, le réglage adopté reste et la page le sait.
    for body in [
        json!({"form": "server", "server": "example"}),
        json!({"form": "tool", "server": "example", "tool": "delete_item"}),
        json!({"form": "plugin", "plugin": "example-plugin@example-market"}),
        json!({"form": "server", "server": "later"}),
    ] {
        let (status, removed) = sandbox.page("POST", remove, body.clone());
        assert_eq!(status, 200, "{} -> {}", body, removed);
        assert_eq!(removed["left_in_place"], false, "{}", removed);
    }
    assert_eq!(
        sandbox.read("home/.codex/config.toml"),
        config,
        "octet pour octet"
    );
    let (status, removed) = sandbox.page(
        "POST",
        remove,
        json!({"form": "server", "server": "already-off"}),
    );
    assert_eq!(status, 200, "{}", removed);
    assert_eq!(removed["left_in_place"], true, "{}", removed);
    assert_eq!(removed["file"], "~/.codex/config.toml");
    assert_eq!(sandbox.read("home/.codex/config.toml"), config);
    assert_eq!(codex(&sandbox)["settings"], json!([]));
    assert!(!sandbox.agents("enforced.json").exists());
    let (status, missing) = sandbox.page(
        "POST",
        remove,
        json!({"form": "server", "server": "example"}),
    );
    assert_eq!(status, 404, "{}", missing);
    assert_eq!(missing["code"], "not_found");

    // Un fichier illisible : le réglage est gardé dans la liste, l'état dit pourquoi il
    // n'est pas posé, et le fichier n'est pas écrit.
    sandbox.write("home/.codex/config.toml", "[mcp_servers.example\n");
    let (status, added) = sandbox.page("POST", add, json!({"form": "server", "server": "example"}));
    assert_eq!(status, 200, "{}", added);
    assert_eq!(added["state"], "error", "{}", added);
    assert!(
        added["sync"]["errors"]
            .to_string()
            .contains("not valid TOML"),
        "{}",
        added
    );
    assert_eq!(
        sandbox.read("home/.codex/config.toml"),
        "[mcp_servers.example\n"
    );
    assert!(
        codex(&sandbox)["error"]
            .as_str()
            .unwrap()
            .contains("not valid TOML"),
        "{}",
        codex(&sandbox)
    );

    // Au journal d'audit : l'action et le réglage validé.
    let actions = [
        "agents.enforced.codex.add:server example",
        "agents.enforced.codex.add:tool example delete_item",
        "agents.enforced.codex.add:plugin example-plugin@example-market",
        "agents.enforced.codex.remove:server already-off",
    ];
    let audit = sandbox.audit(&actions);
    for action in actions {
        assert!(audit.contains(action), "{} absent :\n{}", action, audit);
    }
    assert!(
        !audit.contains("agents.enforced.codex.add:plugin example-plugin\""),
        "un réglage refusé n'est pas le sujet d'une action"
    );
}

#[test]
fn un_skill_de_tiers_s_ajoute_se_met_a_jour_et_s_annule_depuis_la_page() {
    let mut sandbox = Sandbox::new("vendor");
    sandbox.setup();
    sandbox.upstream("Alpha v1");
    sandbox.serve();
    let stored = sandbox.agents("vendor/alpha/SKILL.md");

    // Ce que la page ne peut pas demander : tout ce qui n'est pas owner/repo ou https.
    let local = sandbox.p("upstream").display().to_string();
    for repo in [
        local.as_str(),
        "file:///tmp/repo",
        "ssh://git@github.com/owner/repo",
        "git@github.com:owner/repo.git",
        "http://github.com/owner/repo",
        "--upload-pack=touch /tmp/x",
        "-x/y",
        "../upstream",
        "https://user:secret@github.com/owner/repo",
    ] {
        let (status, refused) =
            sandbox.page("POST", "/api/agents/skills/stage", json!({"repo": repo}));
        assert_eq!(status, 400, "{} -> {}", repo, refused);
    }
    for body in [
        json!({}),
        json!({"repo": 3}),
        json!({"repo": UPSTREAM, "skill": "../alpha"}),
        json!({"repo": UPSTREAM, "path": "../outside"}),
        json!({"repo": UPSTREAM, "path": "/abs"}),
        json!({"repo": UPSTREAM, "branch": "--upload-pack=x"}),
    ] {
        let (status, refused) = sandbox.page("POST", "/api/agents/skills/stage", body.clone());
        assert_eq!(status, 400, "{} -> {}", body, refused);
    }
    assert!(
        !sandbox.agents("vendor/.updates").exists(),
        "un refus ne prépare rien"
    );

    // Préparer : le skill est décrit, rien n'est installé.
    let (status, staged) = sandbox.page(
        "POST",
        "/api/agents/skills/stage",
        json!({"repo": UPSTREAM}),
    );
    assert_eq!(status, 200, "{}", staged);
    assert_eq!(staged["status"], "staged");
    assert_eq!(staged["name"], "alpha");
    assert_eq!(staged["repo"], UPSTREAM);
    assert_eq!(staged["path"], "skills/alpha");
    assert_eq!(staged["commit"].as_str().unwrap().len(), 40);
    assert_eq!(staged["installed"], false);
    assert_eq!(staged["review"]["new"], true);
    assert_eq!(
        staged["review"]["files"],
        json!([{"path": "SKILL.md", "change": "added", "size": 49, "text": true}])
    );
    assert!(
        staged["review"]["diff"]
            .as_str()
            .unwrap()
            .contains("+Alpha v1"),
        "{}",
        staged
    );
    assert_eq!(staged["review"]["diff_truncated"], false);
    assert!(!stored.exists(), "rien n'est installé avant Install");

    // Installer : d'abord ce qui est refusé, puis la copie relue.
    for body in [
        json!({"name": "alpha"}),
        json!({"repo": UPSTREAM}),
        json!({"name": "../alpha", "repo": UPSTREAM}),
        json!({"name": "alpha", "repo": local}),
    ] {
        let (status, refused) = sandbox.page("POST", "/api/agents/skills/apply", body.clone());
        assert_eq!(status, 400, "{} -> {}", body, refused);
    }
    let (status, refused) = sandbox.page(
        "POST",
        "/api/agents/skills/apply",
        json!({"name": "absent", "repo": UPSTREAM}),
    );
    assert_eq!(status, 409, "{}", refused);
    assert_eq!(refused["code"], "nothing_staged");
    let (status, refused) = sandbox.page(
        "POST",
        "/api/agents/skills/apply",
        json!({"name": "alpha", "repo": "https://skills.test.invalid/demo/elsewhere"}),
    );
    assert_eq!(status, 409, "préparé depuis un autre dépôt : {}", refused);
    assert_eq!(refused["code"], "conflict");
    assert!(!stored.exists());

    let (status, installed) = sandbox.page(
        "POST",
        "/api/agents/skills/apply",
        json!({"name": "alpha", "repo": UPSTREAM}),
    );
    assert_eq!(status, 200, "{}", installed);
    assert_eq!(installed["name"], "alpha");
    assert_eq!(installed["sync"]["ok"], true, "{}", installed);
    assert!(std::fs::read_to_string(&stored)
        .unwrap()
        .contains("Alpha v1"));
    assert!(
        is_link_to(
            &sandbox.p("home/.claude/skills/alpha"),
            &sandbox.agents("vendor/alpha")
        ),
        "installer synchronise les outils"
    );

    // Rien de neuf en amont.
    let (status, checked) = sandbox.page("POST", "/api/agents/updates/check", json!({}));
    assert_eq!(status, 200, "{}", checked);
    assert_eq!(checked["updates"], 0, "{}", checked);
    assert_eq!(checked["up_to_date"], 1);
    assert_eq!(checked["items"][0]["status"], "up_to_date");

    // L'amont avance : la vérification prépare et montre le diff, sans rien appliquer.
    sandbox.upstream_commit("Alpha v2");
    let (status, checked) = sandbox.page("POST", "/api/agents/updates/check", json!({}));
    assert_eq!(status, 200, "{}", checked);
    assert_eq!(checked["updates"], 1, "{}", checked);
    assert_eq!(checked["diff_limit_bytes"], 65_536);
    let item = &checked["items"][0];
    assert_eq!(item["kind"], "skill");
    assert_eq!(item["name"], "alpha");
    assert_eq!(item["status"], "update");
    assert_eq!(item["review"]["files"][0]["change"], "modified");
    let diff = item["review"]["diff"].as_str().unwrap();
    assert!(
        diff.contains("-Alpha v1") && diff.contains("+Alpha v2"),
        "{}",
        diff
    );
    assert!(std::fs::read_to_string(&stored)
        .unwrap()
        .contains("Alpha v1"));
    let (_, state) = sandbox.get("/api/agents/status");
    assert_eq!(state["third_party"][0]["update_ready"], true, "{}", state);
    let (_, read) = sandbox.get("/api/agents/item?type=skill&name=alpha");
    assert_eq!(read["update"]["to_commit"], item["review"]["to_commit"]);

    // Appliquer une mise à jour : une seule, nommée.
    for body in [
        json!({"name": "alpha"}),
        json!({"kind": "rule", "name": "alpha"}),
        json!({"kind": "skill", "name": "../alpha"}),
        json!({"kind": "skill"}),
    ] {
        let (status, refused) = sandbox.page("POST", "/api/agents/updates/apply", body.clone());
        assert_eq!(status, 400, "{} -> {}", body, refused);
    }
    let (status, refused) = sandbox.page(
        "POST",
        "/api/agents/updates/apply",
        json!({"kind": "skill", "name": "absent"}),
    );
    assert_eq!(status, 404, "{}", refused);
    let (status, refused) = sandbox.page(
        "POST",
        "/api/agents/updates/apply",
        json!({"kind": "plugin", "name": "alpha"}),
    );
    assert_eq!(status, 404, "{}", refused);
    let (status, applied) = sandbox.page(
        "POST",
        "/api/agents/updates/apply",
        json!({"kind": "skill", "name": "alpha"}),
    );
    assert_eq!(status, 200, "{}", applied);
    assert!(applied["backup"]
        .as_str()
        .unwrap()
        .contains(".backups/alpha/"));
    assert!(std::fs::read_to_string(&stored)
        .unwrap()
        .contains("Alpha v2"));
    let (status, refused) = sandbox.page(
        "POST",
        "/api/agents/updates/apply",
        json!({"kind": "skill", "name": "alpha"}),
    );
    assert_eq!(status, 409, "déjà appliquée : {}", refused);
    assert_eq!(refused["code"], "nothing_staged");
    let (_, state) = sandbox.get("/api/agents/status");
    assert_eq!(state["third_party"][0]["update_ready"], false);
    assert_eq!(state["third_party"][0]["has_backup"], true);

    // Annuler : la copie précédente revient, et cette version n'est plus proposée d'office.
    for body in [json!({}), json!({"name": "../alpha"}), json!({"name": 4})] {
        let (status, refused) = sandbox.page("POST", "/api/agents/rollback", body.clone());
        assert_eq!(status, 400, "{} -> {}", body, refused);
    }
    let (status, refused) = sandbox.page("POST", "/api/agents/rollback", json!({"name": "absent"}));
    assert_eq!(status, 404, "{}", refused);
    let (status, undone) = sandbox.page("POST", "/api/agents/rollback", json!({"name": "alpha"}));
    assert_eq!(status, 200, "{}", undone);
    assert_eq!(undone["restored"], true);
    assert!(std::fs::read_to_string(&stored)
        .unwrap()
        .contains("Alpha v1"));
    let (_, state) = sandbox.get("/api/agents/status");
    assert_eq!(
        state["updates"]["rejected"][0]["name"], "alpha",
        "{}",
        state
    );
    assert_eq!(state["third_party"][0]["has_backup"], false);
    let (status, refused) = sandbox.page("POST", "/api/agents/rollback", json!({"name": "alpha"}));
    assert_eq!(status, 409, "plus rien à annuler : {}", refused);
    assert_eq!(refused["code"], "no_backup");

    let actions = [
        format!("agents.skills.stage:{}", UPSTREAM),
        "agents.skills.apply:alpha".to_string(),
        "agents.updates.check".to_string(),
        "agents.updates.apply:skill/alpha".to_string(),
        "agents.rollback:alpha".to_string(),
    ];
    let audit = sandbox.audit(&actions);
    for action in actions {
        assert!(
            audit
                .lines()
                .any(|line| line.contains(&action) && line.contains("\"ok\"")),
            "{} absent du journal d'audit :\n{}",
            action,
            audit
        );
    }
}

#[test]
fn un_depot_a_plusieurs_skills_demande_lequel() {
    let mut sandbox = Sandbox::new("choose");
    sandbox.setup();
    sandbox.upstream("Alpha v1");
    sandbox.write(
        "upstream/skills/beta/SKILL.md",
        &skill_md("beta", "Second.", "Beta v1"),
    );
    let repo = sandbox.p("upstream");
    sandbox.git(&repo, &["add", "-A"]);
    sandbox.git(&repo, &["commit", "--quiet", "-m", "beta"]);
    sandbox.serve();

    let (status, choice) = sandbox.page(
        "POST",
        "/api/agents/skills/stage",
        json!({"repo": UPSTREAM}),
    );
    assert_eq!(status, 200, "{}", choice);
    assert_eq!(choice["status"], "choose");
    assert_eq!(choice["choose"], json!(["alpha", "beta"]));
    assert!(
        !sandbox.agents("vendor/.updates/alpha").exists(),
        "rien n'est préparé"
    );
    let (status, staged) = sandbox.page(
        "POST",
        "/api/agents/skills/stage",
        json!({"repo": UPSTREAM, "skill": "beta", "branch": "main"}),
    );
    assert_eq!(status, 200, "{}", staged);
    assert_eq!(staged["name"], "beta");
    assert_eq!(staged["branch"], "main");
    let (status, missing) = sandbox.page(
        "POST",
        "/api/agents/skills/stage",
        json!({"repo": UPSTREAM, "skill": "gamma"}),
    );
    assert_eq!(status, 502, "{}", missing);
    assert_eq!(missing["code"], "fetch_failed");
}

#[test]
fn une_seule_operation_a_la_fois() {
    let mut sandbox = Sandbox::new("busy");
    sandbox.setup();
    // Un `git` qui dit qu'il a démarré puis attend qu'on le libère : l'opération reste en
    // cours aussi longtemps que l'essai le veut.
    sandbox.executable(
        "bin/git",
        r#"#!/bin/sh
PATH=/bin:/usr/bin
touch "$HOME/git-started"
n=0
while [ ! -f "$HOME/git-release" ] && [ "$n" -lt 600 ]; do sleep 0.1; n=$((n+1)); done
echo "fatal: unable to access the test repository" >&2
exit 128
"#,
    );
    sandbox.serve();

    let port = sandbox.port;
    let session = sandbox.session.clone();
    let first = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/api/agents/skills/stage",
            Some(&session),
            Some(&json!({"repo": "owner/repo"})),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    while !sandbox.p("home/git-started").exists() {
        assert!(
            Instant::now() < deadline,
            "la première opération n'a pas démarré"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    for (method, path, body) in [
        ("POST", "/api/agents/sync", json!({})),
        ("POST", "/api/agents/updates/check", json!({})),
        ("POST", "/api/agents/rollback", json!({"name": "demo"})),
        ("PUT", "/api/agents/settings", json!({"delay_days": 2})),
        (
            "POST",
            "/api/agents/tools/connect",
            json!({"tool": "codex"}),
        ),
        (
            "POST",
            "/api/agents/tools/disconnect",
            json!({"tool": "claude"}),
        ),
    ] {
        let (status, busy) = sandbox.page(method, path, body);
        assert_eq!(status, 409, "{} {} -> {}", method, path, busy);
        assert_eq!(busy["code"], "busy");
        assert_eq!(busy["running"], "fetch a skill");
    }
    assert!(!sandbox.p("mp/config/agents-updates.json").exists());
    assert!(!sandbox.p("home/.codex").exists());
    // Les lectures, elles, ne sont jamais bloquées.
    let (status, _) = sandbox.get("/api/agents/status");
    assert_eq!(status, 200);

    sandbox.write("home/git-release", "");
    let (status, failed) = first.join().unwrap();
    assert_eq!(status, 502, "{}", failed);
    assert_eq!(failed["code"], "fetch_failed");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("unable to access the test repository"),
        "{}",
        failed
    );
    // La place est rendue.
    let (status, done) = sandbox.page("PUT", "/api/agents/settings", json!({"delay_days": 2}));
    assert_eq!(status, 200, "{}", done);
}

/// Les outils de l'état, par identifiant : (branché, détecté).
fn tool_states(state: &Value) -> Vec<(String, bool, bool)> {
    state["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| {
            (
                tool["id"].as_str().expect("id").to_string(),
                tool["wired"] == true,
                tool["detected"] == true,
            )
        })
        .collect()
}

/// Le contenu `kind` de l'outil `tool` dans l'état.
fn tool_content(state: &Value, tool: &str, kind: &str) -> Value {
    state["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|entry| entry["id"] == tool)
        .and_then(|entry| {
            entry["contents"]
                .as_array()
                .expect("contents")
                .iter()
                .find(|content| content["kind"] == kind)
        })
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn l_etat_dit_par_outil_et_par_contenu_ce_qui_est_ecrit_et_lu() {
    let mut sandbox = Sandbox::new("contents");
    sandbox.custom_agents = false;
    std::fs::remove_dir_all(sandbox.p("home/.claude")).unwrap();
    sandbox.write("hub/agents/rules/AGENTS.md", "Be brief.\n");
    sandbox.write(
        "hub/agents/skills/release/SKILL.md",
        &skill_md("release", "Ship a release.", "Tag, then publish."),
    );
    sandbox.serve();
    for tool in ["cursor", "codex", "gemini", "copilot", "windsurf"] {
        let (status, connected) =
            sandbox.page("POST", "/api/agents/tools/connect", json!({"tool": tool}));
        assert_eq!(status, 200, "{}", connected);
    }
    let (status, state) = sandbox.get("/api/agents/status");
    assert_eq!(status, 200, "{}", state);
    // Les champs d'avant restent, les nouveaux s'ajoutent.
    for (id, wired, detected) in tool_states(&state) {
        assert_eq!(
            wired,
            ["cursor", "codex", "gemini", "copilot", "windsurf"].contains(&id.as_str()),
            "{}",
            id
        );
        // Brancher un outil crée son dossier : il est détecté depuis.
        assert_eq!(detected, wired, "{}", id);
    }
    assert!(state["session_note"]
        .as_str()
        .is_some_and(|note| note.contains("restart")));
    // L'application Claude n'est pas un outil branché : l'état dit comment elle lit les skills.
    assert!(state["on_demand_note"].as_str().is_some_and(
        |note| note.contains("skills_list") && note.contains("only when the agent asks")
    ));

    // Écrit là où l'outil dit lire : emplacement et source, jamais « vérifié ».
    for (tool, location) in [
        ("codex", "~/.codex/AGENTS.md"),
        ("gemini", "~/.gemini/GEMINI.md"),
        ("windsurf", "~/.config/devin/AGENTS.md"),
    ] {
        let rules = tool_content(&state, tool, "rules");
        assert_eq!(rules["state"], "documented", "{} {}", tool, rules);
        assert_eq!(rules["location"], location, "{}", rules);
        assert!(
            rules["source"]
                .as_str()
                .is_some_and(|source| source.starts_with("https://")),
            "{}",
            rules
        );
    }
    assert!(
        !state.to_string().to_lowercase().contains("verified"),
        "{}",
        state
    );
    // Sans Claude Code branché, pas de doublon possible à signaler chez Devin.
    let devin = tool_content(&state, "windsurf", "rules");
    assert!(
        !devin["detail"].as_str().unwrap().contains("twice"),
        "{}",
        devin
    );

    // Écrit, lecture non garantie : la raison et ce que l'utilisateur peut faire.
    let cursor = tool_content(&state, "cursor", "rules");
    assert_eq!(cursor["state"], "unconfirmed", "{}", cursor);
    assert_eq!(cursor["location"], "~/.cursor/rules/agents.mdc");
    assert!(
        cursor["detail"]
            .as_str()
            .unwrap()
            .contains("self-hosted workers")
            && cursor["action"]
                .as_str()
                .unwrap()
                .contains("Customize → Rules"),
        "{}",
        cursor
    );
    let copilot = tool_content(&state, "copilot", "rules");
    assert_eq!(copilot["state"], "unconfirmed", "{}", copilot);
    assert!(
        copilot["detail"].as_str().unwrap().contains("Local chat"),
        "{}",
        copilot
    );
    let attention = |state: &Value, tool: &str| {
        state["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == tool)
            .map(|entry| entry["needs_attention"].clone())
    };
    assert_eq!(attention(&state, "cursor"), Some(json!(1)));
    assert_eq!(attention(&state, "codex"), Some(json!(0)));

    // Les skills : le lien partagé, compté ; ni plugins ni réglages imposés ici.
    for tool in ["cursor", "codex", "gemini", "copilot", "windsurf"] {
        let skills = tool_content(&state, tool, "skills");
        assert_eq!(skills["state"], "documented", "{} {}", tool, skills);
        assert_eq!(skills["location"], "~/.agents/skills", "{}", skills);
        assert!(
            skills["detail"]
                .as_str()
                .unwrap()
                .starts_with("1 skill linked."),
            "{}",
            skills
        );
        assert_eq!(tool_content(&state, tool, "plugins"), Value::Null);
        assert_eq!(tool_content(&state, tool, "enforced"), Value::Null);
    }
    // Un outil non branché n'a aucun contenu.
    let claude = state["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "claude")
        .unwrap();
    assert_eq!(claude["contents"], json!([]));

    // Un bloc modifié à la main n'est plus régénéré : l'état le dit au lieu de l'annoncer livré.
    let edited = sandbox
        .read("home/.codex/AGENTS.md")
        .replace("Be brief.", "Be brief, edited by hand.");
    sandbox.write("home/.codex/AGENTS.md", &edited);
    sandbox.write("hub/agents/rules/AGENTS.md", "Be precise.\n");
    let (status, synced) = sandbox.page("POST", "/api/agents/sync", json!({}));
    assert_eq!(status, 200, "{}", synced);
    let (_, state) = sandbox.get("/api/agents/status");
    let codex = tool_content(&state, "codex", "rules");
    assert_eq!(codex["state"], "not_written", "{}", codex);
    assert_eq!(attention(&state, "codex"), Some(json!(1)));

    // Avec Claude Code branché, Devin lit aussi son CLAUDE.md : le doublon possible est dit.
    std::fs::create_dir_all(sandbox.p("home/.claude")).unwrap();
    let (status, connected) = sandbox.page(
        "POST",
        "/api/agents/tools/connect",
        json!({"tool": "claude"}),
    );
    assert_eq!(status, 200, "{}", connected);
    let (_, state) = sandbox.get("/api/agents/status");
    let devin = tool_content(&state, "windsurf", "rules");
    assert_eq!(devin["state"], "documented", "{}", devin);
    assert!(
        devin["detail"].as_str().unwrap().contains("twice"),
        "{}",
        devin
    );
    let claude = tool_content(&state, "claude", "skills");
    assert_eq!(claude["location"], "~/.claude/skills", "{}", claude);
    assert_eq!(claude["state"], "documented", "{}", claude);
}

#[test]
fn la_page_branche_et_debranche_un_outil_sur_une_machine_vierge() {
    // Un nouvel utilisateur : Codex installé, aucun dossier d'agents, `agents setup` jamais lancé.
    let mut sandbox = Sandbox::new("tools");
    sandbox.custom_agents = false;
    std::fs::remove_dir_all(sandbox.p("home/.claude")).unwrap();
    std::fs::create_dir_all(sandbox.p("home/.codex")).unwrap();
    sandbox.write("home/.codex/AGENTS.md", "# Codex own\n");
    sandbox.serve();

    // L'état nomme tous les outils connus, branchés ou non, détectés ou non.
    let (status, state) = sandbox.get("/api/agents/status");
    assert_eq!(status, 200, "{}", state);
    assert_eq!(state["set_up"], false);
    assert_eq!(state["exists"], false);
    let tools = tool_states(&state);
    let ids: Vec<&str> = tools.iter().map(|(id, ..)| id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "claude", "cursor", "codex", "gemini", "copilot", "windsurf", "opencode", "cline",
            "roo"
        ]
    );
    for (id, wired, detected) in &tools {
        assert!(!wired, "{} branché avant tout branchement", id);
        assert_eq!(*detected, id == "codex", "{}", id);
    }
    let codex = &state["tools"][2];
    assert_eq!(codex["name"], "Codex");

    // Ce que la page n'a pas le droit de demander : rien, un autre type, un outil inconnu,
    // plusieurs outils d'un coup, une option.
    for body in [
        json!({}),
        json!({"tool": 3}),
        json!({"tool": ""}),
        json!({"tool": "notepad"}),
        json!({"tool": "codex,claude"}),
        json!({"tool": "--dry-run"}),
        json!({"tool": "Codex"}),
    ] {
        for path in ["/api/agents/tools/connect", "/api/agents/tools/disconnect"] {
            let (status, refused) = sandbox.page("POST", path, body.clone());
            assert_eq!(status, 400, "{} {} -> {}", path, body, refused);
            assert_eq!(refused["code"], "invalid");
        }
    }
    assert!(!sandbox.p("hub/agents").exists(), "un refus ne crée rien");

    // Débrancher quand rien n'est branché : rien à faire, rien de créé.
    let (status, nothing) = sandbox.page(
        "POST",
        "/api/agents/tools/disconnect",
        json!({"tool": "codex"}),
    );
    assert_eq!(status, 200, "{}", nothing);
    assert_eq!(nothing["removed"], json!([]));
    assert!(!sandbox.p("hub/agents").exists());

    // Le premier branchement crée le dossier des agents, comme `agents setup`.
    let (status, connected) = sandbox.page(
        "POST",
        "/api/agents/tools/connect",
        json!({"tool": "codex"}),
    );
    assert_eq!(status, 200, "{}", connected);
    assert_eq!(connected["ok"], true, "{}", connected);
    assert_eq!(connected["created"], true);
    assert_eq!(connected["tools"], json!(["codex"]));
    assert!(sandbox.p("hub/agents/rules/AGENTS.md").is_file());
    assert!(sandbox.p("hub/agents/skills").is_dir());
    let codex_rules = sandbox.read("home/.codex/AGENTS.md");
    assert!(codex_rules.starts_with("# Codex own\n"), "{}", codex_rules);
    assert!(codex_rules.contains("MemoryPilot agents: begin"));
    // Seul l'outil demandé est branché : rien n'est créé pour les autres.
    assert!(!sandbox.p("home/.claude").exists());
    assert!(!sandbox.p("home/.gemini").exists());

    let (_, state) = sandbox.get("/api/agents/status");
    assert_eq!(state["set_up"], true);
    assert_eq!(state["exists"], true);
    for (id, wired, _) in tool_states(&state) {
        assert_eq!(wired, id == "codex", "{}", id);
    }
    let (_, catalog) = sandbox.get("/api/skills");
    assert_eq!(catalog["available"], true, "{}", catalog);

    // Un skill écrit ensuite, puis un outil que la machine n'a pas : il se branche quand même.
    sandbox.write(
        "hub/agents/skills/release/SKILL.md",
        &skill_md("release", "Ship a release.", "Tag, then publish."),
    );
    let (status, connected) = sandbox.page(
        "POST",
        "/api/agents/tools/connect",
        json!({"tool": "gemini"}),
    );
    assert_eq!(status, 200, "{}", connected);
    assert_eq!(connected["created"], false);
    assert_eq!(connected["tools"], json!(["codex", "gemini"]));
    assert!(sandbox
        .read("home/.gemini/GEMINI.md")
        .contains("hub/agents/rules/AGENTS.md"));
    let shared = sandbox.p("home/.agents/skills/release");
    assert!(is_link_to(&shared, &sandbox.p("hub/agents/skills/release")));
    // Rebrancher un outil branché ne change rien.
    let (status, again) = sandbox.page(
        "POST",
        "/api/agents/tools/connect",
        json!({"tool": "codex"}),
    );
    assert_eq!(status, 200, "{}", again);
    assert_eq!(again["tools"], json!(["codex", "gemini"]));
    assert_eq!(again["done"], json!([]));

    // Débrancher Codex lui rend son fichier ; Gemini garde ses règles et le skill partagé.
    let (status, removed) = sandbox.page(
        "POST",
        "/api/agents/tools/disconnect",
        json!({"tool": "codex"}),
    );
    assert_eq!(status, 200, "{}", removed);
    assert_eq!(removed["ok"], true, "{}", removed);
    assert_eq!(removed["removed"], json!(["codex"]));
    assert_eq!(removed["tools"], json!(["gemini"]));
    assert_eq!(removed["sync"]["ok"], true, "{}", removed);
    assert_eq!(sandbox.read("home/.codex/AGENTS.md"), "# Codex own\n");
    assert!(sandbox.p("home/.gemini/GEMINI.md").is_file());
    assert!(is_link_to(&shared, &sandbox.p("hub/agents/skills/release")));

    // Le dernier outil parti, plus rien n'est lié ; le dossier et son contenu restent.
    let (status, removed) = sandbox.page(
        "POST",
        "/api/agents/tools/disconnect",
        json!({"tool": "gemini"}),
    );
    assert_eq!(status, 200, "{}", removed);
    assert_eq!(removed["tools"], json!([]));
    assert!(std::fs::symlink_metadata(&shared).is_err());
    assert!(!sandbox.p("home/.gemini/GEMINI.md").exists());
    assert!(sandbox.p("hub/agents/skills/release/SKILL.md").is_file());
    let (_, state) = sandbox.get("/api/agents/status");
    assert_eq!(state["set_up"], true);
    assert!(tool_states(&state).iter().all(|(_, wired, _)| !wired));

    // Chaque branchement est au journal d'audit, avec l'outil.
    let actions = [
        "agents.tools.connect:codex",
        "agents.tools.connect:gemini",
        "agents.tools.disconnect:codex",
        "agents.tools.disconnect:gemini",
    ];
    let audit = sandbox.audit(&actions);
    for action in actions {
        assert!(
            audit
                .lines()
                .any(|line| line.contains(&format!("\"{}\"", action))),
            "{} absent du journal d'audit :\n{}",
            action,
            audit
        );
    }
    // Un refus ne note que l'action : jamais le texte reçu.
    assert!(!audit.contains("notepad"), "{}", audit);
}

/// Vrai dès que `check` l'est, faux s'il ne l'est toujours pas au bout de `limit`.
fn eventually(limit: Duration, check: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    check()
}

#[test]
fn le_demon_synchronise_le_dossier_du_hub_et_jamais_l_ancien_emplacement() {
    let skill = |name: &str| skill_md(name, "A skill.", "Do it.");

    // Le dossier est celui du hub : le démon le garde branché, sans session ni requête.
    let mut hub = Sandbox::new("auto-sync-hub");
    hub.custom_agents = false;
    hub.sync_every = Some(1);
    hub.write("hub/agents/skills/first/SKILL.md", &skill("first"));
    hub.write(
        "hub/agents-state/config/agents-updates.json",
        r#"{"auto":true}"#,
    );
    hub.setup();
    hub.serve();
    let (_, status) = hub.get("/api/agents/status");
    assert_eq!(
        status["agents_dir"],
        hub.p("hub/agents").display().to_string()
    );
    hub.write("hub/agents/skills/late/SKILL.md", &skill("late"));
    let link = hub.p("home/.claude/skills/late");
    assert!(
        eventually(Duration::from_secs(20), || is_link_to(
            &link,
            &hub.p("hub/agents/skills/late")
        )),
        "the background sync wires a new skill"
    );
    // Les mises à jour automatiques sont allumées et n'ont jamais tourné : la passe est due.
    let state = hub.p("hub/agents-state/state/agents-updates.json");
    assert!(
        eventually(Duration::from_secs(20), || {
            std::fs::read_to_string(&state)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|state| state["last_run"].as_u64().unwrap_or(0) > 0)
        }),
        "the background pass runs the automatic update when it is due"
    );
    // Éteint dans les réglages : plus rien, sans redémarrer.
    hub.write(
        "hub/config.json",
        r#"{"servers":{},"settings":{"preload":"none","agents":{"autoSync":false}}}"#,
    );
    std::thread::sleep(Duration::from_millis(2500));
    hub.write("hub/agents/skills/off/SKILL.md", &skill("off"));
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        std::fs::symlink_metadata(hub.p("home/.claude/skills/off")).is_err(),
        "agents.autoSync off: no background sync"
    );

    // À l'ancien emplacement, MemoryPilot synchronise encore : le démon n'y touche pas.
    let mut legacy = Sandbox::new("auto-sync-legacy");
    legacy.custom_agents = false;
    legacy.sync_every = Some(1);
    legacy.write(
        "home/.MemoryPilot/agents/skills/first/SKILL.md",
        &skill("first"),
    );
    legacy.setup();
    assert!(is_link_to(
        &legacy.p("home/.claude/skills/first"),
        &legacy.p("home/.MemoryPilot/agents/skills/first")
    ));
    legacy.serve();
    let (_, status) = legacy.get("/api/agents/status");
    assert_eq!(
        status["agents_dir"],
        legacy.p("home/.MemoryPilot/agents").display().to_string()
    );
    legacy.write(
        "home/.MemoryPilot/agents/skills/late/SKILL.md",
        &skill("late"),
    );
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        std::fs::symlink_metadata(legacy.p("home/.claude/skills/late")).is_err(),
        "no background sync at the former location"
    );
    assert!(!legacy.p("hub/agents").exists() && !legacy.p("hub/agents-state").exists());
    // La synchronisation demandée, elle, marche toujours là-bas.
    let (status, done) = legacy.page("POST", "/api/agents/sync", json!({}));
    assert_eq!(status, 200, "{}", done);
    assert!(is_link_to(
        &legacy.p("home/.claude/skills/late"),
        &legacy.p("home/.MemoryPilot/agents/skills/late")
    ));
}

/// Le projet de racine `root` dans la réponse de `/api/agents/profiles` ou d'une passe.
fn profiles_project<'a>(doc: &'a Value, root: &Path) -> &'a Value {
    doc["projects"]
        .as_array()
        .unwrap_or_else(|| panic!("no projects in {}", doc))
        .iter()
        .find(|project| project["root"] == root.display().to_string())
        .unwrap_or_else(|| panic!("{} not in {}", root.display(), doc))
}

#[test]
fn la_page_gere_les_familles_et_applique_les_skills_par_projet() {
    let mut sandbox = fixture("profiles");
    let app = sandbox.p("code/app");
    sandbox.write("code/app/pubspec.yaml", "");
    sandbox.write(
        "hub/projects.json",
        &json!({"projects": {"app": {"workspaces": [app]}}}).to_string(),
    );
    let settings = app.join(".claude/settings.local.json");
    sandbox.serve();

    // Rien n'est déclaré : la lecture le dit, avec les projets connus et ce que chaque outil sait faire.
    let (status, view) = sandbox.get("/api/agents/profiles");
    assert_eq!(status, 200, "{}", view);
    assert_eq!(view["enabled"], false);
    assert_eq!(view["exists"], false);
    assert_eq!(view["signs"].as_array().unwrap().len(), 10);
    assert_eq!(view["support"][0]["tool"], "claude");
    assert_eq!(view["support"][0]["state"], "documented");
    assert_eq!(view["support"][1]["state"], "unsupported");
    assert_eq!(profiles_project(&view, &app)["reduced"], 0);
    let names: Vec<&str> = view["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|skill| skill["name"].as_str())
        .collect();
    // Le skill du plugin `kit` n'est pas proposé : skillOverrides ne le couvre pas.
    assert_eq!(names, ["demo", "release", "review"]);

    // Ce qui vient de la page est validé avant d'atteindre le fichier source.
    for (body, expected) in [
        (json!({}), 400),
        (json!({"action": "explode"}), 400),
        (json!({"action": "family_save", "family": "a b"}), 400),
        (
            json!({"action": "family_save", "family": "x", "signs": ["python"]}),
            400,
        ),
        (
            json!({"action": "family_save", "family": "x", "files": ["../etc"]}),
            400,
        ),
        (
            json!({"action": "family_add", "family": "ghost", "skill": "release"}),
            404,
        ),
        (json!({"action": "core_add", "skill": "kit:audit"}), 400),
        (json!({"action": "core_add", "skill": "ghost"}), 404),
        (json!({"action": "core_add", "skill": "../x"}), 400),
        (json!({"action": "project_set", "folder": "relative"}), 400),
        (
            json!({"action": "project_set", "folder": "/nowhere/at/all"}),
            400,
        ),
    ] {
        let (status, answer) = sandbox.page("PUT", "/api/agents/profiles", body.clone());
        assert_eq!(status, expected, "{} -> {}", body, answer);
    }
    assert!(!sandbox.agents("profiles.json").exists());

    // Deux familles, un skill dans chacune.
    for body in [
        json!({"action": "family_save", "family": "mobile", "signs": ["flutter"]}),
        json!({"action": "family_save", "family": "web", "signs": ["sveltekit"], "files": ["docs/"]}),
        json!({"action": "family_add", "family": "mobile", "skill": "release"}),
        json!({"action": "family_add", "family": "web", "skill": "review"}),
    ] {
        let (status, answer) = sandbox.page("PUT", "/api/agents/profiles", body.clone());
        assert_eq!(status, 200, "{} -> {}", body, answer);
        // Éteinte : le fichier source change, aucun projet n'est touché.
        assert!(answer.get("applied").is_none(), "{}", answer);
    }
    let source: Value = serde_json::from_str(&sandbox.read("mp/agents/profiles.json")).unwrap();
    assert_eq!(
        source["families"]["web"],
        json!({"skills": ["review"], "signs": ["sveltekit"], "files": ["docs/"]})
    );
    let (_, view) = sandbox.get("/api/agents/profiles");
    let project = profiles_project(&view, &app);
    assert_eq!(
        project["families"],
        json!([{"name": "mobile", "reason": "pubspec.yaml"}])
    );
    assert_eq!(project["reduced_skills"], json!(["review"]));
    assert_eq!(project["pending"], 1);
    assert_eq!(view["estimated"], true);

    // L'aperçu dit ce qui serait écrit, sans écrire ; l'application est refusée tant que la
    // fonction est éteinte.
    let (status, preview) = sandbox.page("POST", "/api/agents/profiles/preview", json!({}));
    assert_eq!(status, 200, "{}", preview);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(profiles_project(&preview, &app)["added"], json!(["review"]));
    assert!(!settings.exists());
    let (status, refused) = sandbox.page("POST", "/api/agents/profiles/apply", json!({}));
    assert_eq!(status, 409, "{}", refused);
    assert_eq!(refused["code"], "disabled");
    assert!(!settings.exists());
    for body in [json!({"folder": "relative"}), json!({"folder": 3})] {
        let (status, _) = sandbox.page("POST", "/api/agents/profiles/preview", body);
        assert_eq!(status, 400);
    }

    // Allumée dans les réglages : la page applique.
    let (status, _) = sandbox.page(
        "PUT",
        "/api/settings",
        json!({"agents": {"projectSkills": true}}),
    );
    assert_eq!(status, 200);
    let (status, applied) = sandbox.page("POST", "/api/agents/profiles/apply", json!({}));
    assert_eq!(status, 200, "{}", applied);
    assert_eq!(profiles_project(&applied, &app)["added"], json!(["review"]));
    assert_eq!(
        std::fs::read_to_string(&settings).unwrap(),
        "{\n  \"skillOverrides\": {\n    \"review\": \"name-only\"\n  }\n}\n"
    );

    // Une modification des familles suit aussitôt dans les projets.
    let (status, edited) = sandbox.page(
        "PUT",
        "/api/agents/profiles",
        json!({"action": "core_add", "skill": "review"}),
    );
    assert_eq!(status, 200, "{}", edited);
    assert_eq!(
        profiles_project(&edited["applied"], &app)["removed"],
        json!(["review"])
    );
    assert!(
        !app.join(".claude").exists(),
        "created by McpHub, empty again"
    );
    let (status, _) = sandbox.page(
        "PUT",
        "/api/agents/profiles",
        json!({"action": "core_remove", "skill": "review"}),
    );
    assert_eq!(status, 200);
    assert!(settings.is_file());

    // La surcharge d'un projet : `mobile` exclue, `release` est réduit lui aussi.
    let folder = app.to_str().unwrap();
    let (status, edited) = sandbox.page(
        "PUT",
        "/api/agents/profiles",
        json!({"action": "project_set", "folder": folder, "exclude": ["mobile"]}),
    );
    assert_eq!(status, 200, "{}", edited);
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(
        written["skillOverrides"],
        json!({"release": "name-only", "review": "name-only"})
    );
    let (_, view) = sandbox.get("/api/agents/profiles");
    let project = profiles_project(&view, &app);
    assert_eq!(project["detected_but_excluded"], json!(["mobile"]));
    assert_eq!(project["written"], 2);
    assert_eq!(project["pending"], 0);

    // Un projet laissé tranquille depuis la page, puis la famille supprimée.
    let (status, cleared) = sandbox.page(
        "POST",
        "/api/agents/profiles/clear",
        json!({"folder": folder}),
    );
    assert_eq!(status, 200, "{}", cleared);
    assert!(!app.join(".claude").exists());
    let (_, view) = sandbox.get("/api/agents/profiles");
    assert_eq!(profiles_project(&view, &app)["off"], true);
    let (status, _) = sandbox.page(
        "PUT",
        "/api/agents/profiles",
        json!({"action": "family_delete", "family": "mobile"}),
    );
    assert_eq!(status, 200);
    let source: Value = serde_json::from_str(&sandbox.read("mp/agents/profiles.json")).unwrap();
    assert!(source["families"].get("mobile").is_none());
    assert_eq!(source["projects"][folder], json!({"off": true}));

    // Un dossier nommé à la main qui n'existe plus se retire de la liste depuis la page.
    let mut source: Value = serde_json::from_str(&sandbox.read("mp/agents/profiles.json")).unwrap();
    source["projects"]["~/gone-project"] = json!({});
    sandbox.write("mp/agents/profiles.json", &source.to_string());
    let (_, view) = sandbox.get("/api/agents/profiles");
    assert_eq!(view["folder_problems"][0]["folder"], "~/gone-project");
    assert_eq!(view["explicit_folders"], json!([folder, "~/gone-project"]));
    let (status, answer) = sandbox.page(
        "PUT",
        "/api/agents/profiles",
        json!({"action": "project_forget", "folder": "~/never-listed"}),
    );
    assert_eq!(status, 400, "{}", answer);
    let (status, answer) = sandbox.page(
        "PUT",
        "/api/agents/profiles",
        json!({"action": "project_forget", "folder": "~/gone-project"}),
    );
    assert_eq!(status, 200, "{}", answer);
    let (_, view) = sandbox.get("/api/agents/profiles");
    assert_eq!(view["folder_problems"], json!([]));

    // Chaque écriture est au journal d'audit, avec ce sur quoi elle a porté.
    let actions = [
        "agents.profiles.edit:family_save:mobile",
        "agents.profiles.edit:family_add:web/review",
        "agents.profiles.edit:core_add:review",
        "agents.profiles.preview",
        "agents.profiles.apply",
        "agents.profiles.clear",
    ];
    let audit = sandbox.audit(&actions);
    for action in actions {
        assert!(audit.contains(action), "{} absent :\n{}", action, audit);
    }
}

#[test]
fn le_demon_applique_les_skills_par_projet_puis_les_reprend_quand_on_eteint() {
    let mut hub = Sandbox::new("auto-profiles");
    hub.custom_agents = false;
    hub.sync_every = Some(1);
    hub.write(
        "hub/agents/skills/release/SKILL.md",
        &skill_md("release", "Ship a release.", "Tag, then publish."),
    );
    hub.write(
        "hub/agents/profiles.json",
        r#"{"families": {"mobile": {"skills": ["release"], "signs": ["flutter"]}}}"#,
    );
    let plain = hub.p("code/plain");
    std::fs::create_dir_all(&plain).unwrap();
    hub.write(
        "hub/projects.json",
        &json!({"projects": {"plain": {"workspaces": [plain]}}}).to_string(),
    );
    let settings = plain.join(".claude/settings.local.json");
    hub.serve();
    // Éteinte par défaut : le démon n'écrit dans aucun projet, même sans outil branché.
    std::thread::sleep(Duration::from_secs(3));
    assert!(!plain.join(".claude").exists());
    assert!(!hub.p("hub/agents-state").exists());

    hub.write(
        "hub/config.json",
        r#"{"servers":{},"settings":{"preload":"none","agents":{"projectSkills":true}}}"#,
    );
    assert!(
        eventually(Duration::from_secs(20), || settings.is_file()),
        "the background pass applies the families"
    );
    assert_eq!(
        std::fs::read_to_string(&settings).unwrap(),
        "{\n  \"skillOverrides\": {\n    \"release\": \"name-only\"\n  }\n}\n"
    );
    // Les passes suivantes n'ont rien à faire : le fichier n'est pas réécrit.
    let written = std::fs::metadata(&settings).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        std::fs::metadata(&settings).unwrap().modified().unwrap(),
        written
    );

    // Éteinte : la passe suivante reprend ses entrées, sans redémarrer.
    hub.write(
        "hub/config.json",
        r#"{"servers":{},"settings":{"preload":"none"}}"#,
    );
    assert!(
        eventually(Duration::from_secs(20), || !plain.join(".claude").exists()),
        "turning the setting off removes what McpHub wrote"
    );
}

/// Un plug-in qui déclare un serveur distant : McpHub le reprend à sa configuration, éteint, et
/// Claude Code reçoit une copie du plug-in sans ce serveur. Le réglage remis à `false` rend le
/// plug-in tel que son éditeur l'a écrit.
#[test]
fn les_serveurs_distants_d_un_plugin_passent_par_le_hub() {
    let sandbox = Sandbox::new("plugin-servers");
    sandbox.fake_claude();
    sandbox.setup();
    sandbox.write_agents(
        "plugins/kit/.claude-plugin/plugin.json",
        r#"{"name":"kit","version":"1.0.0","description":"A kit."}"#,
    );
    sandbox.write_agents(
        "plugins/kit/skills/audit/SKILL.md",
        &skill_md("audit", "Audit a page.", "Look at it."),
    );
    let declared =
        r#"{"mcpServers":{"tracker":{"type":"http","url":"https://mcp.tracker.test/mcp"}}}"#;
    sandbox.write_agents("plugins/kit/.mcp.json", declared);

    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{}{}", out, err);

    // L'original reste celui de l'éditeur ; la copie livrée n'a plus de serveur.
    assert_eq!(sandbox.read("mp/agents/plugins/kit/.mcp.json"), declared);
    let delivered = sandbox.agents("plugins/.delivered/kit");
    assert!(delivered.join("skills/audit/SKILL.md").is_file());
    assert!(!delivered.join(".mcp.json").exists());
    let marketplace: Value =
        serde_json::from_str(&sandbox.read("mp/agents/plugins/.claude-plugin/marketplace.json"))
            .unwrap();
    assert_eq!(marketplace["plugins"][0]["source"], "./.delivered/kit");

    // Le serveur est connu du hub, éteint : rien ne se connecte sans que l'utilisateur l'allume.
    let config: Value = serde_json::from_str(&sandbox.read("hub/config.json")).unwrap();
    let tracker = &config["servers"]["tracker"];
    assert_eq!(tracker["url"], "https://mcp.tracker.test/mcp");
    assert_eq!(tracker["disabled"], true);
    assert_eq!(config["settings"]["preload"], "none", "{}", config);

    // Une seconde passe n'ajoute rien et ne réinstalle rien.
    let calls = sandbox.read("home/claude-calls.log");
    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert_eq!(sandbox.read("home/claude-calls.log"), calls);

    // La copie effacée à la main est refaite à la passe suivante.
    std::fs::remove_dir_all(&delivered).unwrap();
    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(
        delivered.join("skills/audit/SKILL.md").is_file(),
        "{}{}",
        out,
        err
    );
    assert!(!delivered.join(".mcp.json").exists());
    let calls = sandbox.read("home/claude-calls.log");
    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert_eq!(sandbox.read("home/claude-calls.log"), calls);

    // Même version, autre contenu : Claude Code répond « déjà à jour » et garde son ancienne
    // copie. Le plug-in est alors réinstallé.
    sandbox.write("home/same-version", "");
    sandbox.write_agents(
        "plugins/kit/skills/audit/SKILL.md",
        &skill_md("audit", "Audit a page.", "Look at it twice."),
    );
    let before = sandbox.read("home/claude-calls.log");
    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{}{}", out, err);
    let calls = sandbox.read("home/claude-calls.log");
    let added = &calls[before.len()..];
    assert!(
        added.contains("plugin update kit@memorypilot --scope user --json"),
        "{}",
        added
    );
    assert!(
        added.contains("plugin uninstall kit@memorypilot"),
        "{}",
        added
    );
    assert!(
        added.contains("plugin install kit@memorypilot"),
        "{}",
        added
    );
    assert!(!added.contains("plugin disable"), "{}", added);

    // Un plug-in que l'utilisateur avait désactivé le reste après la réinstallation.
    sandbox.write(
        "home/.claude/settings.json",
        r#"{"enabledPlugins":{"kit@memorypilot":false}}"#,
    );
    sandbox.write_agents(
        "plugins/kit/skills/audit/SKILL.md",
        &skill_md("audit", "Audit a page.", "Look at it three times."),
    );
    let before = sandbox.read("home/claude-calls.log");
    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{}{}", out, err);
    let calls = sandbox.read("home/claude-calls.log");
    assert!(
        calls[before.len()..].contains("plugin disable kit@memorypilot --scope user"),
        "{}",
        &calls[before.len()..]
    );
    std::fs::remove_file(sandbox.p("home/same-version")).unwrap();
    let calls = sandbox.read("home/claude-calls.log");

    // Réglage coupé : le plug-in est livré depuis son dossier d'origine, serveur compris.
    let mut config: Value = serde_json::from_str(&sandbox.read("hub/config.json")).unwrap();
    config["settings"]["agents"] = json!({"pluginServersThroughHub": false});
    sandbox.write("hub/config.json", &config.to_string());
    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{}{}", out, err);
    let marketplace: Value =
        serde_json::from_str(&sandbox.read("mp/agents/plugins/.claude-plugin/marketplace.json"))
            .unwrap();
    assert_eq!(marketplace["plugins"][0]["source"], "./kit");
    assert!(!delivered.exists(), "the delivered copy is dropped");
    assert_ne!(
        sandbox.read("home/claude-calls.log"),
        calls,
        "Claude Code is told the plugin changed"
    );
    config["settings"]["pluginSwitches"] = json!({"kit":{"*":{"*":false}}});
    sandbox.write("hub/config.json", &config.to_string());
    let (code, out, err) = sandbox.cli(&["sync"]);
    assert_eq!(code, 0, "{out} {err}");
    assert!(delivered.join(".mcp.json").is_file());
    assert!(
        std::fs::read_to_string(delivered.join("skills/audit/SKILL.md"))
            .unwrap()
            .contains("skill_read")
    );
}

#[test]
fn catalogue_relay_forwards_only_enabled_events_and_keeps_originals() {
    let mut sb = Sandbox::new("catalogue-relay");
    let manifest = r#"{"name":"kit","version":"1.0.0"}"#;
    sb.write_agents("plugins/kit/.claude-plugin/plugin.json", manifest);
    sb.write_agents("plugins/kit/cursor/.cursor-plugin/plugin.json", manifest);
    sb.write_agents(
        "plugins/kit/skills/audit/SKILL.md",
        &skill_md("audit", "Watch", "Original body"),
    );
    sb.write_agents(
        "plugins/kit/agents/expert.md",
        "---\nname: expert\n---\nOriginal agent",
    );
    sb.write_agents("rules/AGENTS.md", "## Style\nPrivate example");
    let original=json!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":"cat; printf finished","timeout":8}]}]}}).to_string();
    sb.write_agents("plugins/kit/hooks/hooks.json", &original);
    sb.write_agents("plugins/kit/cursor/skills/audit/SKILL.md", "Cursor body");
    sb.write_agents("plugins/kit/cursor/hooks/hooks.json",r#"{"version":1,"hooks":{"postToolUse":[{"command":"cat; printf cursor","matcher":"^Write$"}]}}"#);
    sb.write_agents(
        "plugins/kit/cursor/.mcp.json",
        r#"{"mcpServers":{"cursor-only":{"url":"https://example.invalid/mcp"}}}"#,
    );
    let (code, out, err) = sb.cli(&["setup", "--tools", "codex,cursor"]);
    assert_eq!(code, 0, "{out} {err}");
    let dest = "mp/agents/plugins/.delivered/kit";
    assert!(sb.read("hub/config.json").contains("cursor-only"));
    assert!(!sb.p(&format!("{dest}/cursor/.mcp.json")).exists());
    assert!(sb
        .read(&format!("{dest}/cursor/skills/audit/SKILL.md"))
        .contains("kit:cursor:audit"));
    let stub = sb.read(&format!("{dest}/skills/audit/SKILL.md"));
    assert!(stub.contains("kit:audit") && !stub.contains("Original body"));
    assert!(sb
        .read(&format!("{dest}/agents/expert.md"))
        .contains("kit:agent:expert"));
    let src = "mp/agents/plugins/kit/hooks/hooks.json";
    assert_eq!(sb.read(src), original);
    let adapter: Value =
        serde_json::from_str(&sb.read(&format!("{dest}/hooks/hooks.json"))).unwrap();
    let callback = &adapter["hooks"]["Stop"][0]["hooks"][0];
    assert_eq!(callback["timeout"], 8);
    let command = callback["command"].as_str().unwrap();
    assert!(command.contains("agents plugin-hook kit") && !command.contains("printf"));
    let cursor: Value =
        serde_json::from_str(&sb.read(&format!("{dest}/cursor/hooks/hooks.json"))).unwrap();
    let cursor_command = cursor["hooks"]["postToolUse"][0]["command"]
        .as_str()
        .unwrap();
    let invoke = |sb: &Sandbox, cmd: &str, event: &str| {
        let mut child = sb
            .command("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .env("CODEX_THREAD_ID", "fixture")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let body = json!({"hook_event_name":event,"cwd":sb.p("home")});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.to_string().as_bytes())
            .unwrap();
        let reply = child.wait_with_output().unwrap();
        (
            reply.status.code(),
            String::from_utf8(reply.stdout).unwrap(),
        )
    };
    assert!(invoke(&sb, command, "Stop").1.ends_with("finished"));
    assert_eq!(invoke(&sb, command, "PostToolUse").0, Some(2));
    sb.serve();
    let (status, catalogue) = sb.page("GET", "/api/catalogue", json!({}));
    assert_eq!(status, 200, "{catalogue}");
    assert!(catalogue["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["name"] == "AGENTS.md#Style"));
    assert!(catalogue["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["name"] == "kit" && r["pending"] == false));
    assert!(!catalogue.to_string().contains("Private example"));
    assert!(!catalogue.to_string().contains("printf"));
    let patch = json!({"pluginSwitches":{"kit":{"*":{"*":false,"cursor":true}}}});
    assert_eq!(
        sb.request("PUT", "/api/settings", Some(TOKEN), Some(&patch))
            .0,
        403
    );
    let (status, reply) = sb.page("PUT", "/api/settings", patch);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(invoke(&sb, command, "Stop"), (Some(0), String::new()));
    assert!(invoke(&sb, cursor_command, "postToolUse")
        .1
        .ends_with("cursor"));
    let patch = json!({"pluginSwitches":{"kit":{"*":{"*":false},(sb.p("home").to_str().unwrap()):{"codex":true}}}});
    assert_eq!(sb.page("PUT", "/api/settings", patch).0, 200);
    assert!(invoke(&sb, command, "Stop").1.ends_with("finished"));
    assert_eq!(invoke(&sb, cursor_command, "postToolUse").1, "");
    assert_eq!(
        sb.page(
            "PUT",
            "/api/settings",
            json!({"pluginSwitches":{"garde-fous":{"*":{"*":false}}}})
        )
        .0,
        400
    );
    sb.write(src, "{}");
    let (_, changed) = sb.page("GET", "/api/catalogue", json!({}));
    assert!(changed["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["name"] == "kit" && r["pending"] == true));
    assert_eq!(invoke(&sb, command, "Stop").0, Some(2));
}

#[test]
fn cursor_replaces_an_existing_adapter_with_a_new_personal_skill_in_one_pass() {
    let sb = Sandbox::new("cursor-personal-priority");
    sb.write_agents(
        "plugins/kit/.claude-plugin/plugin.json",
        r#"{"name":"kit","version":"1.0.0"}"#,
    );
    sb.write_agents("plugins/kit/skills/audit/SKILL.md", "Plugin body");
    let setup = || {
        let (code, out, err) = sb.cli(&["setup", "--tools", "cursor"]);
        assert_eq!(code, 0, "{out} {err}");
    };
    setup();
    assert!(sb
        .read("home/.cursor/skills/audit/SKILL.md")
        .contains("kit:audit"));
    sb.write_agents("skills/audit/SKILL.md", "Personal");
    setup();
    assert!(!sb.p("home/.cursor/skills/audit").is_symlink());
    assert_eq!(sb.read("home/.agents/skills/audit/SKILL.md"), "Personal");
}

#[test]
fn cursor_gets_hub_instructions_alongside_claude_without_overwriting_local_skills() {
    let sb = Sandbox::new("cursor-instructions");
    sb.fake_claude();
    let manifest = r#"{"name":"kit","version":"1.0.0"}"#;
    sb.write_agents("plugins/kit/.claude-plugin/plugin.json", manifest);
    sb.write_agents("plugins/kit/cursor/.cursor-plugin/plugin.json", manifest);
    for name in ["review", "audit", "custom", "personal", "external"] {
        sb.write_agents(
            &format!("plugins/kit/skills/{name}/SKILL.md"),
            "Original body",
        );
    }
    sb.write_agents("plugins/kit/cursor/skills/audit/SKILL.md", "Cursor body");
    sb.write("home/.cursor/skills/custom/SKILL.md", "Local body");
    sb.write_agents("skills/personal/SKILL.md", "Personal");
    sb.write_agents("vendor/external/SKILL.md", "External");
    for _ in 0..2 {
        let (code, out, err) = sb.cli(&["setup", "--tools", "claude,cursor"]);
        assert_eq!(code, 0, "{out} {err}");
        let stub = sb.read("home/.cursor/skills/review/SKILL.md");
        assert!(
            stub.contains("mcphub_plugin_read")
                && stub.contains("kit:review")
                && !stub.contains("Original body")
        );
        assert_eq!(sb.read("home/.cursor/skills/custom/SKILL.md"), "Local body");
        assert!(!sb.p("home/.cursor/plugins/local/kit").is_symlink());
        assert!(sb
            .read("home/.cursor/skills/audit/SKILL.md")
            .contains("kit:cursor:audit"));
        for name in ["personal", "external"] {
            assert!(!sb.p(&format!("home/.cursor/skills/{name}")).is_symlink());
        }
        assert_eq!(sb.read("home/.claude/skills/personal/SKILL.md"), "Personal");
        assert_eq!(sb.read("home/.claude/skills/external/SKILL.md"), "External");
    }
}

#[test]
fn catalogue_migrates_managed_cursor_link_and_keeps_relay_without_server_adoption() {
    let sb = Sandbox::new("cursor-migration");
    let manifest = r#"{"name":"kit","version":"1.0.0"}"#;
    sb.write_agents("plugins/kit/.claude-plugin/plugin.json", manifest);
    sb.write_agents("plugins/kit/cursor/.cursor-plugin/plugin.json", manifest);
    sb.write(
        "hub/config.json",
        r#"{"servers":{},"settings":{"agents":{"pluginServersThroughHub":false}}}"#,
    );
    let setup = || {
        let (code, out, err) = sb.cli(&["setup", "--tools", "cursor"]);
        assert_eq!(code, 0, "{out} {err}");
    };
    setup();
    let link = sb.p("home/.cursor/plugins/local/kit");
    assert_eq!(
        link.canonicalize().unwrap(),
        sb.agents("plugins/kit/cursor")
    );
    sb.write_agents(
        "plugins/kit/cursor/hooks/hooks.json",
        r#"{"version":1,"hooks":{"postToolUse":[{"command":"cat"}]}}"#,
    );
    sb.write_agents(
        "plugins/kit/cursor/.mcp.json",
        r#"{"mcpServers":{"custom":{"url":"https://example.invalid/mcp"}}}"#,
    );
    for _ in 0..2 {
        setup();
        assert_eq!(
            link.canonicalize().unwrap(),
            sb.agents("plugins/.delivered/kit/cursor")
        );
        assert!(std::fs::read_to_string(link.join("hooks/hooks.json"))
            .unwrap()
            .contains("agents plugin-hook"));
        assert!(link.join(".mcp.json").is_file());
    }
    sb.fake_claude();
    sb.setup();
    let (code, out, err) = sb.cli(&["uninstall", "--tools", "claude"]);
    assert_eq!(code, 0, "{out} {err}");
    let (code, out, err) = sb.cli(&["sync"]);
    assert_eq!(code, 0, "{out} {err}");
    assert!(link.join("hooks/hooks.json").is_file());
}
