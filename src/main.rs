mod add;
mod agents_api;
mod audit;
mod benchmark;
mod budget;
mod cache;
mod call_trace;
mod catalog;
mod categories;
pub mod child;
mod client;
mod codemode;
mod config;
mod confirm_dialog;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod confirm_window;
mod connectors;
mod crawl;
mod credentialed_read;
mod dashboard;
mod doctor;
mod export;
mod feedback;
mod forms;
mod git_credential;
mod guardrails;
mod health;
mod http_guard;
mod install;
mod jobs;
mod launcher;
mod logs;
mod metrics;
mod native_client;
mod navigation;
mod oauth;
mod owner_check;
mod permission_request;
mod permissions;
mod proxy;
mod quality;
mod recall;
mod redaction;
mod registry;
mod remote;
mod remote_access;
mod resources;
mod route_dictionary;
mod route_engine;
mod route_guard;
mod routing;
mod sandbox;
mod savings;
mod server_admin;
mod server_permissions;
mod settings;
mod signature;
mod skills;
mod sse;
mod stats;
mod stdio_scope;
mod sync;
mod telemetry;
mod tenant;
mod token_watch;
mod toolguard;
mod update;
mod vault;
mod vault_bridge;

use config::auto_detect;
use mcp_hub::instance;
use mcphub_core::{protocol, response_cache, search, untrusted, util};
use proxy::ProxyServer;
use redaction::redact_command_preview;
use search::{IndexedTool, SearchEngine};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_help() {
    eprintln!(
        r#"
McpHub v{VERSION} — Fastest MCP proxy with BM25 tool discovery

USAGE:
  McpHub              Start proxy (stdio + HTTP server on :24680)
  McpHub stdio        Pure stdio mode for IDE clients (no HTTP, no background tasks)
  McpHub serve        Start HTTP-only server (SSE transport, no stdio)
  McpHub generate     Start all servers, index tools, save cache
  McpHub dashboard    Open web dashboard on http://127.0.0.1:24680
  McpHub setup        Finish an installation: auto-start at login, and McpHub added to Claude Code,
                      Cursor and Claude Desktop (--dry-run: only show it; --no-daemon: agents only)
  McpHub install      Register McpHub to auto-start at login
  McpHub uninstall    Remove auto-start registration
  McpHub status       Show detected servers, cache, and health config
  McpHub doctor       Run full diagnostic of the installation (--json for scripts)
  McpHub logs         Tail daemon logs in real time
  McpHub add          Interactively add a new server
  McpHub benchmark    Measure server startup plus discover routing quality
  McpHub export       Export redacted configuration to stdout
  McpHub export --raw Export full configuration to stdout
  McpHub import       Import configuration from a file
  McpHub search "q"   Test BM25 search
  McpHub vault        Secrets in the macOS Keychain (status, list, set, get, rm, migrate)
                      --tenant ID: the isolated vault of a tenant (client accounts)
  McpHub tenant       Client accounts isolated from yours: add ID --dir DIR, list, check ID, rm ID
  McpHub git-credential install   Inside a client repository: git uses the GitHub token of its tenant
  McpHub hook         Route guard for Claude Code: install [--global], uninstall, status
  McpHub policy       Show tool permissions; 'policy test SERVER TOOL' to check one
  McpHub audit        Show the audit log (--tail N, --server S, --tool T, --decision D, --tenant ID, --agent A, --json)
  McpHub sandbox      Server isolation (macOS sandbox): list, or 'sandbox show SERVER'
  McpHub oauth        Remote servers: status, login SERVER, logout SERVER, migrate [--apply] (from mcp-remote)
                      --tenant ID: tokens of a tenant (login prints the URL, never opens your browser)
  McpHub remote       Remote access from Gemini, claude.ai, ChatGPT: status, enable, allow, clients, revoke
  McpHub pins         Tool pinning (anti rug-pull): list, status, approve SERVER [TOOL], reset SERVER, scan
  McpHub registry     Library of the official MCP Registry: search, info, install, uninstall
  McpHub sync         Move the config to another machine with no plaintext secret (export, import)
  McpHub agents       Your rules, skills and plugins, wired into your tools: setup, list-tools, sync, uninstall,
                      add-skill, update-skills, update-plugins, auto-update, rollback-update
  McpHub update       Install the latest signed release now (--check: only report it)
  McpHub telemetry    Anonymous usage reports: status, show (the exact next report), on, off, reset-id
  McpHub client       The MCP client of an agent conversation (what agents start)
                      migrate [--dry-run]: point Claude Code, Cursor and Claude Desktop
                      at 'McpHub client' instead of the former Node client file
  McpHub version      Show version
  McpHub help         Show this help

TRANSPORT MODES:
  Default (stdio + HTTP):
    Cursor config: {{"mcpServers": {{"McpHub": {{"command": "/path/to/McpHub"}}}}}}
    Starts stdio proxy AND HTTP server on :24680 (dashboard + SSE)

  Serve (HTTP only, recommended):
    Cursor config: {{"mcpServers": {{"McpHub": {{"url": "http://127.0.0.1:24680/mcp", "headers": {{"Authorization": "Bearer <token>"}}}}}}}}
    Profile per client: http://127.0.0.1:24680/mcp/<profile> (settings.profiles in config.json)
    Legacy SSE: http://127.0.0.1:24680/sse (optional ?profile=<profile>)
    Run 'McpHub install' to auto-start, then configure Cursor with URL and token.
    Survives Cursor restarts. Single process for everything.

FIRST TIME SETUP:
  1. Configure servers in ~/.McpHub/config.json
     Optional: set settings.mediaProfile to safe, cursor-rich, or raw
  2. Run: McpHub generate    (one-time, ~60s)
  3. Run: McpHub install     (auto-start at login, prints auth token)
  4. Configure Cursor with URL and auth token
"#,
        VERSION = VERSION
    );
}

fn cmd_status() {
    let config = auto_detect();
    println!("McpHub v{}", VERSION);
    println!("Mode: {:?}", config.mode);
    println!("Media profile: {}", config.media_profile.as_str());
    println!("Servers configured: {}", config.servers.len());
    println!(
        "Health: check={}s, auto_restart={}, notifications={}",
        config.health_check_interval_secs, config.health_auto_restart, config.health_notifications,
    );

    // Cache info
    if let Some(cached) = cache::load_cache() {
        let total_tools: usize = cached
            .servers
            .values()
            .map(|v: &Vec<crate::protocol::ToolDef>| v.len())
            .sum::<usize>();
        println!(
            "Cache: {} servers, {} tools (v{})",
            cached.servers.len(),
            total_tools,
            cached.version
        );
    } else {
        println!("Cache: NOT FOUND — run 'McpHub generate' first");
    }

    println!();
    let mut names: Vec<_> = config.servers.keys().collect();
    names.sort();
    for name in names {
        let s = &config.servers[name];
        println!(
            "  {} → {}",
            name,
            redact_command_preview(&s.command, &s.args)
        );
    }
}

async fn cmd_generate() {
    let config = auto_detect();
    // Sans ça, la garde des outils tournait avec ses réglages par défaut (tout bloquer)
    // et mettait en quarantaine des outils que toolSecurity autorise.
    crate::toolguard::configure(config.guard.clone());
    if config.servers.is_empty() {
        eprintln!(
            "No servers found. Add servers to {}",
            instance::hub_dir().join("config.json").display()
        );
        return;
    }

    let total = config.servers.len();
    eprintln!("Generating cache for {} servers...\n", total);

    let manager = std::sync::Arc::new(child::ChildManager::new(
        config.servers.clone(),
        config.idle_timeout_ms,
        config.request_timeout_secs,
    ));

    let mut server_tools: std::collections::HashMap<String, Vec<protocol::ToolDef>> =
        std::collections::HashMap::new();
    let mut server_errors: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut all_tools: Vec<IndexedTool> = Vec::new();
    let mut ok = 0;
    let mut fail = 0;

    let mut names: Vec<String> = config.servers.keys().cloned().collect();
    names.sort();

    for (i, name) in names.iter().enumerate() {
        eprint!("[{}/{}] {} ... ", i + 1, total, name);
        match manager.start_server(name).await {
            Ok(tools) => {
                eprintln!("{} tools ✓", tools.len());
                server_tools.insert(name.clone(), tools.clone());
                for tool in tools {
                    all_tools.push(IndexedTool {
                        name: format!("{}__{}", name, tool.name),
                        original_name: tool.name.clone(),
                        server_name: name.clone(),
                        description: tool.description.clone(),
                        tool_def: tool,
                        untrusted_output: false,
                    });
                }
                ok += 1;
            }
            Err(e) => {
                eprintln!("FAILED: {}", e);
                server_errors.insert(name.clone(), e);
                fail += 1;
            }
        }
    }

    // Build index to verify
    let mut engine = SearchEngine::new();
    engine.build_index(all_tools);

    // Save cache with errors
    cache::save_cache_with_errors(&server_tools, &server_errors);

    // Stop all servers
    manager.stop_all().await;

    eprintln!("\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    eprintln!(
        "Done: {} OK, {} failed, {} total tools",
        ok,
        fail,
        engine.tool_count()
    );
    eprintln!(
        "Cache saved to {}",
        instance::hub_dir().join("schema-cache.json").display()
    );
    eprintln!("Proxy will now start instantly from cache.");
}

/// First 80 bytes of a description, cut on a character boundary so a
/// multi-byte character (Chinese, accents, emoji) never makes the slice panic.
fn description_preview(description: &str) -> &str {
    &description[..description.floor_char_boundary(80)]
}

fn cmd_search(query: &str) {
    if let Some(cached) = cache::load_cache() {
        let mut engine = SearchEngine::new();
        // Les mots de recherche de la config comptent ici comme pour un agent. Lus dans le
        // fichier brut : une recherche ne lit aucun secret.
        match config::read_raw(&config::dedicated_config_path())
            .and_then(|json| json.as_ref().map(routing::parse).transpose())
        {
            Ok(Some(routing)) => {
                engine.set_aliases(routing::search_aliases(&routing));
                engine.set_intents(routing::search_intents(&routing));
            }
            Ok(None) => {}
            Err(error) => eprintln!(
                "[McpHub][WARN] mots de recherche de la config ignores : {}",
                error
            ),
        }
        let mut all_tools: Vec<IndexedTool> = Vec::new();
        for (server_name, tools) in &cached.servers {
            for tool in tools {
                all_tools.push(IndexedTool {
                    name: format!("{}__{}", server_name, tool.name),
                    original_name: tool.name.clone(),
                    server_name: server_name.to_string(),
                    description: tool.description.clone(),
                    tool_def: tool.clone(),
                    untrusted_output: false,
                });
            }
        }
        engine.build_index(all_tools);
        let results = engine.search(query, 10);
        println!(
            "Query: \"{}\" ({} tools indexed)",
            query,
            engine.tool_count()
        );
        for (i, t) in results.iter().enumerate() {
            println!(
                "  {}. {} (server: {}) — {}",
                i + 1,
                t.original_name,
                t.server_name,
                description_preview(&t.description)
            );
        }
    } else {
        println!("No cache found. Run 'McpHub generate' first.");
    }
}

/// Pure stdio mode: zero noise, zero HTTP, zero background tasks.
/// Designed for IDE clients (Cursor) that spawn one McpHub per window.
/// Use `McpHub serve` separately for the dashboard/SSE if you need them.
async fn cmd_stdio() {
    // No "starting..." banner — Cursor is sensitive to stderr volume during init.
    let config = auto_detect();
    let proxy = std::sync::Arc::new(ProxyServer::new(config));

    // Minimal init: load cache only, no HTTP, no preload, no health, no refresh.
    proxy.init_minimal().await;

    // Run stdio loop (blocks until stdin closes)
    proxy.stdio_loop().await;
}

/// HTTP-only server mode: dashboard + SSE, no stdio.
/// Used by `McpHub serve` and auto-start (install).
async fn cmd_serve() {
    logs::spawn_rotation_task();
    eprintln!("McpHub v{} — serve mode (HTTP only)", VERSION);
    update::startup_guard();
    let config = auto_detect();
    let proxy = std::sync::Arc::new(ProxyServer::new(config));
    // Seul le démon ouvre la fenêtre d'approbation : une par machine, pas une par client stdio.
    crate::toolguard::enable_prompts();
    proxy.init().await;
    update::spawn_daemon_tasks(proxy.clone());
    telemetry::spawn_daemon_task();
    savings::spawn_daemon_task();
    eprintln!(
        "[McpHub][SERVE] Ready. Waiting for SSE connections on http://127.0.0.1:{}/sse",
        instance::port()
    );

    let proxy_shutdown = proxy.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await.ok();
        }
        eprintln!("\n[McpHub] Shutting down gracefully...");
        proxy_shutdown.shutdown().await;
        std::process::exit(0);
    });

    remote_access::spawn(proxy.clone());
    dashboard::start_server(proxy).await;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // Internal isolated code-mode worker (`mcphub_run`): runs under `env_clear()` and (on macOS)
    // `sandbox-exec`, so it must start before `instance::init()` or telemetry hooks touch HOME.
    if args.get(1).map(String::as_str) == Some("_codemode") {
        std::process::exit(codemode::run_worker_cli());
    }
    // Internal confirmation window, opened by the daemon in a child process (a window needs
    // the main thread). It reads its request on stdin and touches nothing else.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    if args.get(1).map(String::as_str) == Some("_form") {
        std::process::exit(confirm_window::run_form());
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    if args.get(1).map(String::as_str) == Some("_confirm_window") {
        std::process::exit(confirm_window::run_cli());
    }
    if let Err(error) = instance::init() {
        eprintln!("[McpHub] {}", error);
        std::process::exit(2);
    }
    // Seul élément toujours actif des rapports d'usage : rien n'est fait tant que rien ne plante.
    telemetry::install_panic_hook();

    // `McpHub client` runs on a single-threaded Tokio runtime to keep each conversation's memory
    // low (the default multi-threaded pool is never started).
    if args.get(1).map(String::as_str) == Some("client") && args.get(2).is_none() {
        std::process::exit(native_client::run());
    }

    // Purely synchronous subcommands run without spawning a multi-threaded Tokio runtime.
    // Especially important for `hook` (runs before every Claude Code tool call) and
    // `git-credential` (runs on every git remote operation).
    match args.get(1).map(String::as_str) {
        Some("budget") => {
            if let Err(message) = budget::cli(&args[2..]) {
                eprintln!("{message}");
                std::process::exit(2);
            }
            return;
        }
        Some("help") | Some("--help") | Some("-h") => {
            print_help();
            return;
        }
        Some("version") | Some("--version") | Some("-V") => {
            println!("McpHub v{}", VERSION);
            return;
        }
        Some("hook") => std::process::exit(route_guard::run_cli(&args[2..])),
        Some("git-credential") => std::process::exit(git_credential::run_cli(&args[2..])),
        Some("status") => {
            cmd_status();
            return;
        }
        Some("setup") => std::process::exit(client::setup(&args[2..])),
        Some("vault") => {
            vault::run_cli(&args[2..]);
            return;
        }
        Some("pins") => std::process::exit(toolguard::cmd_pins(&args[2..])),
        Some("sync") => std::process::exit(sync::run_cli(&args[2..])),
        Some("agents") => std::process::exit(mcp_hub::agents::run_cli(&args[2..])),
        Some("audit") => {
            audit::run_cli(&args[2..]);
            return;
        }
        Some("search") => {
            let query = args.get(2).map(|s| s.as_str()).unwrap_or("*");
            cmd_search(query);
            return;
        }
        _ => {}
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("[McpHub] cannot start async runtime: {}", error);
            std::process::exit(1);
        });
    runtime.block_on(async_main(args));
}

async fn async_main(args: Vec<String>) {
    match args.get(1).map(|s| s.as_str()) {
        Some("doctor") => doctor::run(args.iter().skip(2).any(|a| a == "--json")),
        Some("logs") => {
            let mut server = None;
            let mut level = None;
            let mut iter = args.iter().skip(2);
            while let Some(arg) = iter.next() {
                if arg == "--server" {
                    server = iter.next().map(|s| s.as_str());
                } else if arg == "--level" {
                    level = iter.next().map(|s| s.as_str());
                }
            }
            logs::run(server, level);
        }
        Some("add") => add::run().await,
        Some("benchmark") => benchmark::run().await,
        Some("export") => {
            let raw = args.iter().skip(2).any(|arg| arg == "--raw");
            export::run_export(raw);
        }
        Some("import") => {
            if let Some(file) = args.get(2) {
                export::run_import(file);
            } else {
                eprintln!("Usage: McpHub import <file>");
            }
        }
        Some("generate") => cmd_generate().await,
        Some("dashboard") | Some("ui") | Some("web") => dashboard::start_dashboard().await,
        Some("install") => install::install(),
        Some("uninstall") => install::uninstall(),
        Some("client") => std::process::exit(client::run_cli(&args[2..]).await),
        Some("telemetry") => std::process::exit(telemetry::run_cli(&args[2..])),
        Some("update") => update::run(args.iter().skip(2).any(|a| a == "--check")).await,
        Some("serve") => cmd_serve().await,
        Some("stdio") => cmd_stdio().await,
        Some("tenant") | Some("tenants") => std::process::exit(tenant::run_cli(&args[2..])),
        Some("policy") => {
            let config = auto_detect();
            permissions::run_cli(&args[2..], &config.permissions);
        }
        Some("sandbox") => {
            // McpHub sandbox [show SERVEUR] : isolation effective (diagnostic).
            let config = auto_detect();
            match (args.get(2).map(|s| s.as_str()), args.get(3)) {
                (Some("show"), Some(name)) => match config.servers.get(name.as_str()) {
                    Some(sc) => match &sc.sandbox {
                        Some(spec) => {
                            let home = dirs::home_dir()
                                .map(|h| h.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let refs = sandbox::referenced_paths(&sc.env, &sc.args, &home);
                            println!("{}", sandbox::profile(spec, &home, &refs, &[]));
                        }
                        None => println!("{} : pas d'isolation", name),
                    },
                    None => eprintln!("Serveur inconnu : {}", name),
                },
                _ => {
                    let mut names: Vec<_> = config.servers.keys().cloned().collect();
                    names.sort();
                    for n in names {
                        let sc = &config.servers[&n];
                        let label = sc
                            .sandbox
                            .as_ref()
                            .map(|s| {
                                format!(
                                    "{:?}{}",
                                    s.mode,
                                    if s.network { "" } else { ", sans reseau" }
                                )
                            })
                            .unwrap_or_else(|| "sans isolation".into());
                        println!("{:28} {}", n, label);
                    }
                }
            }
        }
        Some("oauth") => std::process::exit(oauth::run_cli(&args[2..]).await),
        Some("remote") => std::process::exit(remote_access::run_cli(&args[2..]).await),
        Some("registry") | Some("library") => {
            std::process::exit(registry::run_cli(&args[2..]).await)
        }
        _ => {
            // Default: stdio proxy + HTTP server with SSE
            eprintln!("McpHub v{} — starting...", VERSION);
            let config = auto_detect();
            let proxy = std::sync::Arc::new(ProxyServer::new(config));

            // Init proxy (load cache, start background tasks)
            proxy.init().await;

            let proxy_shutdown = proxy.clone();
            tokio::spawn(async move {
                #[cfg(unix)]
                {
                    let mut sigterm =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                            .unwrap();
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = sigterm.recv() => {}
                    }
                }
                #[cfg(not(unix))]
                {
                    tokio::signal::ctrl_c().await.ok();
                }
                eprintln!("\n[McpHub] Shutting down gracefully...");
                proxy_shutdown.shutdown().await;
                std::process::exit(0);
            });

            // Try to start HTTP server in background (non-blocking if port taken)
            let proxy_http = proxy.clone();
            tokio::spawn(async move {
                dashboard::start_server(proxy_http).await;
            });

            // Give HTTP server a moment to bind
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;

            // Run stdio loop (blocks until stdin closes)
            proxy.stdio_loop().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::description_preview;

    #[test]
    fn a_multi_byte_character_at_the_cut_does_not_panic() {
        let description = format!("{}{}", "a".repeat(79), "搜索工具");
        assert_eq!(description_preview(&description), "a".repeat(79));
        assert_eq!(description_preview("short"), "short");
    }
}
