//! `McpHub vault` en ligne de commande : un échec se voit au code de sortie. Un serveur isolé qui
//! appelle la CLI (sans accès au dossier de McpHub) le prenait sinon pour un succès.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

fn vault(hub: &Path, args: &[&str], input: Option<&str>) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_McpHub"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", hub.parent().unwrap())
        .env("MCPHUB_HOME", hub)
        .env("MCPHUB_VAULT_BACKEND", "file")
        .arg("vault")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.unwrap_or("").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[test]
fn echecs_du_coffre_au_code_de_sortie() {
    let root = std::env::temp_dir().join(format!("mcphub-vault-cli-{}", std::process::id()));
    let hub = root.join(".McpHub");
    std::fs::create_dir_all(&hub).unwrap();

    let (ok, out) = vault(&hub, &["set", "FIRST_TOKEN"], Some("one\n"));
    assert!(ok, "{}", out);
    let (ok, out) = vault(&hub, &["list"], None);
    assert!(ok && out.contains("FIRST_TOKEN"), "{}", out);

    // Coffre illisible : ni « coffre vide » ni succès.
    let env = hub.join("secrets.env");
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (ok, out) = vault(&hub, &["list"], None);
    assert!(!ok && out.contains("Lecture impossible"), "{}", out);
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Écriture impossible : code de sortie non nul, et la valeur n'est jamais affichée.
    std::fs::set_permissions(&hub, std::fs::Permissions::from_mode(0o500)).unwrap();
    let (ok, out) = vault(&hub, &["set", "SECOND_TOKEN"], Some("two-secret\n"));
    std::fs::set_permissions(&hub, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!ok, "{}", out);
    assert!(!out.contains("two-secret"), "{}", out);

    // Nom invalide, secret absent.
    assert!(!vault(&hub, &["set", "BAD-NAME"], Some("x\n")).0);
    assert!(!vault(&hub, &["get", "MISSING_TOKEN"], None).0);

    std::fs::remove_dir_all(&root).unwrap();
}
