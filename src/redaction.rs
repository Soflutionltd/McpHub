use serde_json::{Map, Value};

const SENSITIVE_KEYWORDS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "apikey",
    "apikey",
    "auth",
    "authorization",
    "bearer",
    "cookie",
    "session",
    "license",
    "webhook",
    "clientsecret",
    "private",
    "credential",
];

/// Mots entiers seulement (GITHUB_PAT, SENTRY_DSN), pour ne pas toucher PATH ou PATTERN.
const SENSITIVE_WORDS: &[&str] = &["pat", "dsn", "handle", "notebook"];

const SENSITIVE_PREFIXES: &[&str] = &[
    "sk_",
    "rk_",
    "pk_",
    "ghp_",
    "gho_",
    "ghu_",
    "github_pat_",
    "sg.",
    "xoxb-",
    "xoxp-",
    "eyj",
    "aiza",
];

pub fn redact_command_preview(command: &str, args: &[String]) -> String {
    let mut preview_parts = Vec::with_capacity(args.len() + 1);
    preview_parts.push(command.to_string());

    let mut index = 0;
    while index < args.len() {
        let argument = args[index].as_str();

        if let Some((key, value)) = argument.split_once('=') {
            if is_sensitive_key(key) || looks_like_secret_value(value) {
                preview_parts.push(format!("{key}={}", redact_value(value)));
            } else {
                preview_parts.push(mask_url_password(argument));
            }
            index += 1;
            continue;
        }

        if is_sensitive_flag(argument) {
            preview_parts.push(argument.to_string());
            if let Some(next_argument) = args.get(index + 1) {
                preview_parts.push(redact_value(next_argument));
                index += 2;
                continue;
            }
            index += 1;
            continue;
        }

        if looks_like_secret_value(argument) {
            preview_parts.push(redact_value(argument));
        } else {
            preview_parts.push(mask_url_password(argument));
        }

        index += 1;
    }

    preview_parts.join(" ")
}

pub fn redact_text(text: &str) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return text.to_string();
    }

    let mut redacted = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];

        if token.eq_ignore_ascii_case("bearer") {
            redacted.push(token.to_string());
            if let Some(next_token) = tokens.get(index + 1) {
                redacted.push(redact_value(next_token));
                index += 2;
                continue;
            }
            index += 1;
            continue;
        }

        if let Some((key, value)) = token.split_once('=') {
            if is_sensitive_key(key) || looks_like_secret_value(value) {
                redacted.push(format!("{key}={}", redact_value(value)));
            } else {
                redacted.push(mask_url_password(token));
            }
            index += 1;
            continue;
        }

        if looks_like_secret_value(token) {
            redacted.push(redact_value(token));
        } else {
            redacted.push(mask_url_password(token));
        }

        index += 1;
    }

    redacted.join(" ")
}

pub fn redact_json_value(value: &Value) -> Value {
    redact_json_value_with_parent(None, value)
}

fn redact_json_value_with_parent(parent_key: Option<&str>, value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut redacted = Map::with_capacity(object.len());
            for (key, value) in object {
                if is_sensitive_key(key) {
                    redacted.insert(key.clone(), Value::String(redact_value_from_json(value)));
                } else {
                    redacted.insert(key.clone(), redact_json_value_with_parent(Some(key), value));
                }
            }
            Value::Object(redacted)
        }
        Value::Array(array) => {
            if parent_key == Some("args") {
                // Le contexte compte : la valeur qui suit un flag sensible ("--token", "abc")
                // et celle d'un "--password=..." sont masquées quelle que soit leur forme.
                let mut after_sensitive_flag = false;
                Value::Array(
                    array
                        .iter()
                        .map(|item| match item {
                            Value::String(argument) => {
                                let follows_flag = std::mem::take(&mut after_sensitive_flag);
                                if follows_flag {
                                    return Value::String(redact_value(argument));
                                }
                                if let Some((key, value)) = argument.split_once('=') {
                                    if key.starts_with('-') && is_sensitive_flag(key) {
                                        return Value::String(format!(
                                            "{key}={}",
                                            redact_value(value)
                                        ));
                                    }
                                }
                                after_sensitive_flag =
                                    argument.starts_with('-') && is_sensitive_flag(argument);
                                Value::String(redact_text(argument))
                            }
                            other => {
                                after_sensitive_flag = false;
                                redact_json_value(other)
                            }
                        })
                        .collect(),
                )
            } else {
                Value::Array(
                    array
                        .iter()
                        .map(|item| redact_json_value_with_parent(parent_key, item))
                        .collect(),
                )
            }
        }
        Value::String(string_value) => {
            if parent_key.map(is_sensitive_key).unwrap_or(false)
                || (parent_key == Some("args") && looks_like_secret_value(string_value))
            {
                Value::String(redact_value(string_value))
            } else {
                Value::String(mask_url_password(string_value))
            }
        }
        other => other.clone(),
    }
}

fn redact_value_from_json(value: &Value) -> String {
    match value {
        Value::String(string_value) => redact_value(string_value),
        Value::Null => "[REDACTED]".to_string(),
        other => format!("[REDACTED:{}]", other.to_string().len()),
    }
}

fn redact_value(value: &str) -> String {
    if value.is_empty() {
        return "[REDACTED]".to_string();
    }

    format!("[REDACTED:{}]", value.len())
}

pub(crate) fn is_sensitive_flag(flag: &str) -> bool {
    let trimmed = flag.trim_start_matches('-');
    is_sensitive_key(trimmed)
}

pub(crate) fn is_sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|char| char.is_ascii_alphanumeric())
        .flat_map(|char| char.to_lowercase())
        .collect();

    if normalized.is_empty() {
        return false;
    }

    if SENSITIVE_KEYWORDS
        .iter()
        .any(|keyword| normalized.contains(keyword))
    {
        return true;
    }

    if key
        .split(|char: char| !char.is_ascii_alphanumeric())
        .any(|word| SENSITIVE_WORDS.contains(&word.to_ascii_lowercase().as_str()))
    {
        return true;
    }

    // Nom de variable en majuscules : KEY, STRIPE_KEY, SERVICE_ROLE_KEY (ni KEYBOARD, ni MONKEY,
    // ni une clé de tri "key" en minuscules).
    let name = key.trim_start_matches('-');
    name.chars()
        .all(|char| char.is_ascii_uppercase() || char.is_ascii_digit() || char == '_')
        && (name == "KEY" || name.ends_with("_KEY"))
}

/// Masque le mot de passe des URL `schéma://utilisateur:mot_de_passe@hôte` du texte.
fn mask_url_password(text: &str) -> String {
    if !text.contains("://") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find("://") {
        let authority_start = position + 3;
        out.push_str(&rest[..authority_start]);
        let after = &rest[authority_start..];
        let authority_end = after
            .find(|char: char| matches!(char, '/' | '?' | '#') || char.is_whitespace())
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        match authority
            .rfind('@')
            .and_then(|at| authority[..at].find(':').map(|colon| (colon, at)))
        {
            Some((colon, at)) => {
                out.push_str(&authority[..=colon]);
                out.push_str("[REDACTED]");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn looks_like_secret_value(value: &str) -> bool {
    let trimmed = value.trim_matches(|char: char| {
        matches!(
            char,
            '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']' | '{' | '}'
        )
    });
    let lower = trimmed.to_lowercase();

    if trimmed.starts_with("Bearer ") {
        return true;
    }

    if SENSITIVE_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }

    if trimmed.contains('/')
        || trimmed.contains("://")
        || trimmed.starts_with('@')
        || lower.ends_with("@latest")
        || lower.ends_with(".js")
        || lower.ends_with(".json")
    {
        return false;
    }

    trimmed.len() >= 24
        && !trimmed.contains(' ')
        && trimmed.chars().any(|char| char.is_ascii_digit())
        && trimmed.chars().any(|char| char.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_redact_command_preview_masks_sensitive_assignments() {
        let preview = redact_command_preview(
            "npx",
            &[
                "-y".to_string(),
                "@stripe/mcp".to_string(),
                "--api-key=sk_live_1234567890".to_string(),
            ],
        );

        assert!(preview.contains("--api-key=[REDACTED:"));
        assert!(!preview.contains("sk_live_1234567890"));
    }

    #[test]
    fn test_redact_text_masks_bearer_tokens() {
        let redacted = redact_text("Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
        assert!(redacted.contains("Bearer [REDACTED:36]"));
        assert!(!redacted.contains("eyJhbGci"));
    }

    #[test]
    fn test_redact_json_value_masks_args_after_sensitive_flag() {
        let redacted = redact_json_value(&json!({
            "args": ["-y", "pkg", "--token", "abc", "--password=hunter2", "--verbose", "keep"]
        }));
        let args: Vec<&str> = redacted["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            args,
            vec![
                "-y",
                "pkg",
                "--token",
                "[REDACTED:3]",
                "--password=[REDACTED:7]",
                "--verbose",
                "keep"
            ]
        );
    }

    #[test]
    fn test_redact_json_value_masks_env_values() {
        let redacted = redact_json_value(&json!({
            "servers": {
                "stripe": {
                    "args": ["--api-key=sk_live_secret"],
                    "env": {
                        "STRIPE_SECRET_KEY": "sk_live_secret"
                    }
                }
            }
        }));

        assert_eq!(
            redacted["servers"]["stripe"]["env"]["STRIPE_SECRET_KEY"],
            json!("[REDACTED:14]")
        );
        assert_eq!(
            redacted["servers"]["stripe"]["args"][0],
            json!("--api-key=[REDACTED:14]")
        );
    }

    #[test]
    fn test_sensitive_names_and_false_positives() {
        for name in [
            "SERVICE_ROLE_KEY",
            "STRIPE_KEY",
            "KEY",
            "--KEY",
            "PRIVATE_KEY",
            "privateKey",
            "GOOGLE_CREDENTIALS",
            "SENTRY_DSN",
            "dsn",
            "GITHUB_PAT",
            "--pat",
        ] {
            assert!(is_sensitive_key(name), "{name}");
        }
        for name in [
            "KEYBOARD",
            "MONKEY",
            "KEYBOARD_LAYOUT",
            "PATH",
            "PATTERN",
            "key",
            "sort_key",
            "region",
        ] {
            assert!(!is_sensitive_key(name), "{name}");
        }
        let redacted = redact_json_value(&json!({"env": {"STRIPE_KEY": "abc", "KEYBOARD": "fr"}}));
        assert_eq!(redacted["env"]["STRIPE_KEY"], json!("[REDACTED:3]"));
        assert_eq!(redacted["env"]["KEYBOARD"], json!("fr"));
    }

    #[test]
    fn test_url_passwords_are_masked() {
        assert_eq!(
            redact_text("DATABASE_URL=postgres://user:hunter2@db.local:5432/app"),
            "DATABASE_URL=postgres://user:[REDACTED]@db.local:5432/app"
        );
        assert_eq!(
            redact_text("connect postgres://u:p%40ss@h/db?x=1 then https://example.com/a"),
            "connect postgres://u:[REDACTED]@h/db?x=1 then https://example.com/a"
        );
        let redacted = redact_json_value(&json!({
            "url": "https://admin:s3cret@mcp.example.com/sse",
            "args": ["--db", "mysql://root:pw@localhost/x"]
        }));
        assert_eq!(
            redacted["url"],
            json!("https://admin:[REDACTED]@mcp.example.com/sse")
        );
        assert_eq!(
            redacted["args"][1],
            json!("mysql://root:[REDACTED]@localhost/x")
        );
        // Sans mot de passe, rien ne change.
        assert_eq!(
            mask_url_password("ssh://git@github.com/a/b"),
            "ssh://git@github.com/a/b"
        );
        let preview = redact_command_preview("psql", &["postgres://u:pw@h/db".to_string()]);
        assert_eq!(preview, "psql postgres://u:[REDACTED]@h/db");
    }

    #[test]
    fn test_redaction_keeps_paths_and_package_names_visible() {
        let preview = redact_command_preview(
            "/Users/me/.nvm/bin/npx",
            &[
                "-y".to_string(),
                "@upstash/context7-mcp@latest".to_string(),
                "/Users/me/server/index.js".to_string(),
            ],
        );

        assert!(preview.contains("@upstash/context7-mcp@latest"));
        assert!(preview.contains("/Users/me/server/index.js"));

        let redacted = redact_json_value(&json!({
            "command": "/Users/me/.nvm/bin/npx",
            "args": ["-y", "@upstash/context7-mcp@latest"]
        }));

        assert_eq!(redacted["command"], json!("/Users/me/.nvm/bin/npx"));
        assert_eq!(redacted["args"][1], json!("@upstash/context7-mcp@latest"));
    }
}
