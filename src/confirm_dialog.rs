//! Confirmation humaine : fenêtre macOS native (Autoriser / Refuser) ouverte par le démon.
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
        "Une IA veut executer une action sensible.\n\nServeur : {}\nOutil : {}\nMotif : {}\nDepuis : {}\n\nArguments :\n{}\n\nAutoriser cette action une seule fois ?",
        shorten(server, 80),
        shorten(tool, 120),
        shorten(reason, 160),
        shorten(origin, 80),
        args_block
    )
}

/// Titre et boutons d'une fenêtre. Des constantes du code, jamais un texte venu d'un serveur :
/// ils sont écrits dans le script AppleScript, contrairement au message (passé par `argv`).
#[derive(Debug, Clone, Copy)]
pub struct DialogLabels {
    pub title: &'static str,
    pub deny: &'static str,
    pub allow: &'static str,
}

pub const CONFIRM_LABELS: DialogLabels = DialogLabels {
    title: "McpHub : confirmation",
    deny: "Refuser",
    allow: "Autoriser",
};

/// Bloquant : à appeler via `spawn_blocking`.
pub fn ask_blocking(message: &str, timeout_secs: u64, labels: DialogLabels) -> DialogAnswer {
    if !cfg!(target_os = "macos") || std::env::var_os("MCPHUB_NO_DIALOG").is_some() {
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
    if !cfg!(target_os = "macos") || std::env::var_os("MCPHUB_NO_DIALOG").is_some() {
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
