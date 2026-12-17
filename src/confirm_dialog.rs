//! Confirmation humaine : fenêtre McpHub (Autoriser / Refuser) ouverte par le démon.
//!
//! Sur macOS et Windows, la fenêtre McpHub (`confirm_window.rs`) flotte au-dessus de toutes les
//! autres. Si elle ne peut pas s'ouvrir, macOS retombe sur la boîte de dialogue système.
//!
//! Pourquoi : avec le jeton de confirmation, c'est l'agent qui rappelle l'outil avec le jeton ;
//! un agent mal réglé peut le faire sans avoir demandé. Ici seul un humain devant l'écran peut
//! cliquer "Autoriser". Le texte passe en argument d'osascript (`argv`), jamais interpolé dans
//! le script : pas d'injection AppleScript possible depuis les arguments d'un outil.

use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogAnswer {
    Allow,
    Deny,
    Timeout,
    /// Pas d'interface graphique ou osascript absent : repli sur le jeton.
    Unavailable,
}

fn shorten(s: &str, max: usize) -> String {
    crate::util::truncate_chars(s, max, " [...]")
}

const PREVIEW_MAX: usize = 900;

/// Chemins de toutes les clés, à toute profondeur (`options.project_id`, `rows[].id`), dans
/// l'ordre de lecture et sans doublon.
pub fn key_paths(args: &serde_json::Value) -> Vec<String> {
    fn walk(value: &serde_json::Value, prefix: &str, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    let path = if prefix.is_empty() {
                        shorten(key, 40)
                    } else {
                        format!("{}.{}", prefix, shorten(key, 40))
                    };
                    if !out.contains(&path) {
                        out.push(path.clone());
                    }
                    walk(child, &path, out);
                }
            }
            serde_json::Value::Array(items) => {
                let path = format!("{}[]", prefix);
                for item in items {
                    walk(item, &path, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(args, "", &mut out);
    out
}

/// Texte de la fenêtre. `preview` est ce qui est affiché (sans secrets, éventuellement
/// tronqué) ; les clés sont toujours listées depuis `original`, les arguments réels. Si les
/// valeurs ne tiennent pas en entier, on le dit clairement : un argument dangereux ne peut pas
/// se cacher derrière un remplissage.
pub fn build_message(
    server: &str,
    tool: &str,
    reason: &str,
    preview: &serde_json::Value,
    original: &serde_json::Value,
    origin: &str,
) -> String {
    let pretty = serde_json::to_string_pretty(preview).unwrap_or_default();
    let total = serde_json::to_string(original)
        .map(|s| s.chars().count())
        .unwrap_or_default()
        .max(pretty.chars().count());
    let already_cut = preview.get("_truncated").and_then(|v| v.as_bool()) == Some(true);
    let args_block = if already_cut || pretty.chars().count() > PREVIEW_MAX {
        format!(
            "ATTENTION : arguments trop longs pour etre affiches en entier ({} caracteres) : des valeurs sont tronquees ci-dessous.\nCles : {}\n\n{}",
            total,
            shorten(&key_paths(original).join(", "), 300),
            shorten(&pretty, PREVIEW_MAX)
        )
    } else {
        pretty
    };
    format!(
        "Autoriser cette action ?\n\nUne IA veut utiliser « {} » de {}, une seule fois. Motif : {}.\n\nServeur : {}\nOutil : {}\nDepuis : {}\n\nArguments :\n{}",
        shorten(tool, 120),
        shorten(server, 80),
        shorten(reason, 160),
        shorten(server, 80),
        shorten(tool, 120),
        shorten(origin, 80),
        args_block
    )
}

/// Titre et boutons d'une fenêtre. Des constantes du code, jamais un texte venu d'un serveur :
/// ils sont écrits dans le script AppleScript, contrairement au message (passé par `argv`).
#[derive(Debug, Clone, Copy)]
pub struct DialogLabels {
    pub title: &'static str,
    /// Titre affiché dans la fenêtre McpHub quand le message n'en apporte pas.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub heading: &'static str,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub french: bool,
    pub deny: &'static str,
    pub allow: &'static str,
}

pub const CONFIRM_LABELS: DialogLabels = DialogLabels {
    title: "McpHub : confirmation",
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    heading: "Autoriser cette action ?",
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    french: true,
    deny: "Refuser",
    allow: "Autoriser",
};

/// Bloquant : à appeler via `spawn_blocking`.
pub fn ask_blocking(message: &str, timeout_secs: u64, labels: DialogLabels) -> DialogAnswer {
    if std::env::var_os("MCPHUB_NO_DIALOG").is_some() {
        return DialogAnswer::Unavailable;
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        use crate::confirm_window::WindowAnswer;
        match ask_window(window_request(message, labels, false, timeout_secs)) {
            Some(WindowAnswer::Allow) => return DialogAnswer::Allow,
            Some(WindowAnswer::Deny) | Some(WindowAnswer::Code(_)) => return DialogAnswer::Deny,
            Some(WindowAnswer::Timeout) => return DialogAnswer::Timeout,
            None => {}
        }
    }
    if !cfg!(target_os = "macos") {
        return DialogAnswer::Unavailable;
    }
    let script = [
        "on run argv",
        "tell current application to activate",
        &format!(
            "set r to display dialog (item 1 of argv) with title \"{title}\" buttons {{\"{deny}\", \"{allow}\"}} default button \"{deny}\" cancel button \"{deny}\" giving up after {secs} with icon caution",
            title = labels.title,
            deny = labels.deny,
            allow = labels.allow,
            secs = timeout_secs.clamp(10, 600)
        ),
        "if gave up of r then return \"timeout\"",
        "return button returned of r",
        "end run",
    ];
    let mut cmd = Command::new("/usr/bin/osascript");
    for line in script {
        cmd.arg("-e").arg(line);
    }
    cmd.arg("--").arg(message);
    match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if out.status.success() {
                match stdout.as_str() {
                    "timeout" => DialogAnswer::Timeout,
                    answer if answer == labels.allow => DialogAnswer::Allow,
                    _ => DialogAnswer::Deny,
                }
            } else if stderr.contains("-128") {
                // Bouton d'annulation ou touche Échap.
                DialogAnswer::Deny
            } else {
                eprintln!("[McpHub][CONFIRM] Fenetre indisponible : {}", stderr.trim());
                DialogAnswer::Unavailable
            }
        }
        Err(e) => {
            eprintln!("[McpHub][CONFIRM] osascript introuvable : {}", e);
            DialogAnswer::Unavailable
        }
    }
}

/// Fenêtre de connexion distante : un titre à elle, et le code à recopier.
#[cfg(any(target_os = "macos", target_os = "windows"))]
const CODE_LABELS: DialogLabels = DialogLabels {
    title: "McpHub : connexion depuis Internet",
    heading: "Connexion depuis Internet",
    french: true,
    deny: "Refuser",
    allow: "Autoriser",
};

/// Découpe un message en titre, phrase et détails. Un premier paragraphe qui se termine par
/// « ? » sert de titre ; le paragraphe suivant devient la phrase ; le reste passe sous
/// « Détails », replié.
#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn split_message(message: &str, heading: &str) -> (String, String, String) {
    let paragraphs: Vec<&str> = message
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let (heading, rest) = match paragraphs.first() {
        Some(first)
            if first.ends_with('?') && !first.contains('\n') && first.chars().count() <= 90 =>
        {
            (first.to_string(), &paragraphs[1..])
        }
        _ => (heading.to_string(), &paragraphs[..]),
    };
    let summary = rest.first().map(|p| p.to_string()).unwrap_or_default();
    let details = rest
        .iter()
        .skip(1)
        .copied()
        .collect::<Vec<_>>()
        .join("\n\n");
    (heading, summary, details)
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn window_request(
    message: &str,
    labels: DialogLabels,
    code: bool,
    timeout_secs: u64,
) -> crate::confirm_window::WindowRequest {
    let (heading, mut summary, details) = split_message(message, labels.heading);
    if code {
        summary.push_str("\nTapez le code affiché sur la page de connexion pour autoriser.");
    }
    crate::confirm_window::WindowRequest {
        heading,
        summary,
        details,
        french: labels.french,
        deny: labels.deny.to_string(),
        allow: labels.allow.to_string(),
        code,
        timeout_secs: timeout_secs.clamp(10, 900),
    }
}

/// Ouvre la fenêtre McpHub dans un processus enfant et attend sa réponse. `None` : aucune
/// fenêtre n'a pu s'afficher, l'appelant passe au repli.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn ask_window(
    request: crate::confirm_window::WindowRequest,
) -> Option<crate::confirm_window::WindowAnswer> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().ok()?;
    let mut cmd = Command::new(exe);
    cmd.arg("_confirm_window")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // Pas de console noire derrière la fenêtre.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "[McpHub][CONFIRM] Fenetre McpHub impossible a lancer : {}",
                error
            );
            return None;
        }
    };
    let payload = serde_json::to_vec(&request).ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(&payload).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }
    // Lecture en parallèle : un journal bavard sur stderr ne doit pas bloquer l'enfant.
    let mut stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let out = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let err = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.take(64 * 1024).read_to_string(&mut text);
        text
    });
    // La fenêtre se ferme seule à son délai ; ce garde-fou couvre un enfant bloqué.
    let deadline = Instant::now() + Duration::from_secs(request.timeout_secs + 15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(150)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let text = out.join().unwrap_or_default();
    let log = err.join().unwrap_or_default();
    match status {
        None => Some(crate::confirm_window::WindowAnswer::Timeout),
        Some(status) if status.success() => {
            let answer = text
                .lines()
                .find_map(crate::confirm_window::WindowAnswer::parse);
            if answer.is_none() {
                eprintln!(
                    "[McpHub][CONFIRM] Fenetre McpHub sans reponse lisible : {}",
                    log.trim()
                );
            }
            answer
        }
        Some(_) => {
            eprintln!(
                "[McpHub][CONFIRM] Fenetre McpHub indisponible : {}",
                log.trim()
            );
            None
        }
    }
}

/// Une seule fenêtre à la fois : les demandes simultanées attendent leur tour.
pub async fn ask(message: String, timeout_secs: u64) -> DialogAnswer {
    ask_with(message, timeout_secs, CONFIRM_LABELS).await
}

/// Comme `ask`, avec un autre titre et d'autres boutons.
pub async fn ask_with(message: String, timeout_secs: u64, labels: DialogLabels) -> DialogAnswer {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    // File d'attente bornée : au-delà du délai, la demande est abandonnée (refus).
    let Ok(_guard) =
        tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), LOCK.lock()).await
    else {
        return DialogAnswer::Timeout;
    };
    tokio::task::spawn_blocking(move || ask_blocking(&message, timeout_secs, labels))
        .await
        .unwrap_or(DialogAnswer::Unavailable)
}

/// Réponse d'une fenêtre qui demande de taper un code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeAnswer {
    Entered(String),
    Deny,
    Timeout,
    Unavailable,
}

/// Fenêtre de connexion distante : titre distinct des confirmations d'actions, et un code à
/// recopier depuis la page de connexion. Un clic réflexe ne suffit donc pas à autoriser.
pub fn ask_code_blocking(message: &str, timeout_secs: u64) -> CodeAnswer {
    if std::env::var_os("MCPHUB_NO_DIALOG").is_some() {
        return CodeAnswer::Unavailable;
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        use crate::confirm_window::WindowAnswer;
        match ask_window(window_request(message, CODE_LABELS, true, timeout_secs)) {
            Some(WindowAnswer::Code(code)) => return CodeAnswer::Entered(code),
            Some(WindowAnswer::Allow) | Some(WindowAnswer::Deny) => return CodeAnswer::Deny,
            Some(WindowAnswer::Timeout) => return CodeAnswer::Timeout,
            None => {}
        }
    }
    if !cfg!(target_os = "macos") {
        return CodeAnswer::Unavailable;
    }
    let script = [
        "on run argv",
        "tell current application to activate",
        &format!(
            "set r to display dialog (item 1 of argv) default answer \"\" with title \"McpHub : connexion depuis Internet\" buttons {{\"Refuser\", \"Autoriser\"}} default button \"Autoriser\" cancel button \"Refuser\" giving up after {} with icon stop",
            timeout_secs.clamp(10, 600)
        ),
        "if gave up of r then return \"timeout\"",
        "return \"code:\" & (text returned of r)",
        "end run",
    ];
    let mut cmd = Command::new("/usr/bin/osascript");
    for line in script {
        cmd.arg("-e").arg(line);
    }
    cmd.arg("--").arg(message);
    match cmd.output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            match stdout.strip_prefix("code:") {
                Some(code) => CodeAnswer::Entered(code.trim().to_string()),
                None if stdout == "timeout" => CodeAnswer::Timeout,
                None => CodeAnswer::Deny,
            }
        }
        Ok(out) if String::from_utf8_lossy(&out.stderr).contains("-128") => CodeAnswer::Deny,
        Ok(out) => {
            eprintln!(
                "[McpHub][CONFIRM] Fenetre indisponible : {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            CodeAnswer::Unavailable
        }
        Err(e) => {
            eprintln!("[McpHub][CONFIRM] osascript introuvable : {}", e);
            CodeAnswer::Unavailable
        }
    }
}

/// Une fenêtre de connexion distante à la fois, dans une file séparée de celle des
/// confirmations d'actions : une rafale de demandes venues d'Internet ne retarde jamais une
/// confirmation locale.
pub async fn ask_code(message: String, timeout_secs: u64) -> CodeAnswer {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_guard) =
        tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), LOCK.lock()).await
    else {
        return CodeAnswer::Timeout;
    };
    tokio::task::spawn_blocking(move || ask_code_blocking(&message, timeout_secs))
        .await
        .unwrap_or(CodeAnswer::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_borne_et_lisible() {
        let args = serde_json::json!({"aaa": "x".repeat(5000), "drop": "production"});
        let m = build_message(
            "supabase",
            "delete_branch",
            "nom destructeur",
            &args,
            &args,
            "Cursor",
        );
        assert!(m.contains("supabase") && m.contains("delete_branch"));
        assert!(m.len() < 2200);
        assert!(m.contains("ATTENTION"));
        assert!(m.contains("aaa, drop"), "toutes les cles visibles");
        let id = serde_json::json!({"id": 1});
        let short = build_message("s", "t", "r", &id, &id, "o");
        assert!(!short.contains("ATTENTION"));
    }

    #[test]
    fn la_fenetre_montre_un_titre_une_phrase_et_replie_le_reste() {
        let id = serde_json::json!({"item_id": "abc"});
        let m = build_message(
            "localvault",
            "get_item",
            "revele un mot de passe",
            &id,
            &id,
            "Claude",
        );
        let (heading, summary, details) = split_message(&m, "Autoriser cette action ?");
        assert_eq!(heading, "Autoriser cette action ?");
        assert!(
            summary.contains("« get_item » de localvault"),
            "{}",
            summary
        );
        assert!(details.contains("item_id"), "{}", details);
        assert!(!summary.contains("item_id"));

        let (heading, summary, details) = split_message(
            "Un service veut se connecter.\n\nClient : x",
            "Connexion depuis Internet",
        );
        assert_eq!(heading, "Connexion depuis Internet");
        assert_eq!(summary, "Un service veut se connecter.");
        assert_eq!(details, "Client : x");
    }

    #[test]
    fn cles_reelles_meme_quand_l_apercu_est_tronque() {
        let args = serde_json::json!({
            "query": "x".repeat(5000),
            "options": {"project_id": "prod", "rows": [{"id": 1}, {"id": 2, "drop": true}]}
        });
        let preview = crate::audit::safe_arguments(&args);
        assert_eq!(preview["_truncated"], true, "apercu tronque par l'audit");
        let m = build_message("s", "t", "r", &preview, &args, "o");
        assert!(
            m.contains("options, options.project_id, options.rows, options.rows[].id, options.rows[].drop, query"),
            "{}",
            m
        );
        assert!(!m.contains("Cles : _truncated"), "{}", m);
        assert!(m.contains("des valeurs sont tronquees"), "{}", m);
    }
}
