//! Serveur HTTP local, de bout en bout : le vrai binaire (`McpHub serve`) sur une instance
//! nommée, avec son propre port et un dossier temporaire. Jamais ~/.McpHub ni le Trousseau.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "mcphub_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Serve {
    child: Child,
    root: PathBuf,
    port: u16,
}

impl Serve {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("mcphub-http-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hub = root.join("hub");
        std::fs::create_dir_all(&hub).unwrap();
        std::fs::write(hub.join("auth-token"), TOKEN).unwrap();
        std::fs::write(
            hub.join("config.json"),
            r#"{"servers":{},"settings":{"preload":"none"}}"#,
        )
        .unwrap();
        // Un port libre au moment du choix peut être repris aussitôt comme port source d'une
        // connexion d'un autre test : le serveur ne peut alors pas l'ouvrir, et une connexion vers
        // ce port peut se connecter à elle-même. On attend donc une vraie réponse HTTP, et on
        // relance sur un autre port si le serveur s'est arrêté.
        for _ in 0..5 {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut child = spawn_serve(&root, &hub, port);
            if answers_http(&mut child, port) {
                return Self { child, root, port };
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("McpHub serve did not start on any of 5 ports");
    }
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

fn spawn_serve(root: &std::path::Path, hub: &std::path::Path, port: u16) -> Child {
    Command::new(env!("CARGO_BIN_EXE_McpHub"))
        .arg("serve")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("user-home"))
        .env("MCPHUB_INSTANCE", "http-test")
        .env("MCPHUB_PORT", port.to_string())
        .env("MCPHUB_HOME", hub)
        .env("MCPHUB_VAULT_BACKEND", "file")
        .env("MCPHUB_PROJECTS", hub.join("projects.json"))
        .env("MCPHUB_AUTO_UPDATE", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if std::env::var("MCPHUB_TEST_STDERR").is_ok() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .expect("McpHub serve")
}

impl Serve {
    /// Envoie la requête en plusieurs morceaux (pause entre chacun), renvoie la réponse brute.
    fn send(&self, parts: &[&[u8]]) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                std::thread::sleep(Duration::from_millis(150));
            }
            stream.write_all(part).unwrap();
            stream.flush().unwrap();
        }
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    fn post_mcp(&self, authorization: &str, body: &str) -> String {
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            self.port,
            authorization,
            body.len(),
            body
        );
        self.send(&[request.as_bytes()])
    }

    /// Secret de session du tableau de bord, par le lien à usage unique (comme `McpHub dashboard`).
    fn session_secret(&self) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            self.root.join("hub").join("dashboard-login"),
            format!("nonce-test {}", now),
        )
        .unwrap();
        let page = self.send(&[format!(
            "GET /login?nonce=nonce-test HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
            self.port
        )
        .as_bytes()]);
        let start = page.find("'dash_").expect(&page) + 1;
        let end = start + page[start..].find('\'').unwrap();
        page[start..end].to_string()
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn status(response: &str) -> &str {
    response.lines().next().unwrap_or_default()
}

const PING: &str = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

#[test]
fn jeton_bearer_lu_comme_pour_l_api() {
    let serve = Serve::start("bearer");
    let ok = serve.post_mcp(&format!("Bearer {}", TOKEN), PING);
    assert!(status(&ok).contains(" 200 "), "{}", ok);
    // Schéma en minuscules ou espaces en trop : le même jeton, accepté comme sur /api.
    for auth in [format!("bearer {}", TOKEN), format!("Bearer  {} ", TOKEN)] {
        let resp = serve.post_mcp(&auth, PING);
        assert!(status(&resp).contains(" 200 "), "{:?}: {}", auth, resp);
    }
    let wrong = serve.post_mcp("Bearer mcphub_wrong", PING);
    assert!(status(&wrong).contains(" 401 "), "{}", wrong);
    let missing = serve.post_mcp("", PING);
    assert!(status(&missing).contains(" 401 "), "{}", missing);
}

#[test]
fn en_tetes_recus_en_plusieurs_morceaux_et_corps_invalide() {
    let serve = Serve::start("chunks");
    // Les en-têtes arrivent en deux paquets : la requête est lue en entier.
    let head = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\n",
        serve.port, TOKEN
    );
    let tail = format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        PING.len(),
        PING
    );
    let resp = serve.send(&[head.as_bytes(), tail.as_bytes()]);
    assert!(status(&resp).contains(" 200 "), "{}", resp);
    assert!(resp.contains("\"id\":1"), "{}", resp);

    // Un corps qui n'est pas de l'UTF-8 : 400, sans être réécrit.
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Length: 4\r\n\r\n",
        serve.port, TOKEN
    )
    .into_bytes();
    request.extend_from_slice(&[b'{', 0xff, 0xfe, b'}']);
    let resp = serve.send(&[&request]);
    assert!(status(&resp).contains(" 400 "), "{}", resp);

    // En-têtes sans fin : refusés au-delà du plafond, sans attendre.
    let mut flood = format!(
        "GET /api/tenants HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n",
        serve.port
    );
    while flood.len() < 70 * 1024 {
        flood.push_str("X-Filler: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n");
    }
    let resp = serve.send(&[flood.as_bytes()]);
    assert!(status(&resp).contains(" 431 "), "{}", resp);
}

#[test]
fn secret_de_session_en_parametre_reserve_au_flux_de_journal() {
    let serve = Serve::start("session");
    let secret = serve.session_secret();
    let get = |path: &str, auth: Option<&str>| {
        let auth = auth
            .map(|a| format!("Authorization: Bearer {}\r\n", a))
            .unwrap_or_default();
        serve.send(&[format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}\r\n",
            path, serve.port, auth
        )
        .as_bytes()])
    };
    // En-tête : le secret ouvre toute l'API.
    let resp = get("/api/tenants", Some(&secret));
    assert!(status(&resp).contains(" 200 "), "{}", resp);
    // En paramètre d'URL : seulement le flux du journal (EventSource n'envoie pas d'en-tête).
    let resp = get(&format!("/api/tenants?session={}", secret), None);
    assert!(status(&resp).contains(" 401 "), "{}", resp);
    let resp = get(&format!("/api/logs-stream?session={}", secret), None);
    assert!(status(&resp).contains(" 200 "), "{}", resp);
}
