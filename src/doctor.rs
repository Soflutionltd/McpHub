use crate::config::Dedicated;
use crate::redaction::redact_command_preview;
use serde::Serialize;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;

fn mcphub_dir() -> PathBuf {
    crate::instance::hub_dir()
}

#[derive(Serialize)]
struct Check {
    name: &'static str,
    /// ok, warn ou error.
    status: &'static str,
    detail: String,
}

#[derive(Serialize)]
struct ServerCheck {
    name: String,
    kind: &'static str,
    status: &'static str,
    detail: String,
}

#[derive(Serialize)]
struct Report {
    version: &'static str,
    checks: Vec<Check>,
    servers: Vec<ServerCheck>,
    disk_bytes: u64,
}

/// `McpHub doctor [--json]` : code de sortie 1 si un contrôle est en erreur.
pub fn run(json: bool) {
    let report = collect();
    let failed = report.checks.iter().any(|c| c.status == "error")
        || report.servers.iter().any(|s| s.status == "error");
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        print_report(&report);
    }
    if failed {
        std::process::exit(1);
    }
}

fn collect() -> Report {
    let mut checks = Vec::new();
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("McpHub"));
    checks.push(Check {
        name: "binary",
        status: "ok",
        detail: exe.display().to_string(),
    });

    let config_path = crate::config::dedicated_config_path();
    let config = match crate::config::load_dedicated() {
        Dedicated::Valid(c) => {
            checks.push(Check {
                name: "config",
                status: "ok",
                detail: format!("{} ({} servers)", config_path.display(), c.servers.len()),
            });
            Some(*c)
        }
        Dedicated::Missing => {
            checks.push(Check {
                name: "config",
                status: "warn",
                detail: format!(
                    "{} not found: servers are imported from the editors' MCP configs",
                    config_path.display()
                ),
            });
            crate::config::try_auto_detect().ok()
        }
        Dedicated::Invalid(e) => {
            checks.push(Check {
                name: "config",
                status: "error",
                detail: format!(
                    "{} (the daemon keeps its last valid config, or starts with no server)",
                    e
                ),
            });
            None
        }
    };

    let cache_path = mcphub_dir().join("schema-cache.json");
    checks.push(match std::fs::metadata(&cache_path) {
        Ok(meta) => {
            let age = meta
                .modified()
                .ok()
                .and_then(|m| std::time::SystemTime::now().duration_since(m).ok())
                .map(|d| format!(", updated {}s ago", d.as_secs()))
                .unwrap_or_default();
            Check {
                name: "cache",
                status: "ok",
                detail: format!("{} ({} KB{})", cache_path.display(), meta.len() / 1024, age),
            }
        }
        Err(_) => Check {
            name: "cache",
            status: "warn",
            detail: "not found: run 'McpHub generate'".into(),
        },
    });

    let port = crate::instance::port();
    checks.push(match TcpStream::connect(("127.0.0.1", port)) {
        Ok(_) => Check {
            name: "daemon",
            status: "ok",
            detail: format!("running on port {}", port),
        },
        Err(_) => Check {
            name: "daemon",
            status: "warn",
            detail: format!("not running on port {} (or the port is blocked)", port),
        },
    });

    let client_dir = mcphub_dir().join("client");
    let client_file = client_dir.join(crate::update::CLIENT_ASSET);
    checks.push(match crate::update::client_version(&client_dir) {
        Some(version) if version == env!("CARGO_PKG_VERSION") => Check {
            name: "client",
            status: "ok",
            detail: format!("{} (v{})", client_file.display(), version),
        },
        Some(version) => Check {
            name: "client",
            status: "warn",
            detail: format!(
                "{} comes from v{}: the daemon replaces it at its next start",
                client_file.display(),
                version
            ),
        },
        None => Check {
            name: "client",
            status: "warn",
            detail: format!(
                "{} missing or of unknown version: the daemon installs it at its next start",
                client_file.display()
            ),
        },
    });
    checks.push(Check {
        name: "telemetry",
        status: "ok",
        detail: crate::telemetry::doctor_line(),
    });
    let legacy = crate::client::legacy_configs();
    if !legacy.is_empty() {
        checks.push(Check {
            name: "agents",
            status: "warn",
            detail: format!(
                "{} run the client with `node <file>`: `McpHub client migrate` points them at the installed client",
                legacy.join(", ")
            ),
        });
    }

    let (status, detail) = crate::route_guard::doctor_check();
    checks.push(Check {
        name: "route guard",
        status,
        detail,
    });

    for unused in crate::tenant::unused_secrets_report() {
        let names: Vec<&str> = unused["secrets"]
            .as_array()
            .map(|names| names.iter().filter_map(|name| name.as_str()).collect())
            .unwrap_or_default();
        checks.push(Check {
            name: "tenant secrets",
            status: "warn",
            detail: format!(
                "tenant {}: {} stored in its vault but given to no server (link under \"credentials\" in projects.json)",
                unused["tenant"].as_str().unwrap_or_default(),
                names.join(", ")
            ),
        });
    }

    let mut servers: Vec<ServerCheck> = config
        .map(|c| {
            c.servers
                .into_iter()
                .map(|(name, srv)| check_server(name, &srv))
                .collect()
        })
        .unwrap_or_default();
    servers.sort_by(|a, b| a.name.cmp(&b.name));

    let disk_bytes = std::fs::read_dir(mcphub_dir())
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0);

    Report {
        version: env!("CARGO_PKG_VERSION"),
        checks,
        servers,
        disk_bytes,
    }
}

fn check_server(name: String, srv: &crate::config::ServerConfig) -> ServerCheck {
    if let Some(url) = &srv.url {
        // Only the host: the rest of a URL can carry a token.
        let host = url
            .split("://")
            .nth(1)
            .unwrap_or(url)
            .split(['/', '?'])
            .next()
            .unwrap_or("");
        return ServerCheck {
            name,
            kind: "remote",
            status: "ok",
            detail: host.to_string(),
        };
    }
    let found = Command::new("which")
        .arg(&srv.command)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let preview = redact_command_preview(&srv.command, &srv.args);
    ServerCheck {
        name,
        kind: "local",
        status: if found { "ok" } else { "error" },
        detail: if found {
            preview
        } else {
            format!("command '{}' not found [{}]", srv.command, preview)
        },
    }
}

fn print_report(report: &Report) {
    println!("McpHub Doctor 🩺 (v{})", report.version);
    println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    let mark = |status: &str| match status {
        "ok" => "✓",
        "warn" => "!",
        _ => "✗",
    };
    for check in &report.checks {
        println!("{} {:<7} {}", mark(check.status), check.name, check.detail);
    }
    println!("\nServers ({} total):", report.servers.len());
    for server in &report.servers {
        println!(
            "  {} {} ({}) {}",
            mark(server.status),
            server.name,
            server.kind,
            server.detail
        );
    }
    println!(
        "\nDisk Usage: {} uses {} MB",
        mcphub_dir().display(),
        report.disk_bytes / 1024 / 1024
    );
}
