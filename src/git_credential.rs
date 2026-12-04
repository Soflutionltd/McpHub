//! `McpHub git-credential` : donne à git le jeton GitHub du tenant dont le dossier contient le
//! dépôt courant. Sans lui, un dépôt de client reste lié au compte GitHub du trousseau de la
//! machine : le push répond « Repository not found » alors que le jeton du client est rangé
//! dans son coffre.
//!
//! Posé par dépôt (`McpHub git-credential install`, config git locale), jamais en global : il
//! ne répond que depuis un dossier de tenant, pour github.com, à git (pas à un terminal).

use std::io::{IsTerminal, Read};
use std::path::Path;
use std::process::Command;

use crate::vault::Scope;

/// Le secret du coffre d'un tenant que git reçoit.
pub const TOKEN_NAME: &str = "GITHUB_PERSONAL_ACCESS_TOKEN";
const HOST: &str = "github.com";
const HELPER_KEY: &str = "credential.https://github.com.helper";

/// Vrai quand la demande de git (`clé=valeur` par ligne) porte sur https://github.com.
fn asks_for_github(request: &str) -> bool {
    let value = |key: &str| {
        request
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
    };
    value("protocol") == Some("https") && value("host") == Some(HOST)
}

/// La réponse du protocole des credential helpers de git pour ce jeton.
fn answer(token: &str) -> String {
    format!("username=x-access-token\npassword={}\n", token)
}

/// Le tenant dont un dossier contient `dir`.
fn tenant_of(dir: &Path) -> Result<Option<String>, String> {
    let tenants = crate::tenant::load_from(&crate::tenant::projects_path())?;
    Ok(tenants.for_dir(dir).map(|def| def.id.clone()))
}

fn get() -> Result<(), String> {
    if std::io::stdout().is_terminal() {
        return Err(
            "git-credential get answers git only: its output is never shown in a terminal".into(),
        );
    }
    let mut request = String::new();
    std::io::stdin()
        .read_to_string(&mut request)
        .map_err(|e| format!("cannot read git's request: {}", e))?;
    if !asks_for_github(&request) {
        return Ok(());
    }
    let dir = std::env::current_dir().map_err(|e| format!("no current folder: {}", e))?;
    let Some(tenant) = tenant_of(&dir)? else {
        return Ok(());
    };
    if let Some(token) = crate::vault::get_in(&Scope::Tenant(tenant), TOKEN_NAME)? {
        print!("{}", answer(&token));
    }
    Ok(())
}

fn git_config(args: &[&str]) -> Result<(), String> {
    let status = Command::new("git")
        .arg("config")
        .arg("--local")
        .args(args)
        .status()
        .map_err(|e| format!("cannot run git: {}", e))?;
    if status.success() {
        Ok(())
    } else {
        Err("git config failed: run this inside the repository".into())
    }
}

fn install() -> Result<(), String> {
    let dir = std::env::current_dir().map_err(|e| format!("no current folder: {}", e))?;
    let tenant = tenant_of(&dir)?.ok_or_else(|| {
        format!(
            "{} is in no tenant folder (projects.json): nothing installed",
            dir.display()
        )
    })?;
    let stored = crate::vault::list_names_in(&Scope::Tenant(tenant.clone()));
    if !stored.iter().any(|name| name == TOKEN_NAME) {
        return Err(format!(
            "tenant {} stores no {}: add it with McpHub vault set --tenant {} {}",
            tenant, TOKEN_NAME, tenant, TOKEN_NAME
        ));
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot find McpHub: {}", e))?;
    // Entre apostrophes pour le shell de git, une apostrophe du chemin échappée.
    let helper = format!(
        "!'{}' git-credential",
        exe.display().to_string().replace('\'', "'\\''")
    );
    // Une valeur vide d'abord : git oublie les helpers hérités (trousseau de la machine) pour
    // github.com dans ce dépôt, puis n'interroge que celui-ci.
    git_config(&["--replace-all", HELPER_KEY, ""])?;
    git_config(&["--add", HELPER_KEY, &helper])?;
    println!(
        "git in this repository now uses the GitHub token of tenant {} (read from its vault at each call).",
        tenant
    );
    Ok(())
}

pub fn run_cli(args: &[String]) -> i32 {
    let result = match args.first().map(String::as_str) {
        Some("get") => get(),
        // git annonce ce qu'il a utilisé ou refusé : rien à ranger, le coffre fait foi.
        Some("store") | Some("erase") => Ok(()),
        Some("install") => install(),
        _ => Err("Usage: McpHub git-credential install   (inside a client repository)".into()),
    };
    match result {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{}", message);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ne_repond_que_pour_github_en_https() {
        assert!(asks_for_github("protocol=https\nhost=github.com\n"));
        assert!(asks_for_github(
            "capability[]=authtype\nprotocol=https\nhost=github.com\npath=acme/site.git\n"
        ));
        assert!(!asks_for_github("protocol=https\nhost=gitlab.com\n"));
        assert!(!asks_for_github("protocol=http\nhost=github.com\n"));
        assert!(!asks_for_github(
            "protocol=https\nhost=github.com.evil.test\n"
        ));
        assert!(!asks_for_github(""));
    }

    #[test]
    fn la_reponse_suit_le_protocole_de_git() {
        assert_eq!(answer("abc"), "username=x-access-token\npassword=abc\n");
    }
}
