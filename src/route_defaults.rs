//! Règles d'aiguillage par défaut : celles que McpHub applique d'office aux serveurs qu'il
//! reconnaît, pour qu'une installation neuve aiguille déjà sans rien écrire dans `routes`.
//!
//! Un serveur est reconnu par ce qu'il lance réellement, jamais par le nom de son entrée dans
//! `config.json` : un paquet npm dans la commande ou ses arguments (`npx -y paquet@version`,
//! un chemin `node_modules/paquet/…`, `@portee/paquet` n'importe où dans un chemin), le nom du
//! binaire lancé, le dossier d'un `dist/*.js` connu, ou l'hôte d'une URL distante (`url`, ou
//! l'URL passée à `mcp-remote`). Une entrée nommée `supabase` qui lance autre chose ne reçoit
//! donc aucune règle de Supabase.
//!
//! Priorités : une entrée qui déclare `routes` (même `[]`) remplace entièrement ses règles par
//! défaut ; `settings.routeGuard.defaults: false` les coupe toutes ; une règle par défaut dont
//! l'outil et l'expression sont déjà ceux d'une règle de la config est écartée (un même refus
//! n'est jamais donné deux fois). Les serveurs désactivés, et ceux que le projet ne voit pas,
//! ne déclenchent jamais (même lecture que pour les règles de la config).

use serde_json::Value;

use crate::routing::Route;

/// D'où vient une règle active.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// Écrite dans `routes` de l'entrée du serveur.
    Config,
    /// Règle par défaut de l'identité reconnue (son nom).
    Default(&'static str),
}

/// Une règle active : le serveur (nom de son entrée), la règle, sa provenance.
#[derive(Debug, Clone)]
pub struct ActiveRoute {
    pub server: String,
    pub route: Route,
    pub source: Source,
}

/// Une règle par défaut, avant compilation.
struct Rule {
    tool: &'static str,
    pattern: Option<&'static str>,
    use_tool: Option<&'static str>,
    why: &'static str,
}

const fn rule(
    tool: &'static str,
    pattern: Option<&'static str>,
    use_tool: Option<&'static str>,
    why: &'static str,
) -> Rule {
    Rule {
        tool,
        pattern,
        use_tool,
        why,
    }
}

/// Un serveur connu et ce qui le reconnaît.
pub struct Identity {
    /// Nom de l'identité (affiché par `McpHub hook status`).
    pub id: &'static str,
    /// Paquets npm (sans version).
    npm: &'static [&'static str],
    /// Noms du binaire lancé (`command`, chemin réduit à son nom).
    binaries: &'static [&'static str],
    /// Dossiers de paquet dont un `dist/*.js` lancé par `node` reconnaît le serveur.
    dist_dirs: &'static [&'static str],
    /// Hôtes exacts d'une URL distante.
    hosts: &'static [&'static str],
    rules: &'static [Rule],
}

/// Outils d'un Chrome de mesure (chrome-devtools-mcp) qui agissent sur la page.
const DEVTOOLS_ACTIONS: &str =
    "click|drag|fill|fill_form|handle_dialog|hover|press_key|type_text|upload_file";

/// Règle de Rocketwright sur les actions d'un Chrome de mesure : son expression est tirée du nom
/// de chaque entrée reconnue comme chrome-devtools (`hub_subject`).
const DEVTOOLS_RULE: Rule = rule(
    "mcp__McpHub__mcphub_call",
    None,
    Some("fl_act"),
    "That browser is for audits and performance traces: acting on a page goes through Rocketwright.",
);

const ROCKETWRIGHT: &[Rule] = &[
    rule(
        "Bash",
        Some(r"^curl\b.*(127\.0\.0\.1|localhost):9222"),
        Some("fl_open"),
        "Pages are driven with Rocketwright in the user's browser, never through a debugging port.",
    ),
    rule(
        "Bash",
        Some(r"^research-browser\b"),
        Some("fl_open"),
        "Pages the user is signed in to, or acts on, go through Rocketwright.",
    ),
    rule(
        "Bash",
        Some(
            r"^(node|python3?|deno|bun)\b.*(connectOverCDP|connect_over_cdp|remote-debugging-port|:9222)",
        ),
        Some("fl_act"),
        "No hand-written CDP script: Rocketwright drives the browser.",
    ),
    rule(
        "Bash",
        Some(r"^open\s+(-[a-zA-Z]+\s+)*-a\s+.*(Google Chrome|Brave|Safari|Chromium|Arc)"),
        Some("fl_open"),
        "Open pages with Rocketwright, in a background tab.",
    ),
    rule(
        "Bash",
        Some(r#"^open\s+['"]?https?://"#),
        Some("fl_open"),
        "Never open a page in the foreground: Rocketwright opens it in a background tab.",
    ),
    rule(
        "Bash",
        Some(r"^osascript\b.*(Google Chrome|Brave|Safari|Arc|Chromium)"),
        Some("fl_act"),
        "The browser is driven with Rocketwright, not AppleScript.",
    ),
    rule(
        "mcp__claude-in-chrome__*",
        None,
        Some("fl_open"),
        "Browser work goes through Rocketwright, in the user's own browser.",
    ),
    rule(
        "mcp__computer-use__*",
        Some(r"(Brave|Google Chrome|Safari|Arc|Chromium|com\.brave|com\.google\.Chrome)"),
        Some("fl_show"),
        "A browser is driven with Rocketwright, not by clicking on screen.",
    ),
    rule(
        "mcp__Claude_Browser__*",
        Some(
            r"^https?://[^/]*(console\.|dash\.|admin\.|accounts\.|login\.|appstoreconnect|developer\.apple|entra\.|portal\.azure|dashboard\.stripe|github\.com/(settings|organizations))|^https?://[^/]+/[^?#]*(admin|login|signin|sign-in|dashboard|settings|account)",
        ),
        Some("fl_open"),
        "Signed-in pages go through Rocketwright, where the user's sessions are.",
    ),
];

const CF_ORCHESTRATOR: &[Rule] = &[
    rule(
        "Bash",
        Some(
            r"^wrangler\s+(deploy|publish|deployments|versions|rollback|pages\s+(deploy|publish|deployment|project))\b",
        ),
        Some("deploy"),
        "Deploys, their status and rollbacks go through cf-orchestrator.",
    ),
    rule(
        "Bash",
        Some(r"^git\s+push\b.*\b(cloudflare|production)\b"),
        Some("deploy"),
        "A deploy is never a git push: cf-orchestrator builds and deploys.",
    ),
    rule(
        "Bash",
        Some(
            r"(?s)^(cat|jq|python3?|node|head|tail|less|more|grep|rg|sed|awk|test|ls|bat|yq)\b.*\.cf-orchestrator/projects\.json",
        ),
        Some("list_projects"),
        "cf-orchestrator lists the projects of projects.json; deploy with its project name.",
    ),
    rule(
        "Bash",
        Some(r#"^["']?(~|\$HOME|\$\{HOME\}|/)\S*\.cf-orchestrator/projects\.json"#),
        Some("list_projects"),
        "cf-orchestrator lists the projects of projects.json; deploy with its project name.",
    ),
];

const CLOUDFLARE_WRANGLER: &str =
    r"^wrangler\s+(secret|kv|r2|d1\s+(execute|migrations\s+apply|export|import)\b.*--remote)";
const CLOUDFLARE_CURL: &str = r"^(curl|wget|http)\b.*api\.cloudflare\.com";
const CLOUDFLARE_WHY: &str =
    "KV, R2, D1, secrets and the Cloudflare API go through this server, which holds the token.";

const CLOUDFLARE_API: &[Rule] = &[
    rule(
        "Bash",
        Some(CLOUDFLARE_WRANGLER),
        Some("execute"),
        CLOUDFLARE_WHY,
    ),
    rule(
        "Bash",
        Some(CLOUDFLARE_CURL),
        Some("execute"),
        CLOUDFLARE_WHY,
    ),
];

const CLOUDFLARE: &[Rule] = &[
    rule("Bash", Some(CLOUDFLARE_WRANGLER), None, CLOUDFLARE_WHY),
    rule("Bash", Some(CLOUDFLARE_CURL), None, CLOUDFLARE_WHY),
];

const DEPSONAR: &[Rule] = &[
    rule(
        "Bash",
        Some(r"^(npm|pnpm|yarn|bun)\s+(outdated|audit)(\s|$)"),
        Some("depsonar_check"),
        "Outdated packages and vulnerabilities: depsonar_check, depsonar_audit.",
    ),
    rule(
        "Bash",
        Some(r"^(npm-check-updates|ncu)\b"),
        Some("depsonar_check"),
        "Outdated packages: depsonar_check.",
    ),
    rule(
        "Bash",
        Some(r"^cargo\s+(outdated|audit)\b"),
        Some("depsonar_check"),
        "Rust crates: depsonar_check, depsonar_audit.",
    ),
    rule(
        "Bash",
        Some(r"^(flutter|dart)\s+pub\s+outdated\b"),
        Some("depsonar_check"),
        "Dart packages: depsonar_check.",
    ),
    rule(
        "Bash",
        Some(r"^pip3?\s+list\b.*--outdated"),
        Some("depsonar_check"),
        "Python packages: depsonar_check.",
    ),
    rule(
        "Bash",
        Some(r"^(gitleaks|trufflehog|license-checker)\b"),
        Some("depsonar_secrets"),
        "Secrets and licences: depsonar_secrets, depsonar_licenses.",
    ),
    rule(
        "Bash",
        Some(r"^(npm|pnpm)\s+(view|info|show)\s+\S+\s+(version|versions|dist-tags)\b"),
        Some("depsonar_check"),
        "Latest versions of a project's packages: depsonar_check; one package's docs and versions: depsonar_docs.",
    ),
    rule(
        "Bash",
        Some(r"^(curl|wget|http)\b.*registry\.(npmjs\.org|yarnpkg\.com)"),
        Some("depsonar_docs"),
        "Package versions and docs: depsonar_docs, depsonar_search_package; a project's outdated packages: depsonar_check.",
    ),
];

const PHONESIMULATOR: &[Rule] = &[
    rule(
        "Bash",
        Some(r"^xcrun\s+simctl\b"),
        Some("sim_screenshot"),
        "iOS Simulator: sim_device, sim_app, sim_screenshot, sim_act.",
    ),
    rule(
        "Bash",
        Some(r"^adb\b"),
        Some("sim_screenshot"),
        "Android emulator: phonesimulator.",
    ),
];

const SUPABASE: &[Rule] = &[
    rule(
        "Bash",
        Some(r"^(curl|wget|http)\b.*(api\.supabase\.com|\.supabase\.co/(rest|storage|auth))"),
        Some("execute_sql"),
        "Supabase reads and writes go through this server.",
    ),
    rule(
        "Bash",
        Some(r"^supabase\s+(db|functions|secrets|link|migration|projects)\b"),
        Some("apply_migration"),
        "Schema changes: apply_migration; data: execute_sql.",
    ),
];

const STRIPE_CURL: &str = r"^(curl|wget|http)\b.*api\.stripe\.com";
const STRIPE_CLI: &str =
    r"^stripe\s+(get|post|delete|customers|charges|subscriptions|prices|products|invoices)\b";
const STRIPE_WHY: &str = "Stripe goes through this server.";

const STRIPE: &[Rule] = &[
    rule(
        "Bash",
        Some(STRIPE_CURL),
        Some("stripe_api_read"),
        STRIPE_WHY,
    ),
    rule(
        "Bash",
        Some(STRIPE_CLI),
        Some("stripe_api_read"),
        STRIPE_WHY,
    ),
];

const STRIPE_LOCAL: &[Rule] = &[
    rule("Bash", Some(STRIPE_CURL), None, STRIPE_WHY),
    rule("Bash", Some(STRIPE_CLI), None, STRIPE_WHY),
];

const DEEPCRAWL: &[Rule] = &[
    rule(
        "WebSearch",
        None,
        Some("deepcrawl_search"),
        "Web searches go through deepcrawl.",
    ),
    rule(
        "WebFetch",
        None,
        Some("deepcrawl_scrape"),
        "Reading a web page goes through deepcrawl.",
    ),
    rule(
        "Agent",
        Some(r"^web-fetch$"),
        Some("deepcrawl_scrape"),
        "Read the page yourself with deepcrawl_scrape instead of a fetch subagent.",
    ),
];

const CHROME_DEVTOOLS: &[Rule] = &[
    rule(
        "Bash",
        Some(r"^lighthouse\b"),
        Some("lighthouse_audit"),
        "Lighthouse runs through this server.",
    ),
    rule(
        "Bash",
        Some(r"^(curl|wget|http)\b.*(pagespeedonline|pagespeed\.web\.dev)"),
        Some("lighthouse_audit"),
        "Lighthouse and PageSpeed scores run through this server.",
    ),
];

const ALTO_PDF: &[Rule] = &[
    rule(
        "Bash",
        Some(r"^(qpdf|pdfunite|pdftk|mutool|pdfseparate|pdfjam|pdftotext|ocrmypdf)\b"),
        Some("pdf_merge"),
        "PDF work goes through alto-pdf: pdf_merge, pdf_split, pdf_read_text, pdf_ocr…",
    ),
    rule(
        "Bash",
        Some(r"^gs\b.*-sDEVICE=pdfwrite"),
        Some("pdf_compress"),
        "PDF work goes through alto-pdf.",
    ),
];

/// Les serveurs connus, dans l'ordre où ils sont essayés.
pub const IDENTITIES: &[Identity] = &[
    Identity {
        id: "rocketwright",
        npm: &["rocketwright"],
        binaries: &["rocketwright"],
        dist_dirs: &["rocketwright"],
        hosts: &[],
        rules: ROCKETWRIGHT,
    },
    Identity {
        id: "cf-orchestrator",
        npm: &["cf-orchestrator"],
        binaries: &["cf-orchestrator"],
        dist_dirs: &["cf-orchestrator"],
        hosts: &[],
        rules: CF_ORCHESTRATOR,
    },
    Identity {
        id: "cloudflare-api",
        npm: &[],
        binaries: &[],
        dist_dirs: &[],
        hosts: &["mcp.cloudflare.com"],
        rules: CLOUDFLARE_API,
    },
    Identity {
        id: "cloudflare",
        npm: &["@cloudflare/mcp-server-cloudflare"],
        binaries: &[],
        dist_dirs: &[],
        hosts: &[
            "bindings.mcp.cloudflare.com",
            "observability.mcp.cloudflare.com",
        ],
        rules: CLOUDFLARE,
    },
    Identity {
        id: "depsonar",
        npm: &["depsonar"],
        binaries: &["depsonar"],
        dist_dirs: &["depsonar"],
        hosts: &[],
        rules: DEPSONAR,
    },
    Identity {
        id: "phonesimulator",
        npm: &[],
        binaries: &["phonesimulator"],
        dist_dirs: &[],
        hosts: &[],
        rules: PHONESIMULATOR,
    },
    Identity {
        id: "supabase",
        npm: &["@supabase/mcp-server-supabase"],
        binaries: &[],
        dist_dirs: &[],
        hosts: &["mcp.supabase.com"],
        rules: SUPABASE,
    },
    Identity {
        id: "stripe",
        npm: &[],
        binaries: &[],
        dist_dirs: &[],
        hosts: &["mcp.stripe.com"],
        rules: STRIPE,
    },
    Identity {
        id: "stripe-local",
        npm: &["@stripe/mcp"],
        binaries: &[],
        dist_dirs: &[],
        hosts: &[],
        rules: STRIPE_LOCAL,
    },
    Identity {
        id: "deepcrawl",
        npm: &["deepcrawl", "deepcrawl-mcp"],
        binaries: &["deepcrawl-mcp"],
        dist_dirs: &[],
        hosts: &[],
        rules: DEEPCRAWL,
    },
    Identity {
        id: "chrome-devtools",
        npm: &["chrome-devtools-mcp"],
        binaries: &["chrome-devtools-mcp"],
        dist_dirs: &[],
        hosts: &[],
        rules: CHROME_DEVTOOLS,
    },
    Identity {
        id: "alto-pdf",
        npm: &["alto-pdf", "alto-mcp"],
        binaries: &["alto-mcp"],
        dist_dirs: &[],
        hosts: &[],
        rules: ALTO_PDF,
    },
];

// ─── Reconnaissance ──────────────────────────────────────────────────────

/// Ce qu'une entrée lance : commande, arguments (textes seulement) et URL distante.
struct Launch<'a> {
    command: Option<&'a str>,
    args: Vec<&'a str>,
    url: Option<&'a str>,
}

impl<'a> Launch<'a> {
    fn of(config: &'a Value) -> Self {
        Launch {
            command: config.get("command").and_then(Value::as_str),
            args: config
                .get("args")
                .and_then(Value::as_array)
                .map(|args| args.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default(),
            url: config.get("url").and_then(Value::as_str),
        }
    }

    fn texts(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.command
            .into_iter()
            .chain(self.args.iter().copied())
            .chain(self.url)
    }
}

/// Dernier élément d'un chemin, sans extension d'exécutable Windows.
fn base_name(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".cmd"))
        .unwrap_or(name)
}

/// Nom d'un paquet sans sa version : `@portee/nom@1.2` → `@portee/nom`, `nom@latest` → `nom`.
fn package_name(spec: &str) -> &str {
    let from = usize::from(spec.starts_with('@'));
    match spec[from..].find('@') {
        Some(at) => &spec[..from + at],
        None => spec,
    }
}

/// Paquets lancés par un lanceur npm (`npx`, `bunx`, `pnpx`, `pnpm dlx`, `yarn dlx`,
/// `npm exec`, `bun x`) : le premier argument qui n'est pas une option, et les valeurs de
/// `-p` / `--package`.
fn runner_packages<'a>(launch: &Launch<'a>) -> Vec<&'a str> {
    let Some(command) = launch.command else {
        return Vec::new();
    };
    let skip = match (base_name(command), launch.args.first().copied()) {
        ("npx" | "bunx" | "pnpx", _) => 0,
        ("pnpm" | "yarn", Some("dlx" | "exec")) | ("npm", Some("exec")) | ("bun", Some("x")) => 1,
        _ => return Vec::new(),
    };
    let mut packages = Vec::new();
    let mut args = launch.args.iter().skip(skip);
    while let Some(&arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--package=") {
            packages.push(package_name(value));
        } else if matches!(arg, "-p" | "--package") {
            if let Some(&value) = args.next() {
                packages.push(package_name(value));
            }
        } else if matches!(arg, "-c" | "--call") {
            args.next();
        } else if arg == "--" {
            if let Some(&value) = args.next() {
                packages.push(package_name(value));
            }
            break;
        } else if !arg.starts_with('-') {
            packages.push(package_name(arg));
            break;
        }
    }
    packages
}

/// Un chemin désigne-t-il le paquet `package` : `node_modules/<paquet>` (portée comprise), ou
/// pour un paquet à portée, `@portee/nom` n'importe où dans le chemin ?
fn path_names_package(path: &str, package: &str) -> bool {
    let path = path.replace('\\', "/");
    let installed = format!("node_modules/{}", package);
    let in_path = |needle: &str| {
        path.match_indices(needle).any(|(at, _)| {
            let end = at + needle.len();
            (at == 0 || path[..at].ends_with('/'))
                && (end == path.len() || path[end..].starts_with('/'))
        })
    };
    in_path(&installed) || (package.starts_with('@') && in_path(package))
}

/// Dossier de paquet d'un script `…/<dossier>/dist/<fichier>.js` (`.mjs`, `.cjs`).
fn dist_dir(path: &str) -> Option<&str> {
    let mut parts = path.rsplit(['/', '\\']);
    let file = parts.next()?;
    if ![".js", ".mjs", ".cjs"]
        .iter()
        .any(|ext| file.ends_with(ext))
        || parts.next()? != "dist"
    {
        return None;
    }
    parts.next().filter(|dir| !dir.is_empty())
}

/// Hôte d'une URL `http(s)://…` contenue dans `text` (option `--url=…` comprise), en minuscules.
fn url_host(text: &str) -> Option<String> {
    let at = text.find("https://").or_else(|| text.find("http://"))?;
    let rest = &text[at..];
    let rest = &rest[rest.find("://")? + 3..];
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = if host.starts_with('[') {
        host
    } else {
        host.split(':').next()?
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// L'identité du serveur qu'une entrée de `config.json` lance, si McpHub le connaît.
pub fn identify(config: &Value) -> Option<&'static Identity> {
    let launch = Launch::of(config);
    let packages = runner_packages(&launch);
    let hosts: Vec<String> = launch.texts().filter_map(url_host).collect();
    let binary = launch.command.map(base_name);
    IDENTITIES.iter().find(|identity| {
        identity.npm.iter().any(|package| {
            packages.contains(package)
                || launch
                    .texts()
                    .filter(|text| text.contains(['/', '\\']) && !text.contains("://"))
                    .any(|path| path_names_package(path, package))
        }) || binary.is_some_and(|name| identity.binaries.contains(&name))
            || launch
                .texts()
                .filter(|text| !text.contains("://"))
                .filter_map(dist_dir)
                .any(|dir| identity.dist_dirs.contains(&dir))
            || hosts
                .iter()
                .any(|host| identity.hosts.contains(&host.as_str()))
    })
}

// ─── Règles actives ──────────────────────────────────────────────────────

/// `settings.routeGuard.defaults` : `true` si absent.
pub fn defaults_enabled(config: &Value) -> Result<bool, String> {
    match config.pointer("/settings/routeGuard/defaults") {
        None | Some(Value::Null) => Ok(true),
        Some(Value::Bool(enabled)) => Ok(*enabled),
        Some(_) => Err("settings.routeGuard.defaults doit valoir true ou false".into()),
    }
}

fn compile(identity: &str, rule: &Rule, pattern: Option<String>) -> Result<Route, String> {
    let pattern = pattern
        .or_else(|| rule.pattern.map(String::from))
        .map(|source| {
            regex::Regex::new(&source)
                .map_err(|e| format!("regle par defaut de {} invalide : {}", identity, e))
        })
        .transpose()?;
    Ok(Route {
        tool: rule.tool.to_string(),
        pattern,
        use_tool: rule.use_tool.map(String::from),
        why: Some(rule.why.to_string()),
    })
}

/// Expression qui reconnaît `serveur/outil` pour le nom d'entrée `server`, tel que McpHub le
/// résout (casse, tirets, soulignés et espaces ignorés), suivi d'un outil de `tools`.
fn hub_subject(server: &str, tools: &str) -> String {
    let key = crate::proxy::normalize_server_key(server);
    let name: Vec<String> = key.chars().map(|c| regex::escape(&c.to_string())).collect();
    format!("(?i)^[-_ ]*{}[-_ ]*/({})$", name.join("[-_ ]*"), tools)
}

/// Entrées de serveurs lues comme le chargement les lit (activées, pas McpHub, pas `_note`),
/// par ordre de nom.
fn enabled_servers(config: &Value) -> Vec<(&String, &Value)> {
    let servers = config
        .get("mcpServers")
        .or_else(|| config.get("servers"))
        .and_then(Value::as_object);
    let mut entries: Vec<(&String, &Value)> = servers
        .into_iter()
        .flatten()
        .filter(|(name, entry)| {
            !name.starts_with('_')
                && entry.is_object()
                && !entry
                    .get("disabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                && !crate::config::is_self(name, entry)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries
}

/// Règles actives d'une config : celles de `routes`, puis les règles par défaut des serveurs
/// reconnus qui n'en déclarent pas. Seules les règles qui visent l'outil `tool` sont compilées
/// quand il est donné (le hook ne compile que ce qu'il lit). Triées par serveur.
pub fn active_routes(config: &Value, tool: Option<&str>) -> Result<Vec<ActiveRoute>, String> {
    let routing = crate::routing::parse(config)?;
    let wanted = |route_tool: &str| {
        tool.is_none_or(|tool| {
            Route {
                tool: route_tool.to_string(),
                pattern: None,
                use_tool: None,
                why: None,
            }
            .applies_to(tool)
        })
    };
    let mut active: Vec<ActiveRoute> = routing
        .into_iter()
        .flat_map(|(server, r)| {
            r.routes.into_iter().map(move |route| ActiveRoute {
                server: server.clone(),
                route,
                source: Source::Config,
            })
        })
        .filter(|a| wanted(&a.route.tool))
        .collect();
    if defaults_enabled(config)? {
        let servers = enabled_servers(config);
        let devtools: Vec<&String> = servers
            .iter()
            .filter(|(_, entry)| identify(entry).is_some_and(|i| i.id == "chrome-devtools"))
            .map(|(name, _)| *name)
            .collect();
        let declared: Vec<(String, Option<String>)> = active
            .iter()
            .map(|a| {
                (
                    a.route.tool.clone(),
                    a.route.pattern.as_ref().map(|p| p.as_str().to_string()),
                )
            })
            .collect();
        let mut defaults = Vec::new();
        for (server, entry) in &servers {
            if !matches!(entry.get("routes"), None | Some(Value::Null)) {
                continue;
            }
            let Some(identity) = identify(entry) else {
                continue;
            };
            let mut rules: Vec<(&Rule, Option<String>)> =
                identity.rules.iter().map(|rule| (rule, None)).collect();
            if identity.id == "rocketwright" {
                for name in &devtools {
                    rules.push((&DEVTOOLS_RULE, Some(hub_subject(name, DEVTOOLS_ACTIONS))));
                }
            }
            for (rule, pattern) in rules {
                if !wanted(rule.tool) {
                    continue;
                }
                let source = pattern.clone().or_else(|| rule.pattern.map(String::from));
                if declared.contains(&(rule.tool.to_string(), source)) {
                    continue;
                }
                defaults.push(ActiveRoute {
                    server: (*server).clone(),
                    route: compile(identity.id, rule, pattern)?,
                    source: Source::Default(identity.id),
                });
            }
        }
        active.extend(defaults);
    }
    active.sort_by(|a, b| a.server.cmp(&b.server));
    Ok(active)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(entry: Value) -> Option<&'static str> {
        identify(&entry).map(|identity| identity.id)
    }

    #[test]
    fn identites_reconnues_sous_leurs_formes_reelles() {
        for (entry, expected) in [
            // Chemin absolu d'un dist.
            (
                json!({ "command": "node", "args": ["/Users/me/code/rocketwright/dist/cli.js"] }),
                "rocketwright",
            ),
            (
                json!({ "command": "/opt/homebrew/bin/node", "args": ["/srv/cf-orchestrator/dist/index.js"] }),
                "cf-orchestrator",
            ),
            (
                json!({ "command": "node", "args": ["/home/me/depsonar/dist/index.js"] }),
                "depsonar",
            ),
            // npx avec version, options avant et après.
            (
                json!({ "command": "npx", "args": ["-y", "@supabase/mcp-server-supabase@0.5.9", "--read-only"] }),
                "supabase",
            ),
            (
                json!({ "command": "/usr/local/bin/npx", "args": ["--yes", "chrome-devtools-mcp@latest", "--browserUrl", "http://127.0.0.1:9222"] }),
                "chrome-devtools",
            ),
            (
                json!({ "command": "npx", "args": ["-y", "depsonar"] }),
                "depsonar",
            ),
            (
                json!({ "command": "pnpm", "args": ["dlx", "@stripe/mcp", "--tools=all"] }),
                "stripe-local",
            ),
            (
                json!({ "command": "npx", "args": ["--package=alto-pdf", "alto-mcp"] }),
                "alto-pdf",
            ),
            (
                json!({ "command": "bunx", "args": ["deepcrawl-mcp@2"] }),
                "deepcrawl",
            ),
            // Paquet installé localement, lancé par node.
            (
                json!({ "command": "node", "args": ["/Users/me/.local/share/mcp-servers/supabase/node_modules/@supabase/mcp-server-supabase/dist/cli.js"] }),
                "supabase",
            ),
            (
                json!({ "command": "node", "args": ["C:\\tools\\node_modules\\rocketwright\\dist\\cli.js"] }),
                "rocketwright",
            ),
            // URL distante avec chemin, directe ou passée à mcp-remote.
            (
                json!({ "url": "https://mcp.supabase.com/mcp?project_ref=abc" }),
                "supabase",
            ),
            (
                json!({ "url": "https://mcp.cloudflare.com/mcp" }),
                "cloudflare-api",
            ),
            (
                json!({ "url": "https://Bindings.MCP.cloudflare.com/sse" }),
                "cloudflare",
            ),
            (
                json!({ "type": "http", "url": "https://mcp.stripe.com/" }),
                "stripe",
            ),
            (
                json!({ "command": "npx", "args": ["-y", "mcp-remote@0.1.29", "https://observability.mcp.cloudflare.com/mcp"] }),
                "cloudflare",
            ),
            // Binaire dans le PATH, ou par son chemin.
            (json!({ "command": "phonesimulator" }), "phonesimulator"),
            (
                json!({ "command": "rocketwright", "args": ["serve"] }),
                "rocketwright",
            ),
            (
                json!({ "command": "/Users/me/.cargo/bin/alto-mcp" }),
                "alto-pdf",
            ),
            (json!({ "command": "deepcrawl-mcp" }), "deepcrawl"),
        ] {
            assert_eq!(id(entry.clone()), Some(expected), "{}", entry);
        }
    }

    #[test]
    fn une_entree_n_est_jamais_reconnue_par_son_nom() {
        for entry in [
            // Le nom ne compte pas : seule la commande compte (le nom n'est même pas lu).
            json!({ "command": "node", "args": ["/srv/my-db-tool/dist/index.js"] }),
            // Dossier générique : un `video/dist/index.js` d'un autre paquet ne dit rien.
            json!({ "command": "node", "args": ["/Users/me/MCP/video/dist/index.js"] }),
            // Un nom de paquet passé en option à un autre programme.
            json!({ "command": "node", "args": ["server.js", "--name", "depsonar"] }),
            // Sous-domaine d'un hôte connu, ou hôte qui le contient.
            json!({ "url": "https://evil.mcp.supabase.com.example.org/mcp" }),
            json!({ "url": "https://api.mcp.stripe.com/mcp" }),
            // Paquet dont le nom commence comme un connu.
            json!({ "command": "npx", "args": ["-y", "depsonar-lite"] }),
            json!({ "command": "node", "args": ["/x/node_modules/@supabase/mcp-server-supabase-fork/dist/cli.js"] }),
            json!({ "command": "npx", "args": ["-y", "mcp-remote", "https://example.com/supabase/mcp"] }),
            json!({ "command": "python3", "args": ["-m", "phonesimulator"] }),
            json!({}),
        ] {
            assert_eq!(id(entry.clone()), None, "{}", entry);
        }
    }

    #[test]
    fn regles_par_defaut_valides_et_courtes() {
        for identity in IDENTITIES {
            for rule in identity.rules {
                compile(identity.id, rule, None).expect("expression valide");
                assert!(
                    rule.why.chars().count() <= crate::routing::ROUTE_WHY_MAX_CHARS,
                    "{}",
                    rule.why
                );
            }
        }
        regex::Regex::new(&hub_subject("chrome-research", DEVTOOLS_ACTIONS)).unwrap();
    }

    #[test]
    fn sujet_d_appel_mcphub_tire_du_nom_de_l_entree() {
        let pattern = regex::Regex::new(&hub_subject("Chrome-Research", DEVTOOLS_ACTIONS)).unwrap();
        assert!(pattern.is_match("chrome-research/click"));
        assert!(pattern.is_match("chrome_research/fill_form"));
        assert!(pattern.is_match("ChromeResearch/type_text"));
        assert!(!pattern.is_match("chrome-research/lighthouse_audit"));
        assert!(!pattern.is_match("chrome-research/navigate_page"));
        assert!(!pattern.is_match("other/click"));
        assert!(!pattern.is_match("chrome-research-2/click"));
    }

    fn servers(entries: Value) -> Value {
        json!({ "mcpServers": entries })
    }

    fn sources(config: &Value) -> Vec<(String, Source)> {
        active_routes(config, None)
            .unwrap()
            .into_iter()
            .map(|a| (a.server, a.source))
            .collect()
    }

    #[test]
    fn routes_de_l_entree_remplacent_ses_regles_par_defaut() {
        let config = servers(json!({
            "deps": { "command": "npx", "args": ["-y", "depsonar"], "routes": [] },
            "phone": { "command": "phonesimulator", "routes": [
                { "tool": "Bash", "match": "^adb\\b" }
            ]},
            "sim2": { "command": "phonesimulator" }
        }));
        let found = sources(&config);
        assert!(found.iter().all(|(server, _)| server != "deps"));
        assert_eq!(
            found
                .iter()
                .filter(|(server, _)| server == "phone")
                .collect::<Vec<_>>(),
            [&("phone".to_string(), Source::Config)]
        );
        // Même règle (outil et expression) qu'une règle de la config : jamais deux fois.
        let sim2: Vec<_> = active_routes(&config, None)
            .unwrap()
            .into_iter()
            .filter(|a| a.server == "sim2")
            .collect();
        assert_eq!(sim2.len(), 1);
        assert_eq!(
            sim2[0].route.pattern.as_ref().unwrap().as_str(),
            r"^xcrun\s+simctl\b"
        );
        assert_eq!(sim2[0].source, Source::Default("phonesimulator"));
    }

    #[test]
    fn reglage_global_et_serveurs_desactives() {
        let entries = json!({
            "phone": { "command": "phonesimulator" },
            "off": { "command": "phonesimulator", "disabled": true }
        });
        let on = servers(entries.clone());
        assert_eq!(sources(&on).len(), PHONESIMULATOR.len());
        let mut off = servers(entries);
        off["settings"] = json!({ "routeGuard": { "defaults": false } });
        assert!(sources(&off).is_empty());
        off["settings"] = json!({ "routeGuard": { "defaults": "no" } });
        assert!(active_routes(&off, None).is_err());
    }

    #[test]
    fn seul_l_outil_demande_est_compile() {
        let config = servers(
            json!({ "deps": { "command": "depsonar" }, "web": { "command": "deepcrawl-mcp" } }),
        );
        let web = active_routes(&config, Some("WebSearch")).unwrap();
        assert_eq!(web.len(), 1);
        assert_eq!(web[0].route.use_tool.as_deref(), Some("deepcrawl_search"));
        assert!(active_routes(&config, Some("Read")).unwrap().is_empty());
    }
}
