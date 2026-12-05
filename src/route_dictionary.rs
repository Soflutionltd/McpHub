//! What an agent's built-in call is trying to do, in the words a server would use.
//!
//! The route guard reads a Bash command (`xcrun simctl io booted screenshot`), a URL a command
//! fetches (`curl https://api.stripe.com/...`), a web search or a page fetch, and turns it into a
//! need ("iOS simulator screenshot", "Stripe", "web search"). McpHub's own search then says
//! whether a connected server does that job. No entry names a server: the same table serves any
//! catalog, and a need no server answers changes nothing.

use std::sync::{LazyLock, OnceLock};

use regex::Regex;

/// How far the guard may go on an entry's need when a server answers it well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// The call may be refused once, naming the server (the agent can run it again).
    Refuse,
    /// The call goes through, with a note naming the server: the command often has a plain
    /// local purpose (`curl` on any URL, a page fetch).
    Hint,
}

/// A need read from a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    /// Stable name of the entry that read it: what "warned once" remembers.
    pub key: &'static str,
    /// Words for McpHub's search.
    pub query: &'static str,
    pub reach: Reach,
}

struct Entry {
    key: &'static str,
    /// Leading program names that can match `pattern` (empty for host patterns). Used to skip
    /// compiling irrelevant regexes on every short-lived `McpHub hook` process.
    programs: &'static [&'static str],
    /// Matched from the start of one command (as the route guard reads it: prefixes removed,
    /// program reduced to its name).
    pattern: &'static str,
    query: &'static str,
    reach: Reach,
}

const fn entry(
    key: &'static str,
    programs: &'static [&'static str],
    pattern: &'static str,
    query: &'static str,
    reach: Reach,
) -> Entry {
    Entry {
        key,
        programs,
        pattern,
        query,
        reach,
    }
}

use Reach::{Hint, Refuse};

/// Commands, most specific first: the first entry that matches a command gives its need.
const COMMANDS: &[Entry] = &[
    // Mobile simulators and emulators.
    entry(
        "simctl-screenshot",
        &["xcrun"],
        r"^xcrun\s+simctl\s+io\s+\S+\s+(screenshot|recordVideo)\b",
        "iOS simulator screenshot",
        Refuse,
    ),
    entry(
        "simctl-launch",
        &["xcrun"],
        r"^xcrun\s+simctl\s+(launch|install|openurl|terminate)\b",
        "iOS simulator launch app",
        Refuse,
    ),
    entry(
        "simctl",
        &["xcrun"],
        r"^xcrun\s+simctl\b",
        "iOS simulator",
        Refuse,
    ),
    entry(
        "adb-input",
        &["adb"],
        r"^adb\b.*\binput\s+(tap|swipe|text|keyevent)\b",
        "Android emulator tap",
        Refuse,
    ),
    entry(
        "adb-screencap",
        &["adb"],
        r"^adb\b.*\b(screencap|screenrecord)\b",
        "Android emulator screenshot",
        Refuse,
    ),
    // Browsers driven by hand.
    entry(
        "cdp",
        &["curl", "wget", "http"],
        r"^(curl|wget|http)\b.*(127\.0\.0\.1|localhost):9222",
        "browser open page click",
        Refuse,
    ),
    entry(
        "cdp-script",
        &["node", "python", "python3", "deno", "bun"],
        r"^(node|python3?|deno|bun)\b.*(connectOverCDP|connect_over_cdp|remote-debugging-port)",
        "browser open page click",
        Refuse,
    ),
    entry(
        "browser-cli",
        &["playwright", "puppeteer"],
        r"^(playwright|puppeteer)\s+(open|codegen|screenshot|pdf)\b",
        "browser open page screenshot",
        Refuse,
    ),
    entry(
        "open-browser",
        &["open"],
        r"^open\s+(-[a-zA-Z]+\s+)*-a\s+.*(Google Chrome|Brave|Safari|Chromium|Arc|Firefox|Microsoft Edge)",
        "browser open page",
        Refuse,
    ),
    entry(
        "open-url",
        &["open"],
        r#"^open\s+(-[a-zA-Z]+\s+)*['"]?https?://"#,
        "browser open page",
        Hint,
    ),
    entry(
        "osascript-browser",
        &["osascript"],
        r"^osascript\b.*(Google Chrome|Brave|Safari|Arc|Chromium)",
        "browser open page click",
        Refuse,
    ),
    // Web performance.
    entry(
        "lighthouse",
        &["lighthouse"],
        r"^lighthouse\b",
        "Lighthouse performance audit",
        Refuse,
    ),
    // Dependencies.
    entry(
        "deps-outdated",
        &["npm", "pnpm", "yarn", "bun"],
        r"^(npm|pnpm|yarn|bun)\s+outdated\b",
        "outdated dependencies",
        Refuse,
    ),
    entry(
        "deps-audit",
        &["npm", "pnpm", "yarn", "bun"],
        r"^(npm|pnpm|yarn|bun)\s+audit\b",
        "dependency vulnerabilities audit",
        Refuse,
    ),
    entry(
        "ncu",
        &["npm-check-updates", "ncu"],
        r"^(npm-check-updates|ncu)\b",
        "outdated dependencies",
        Refuse,
    ),
    entry(
        "cargo-deps",
        &["cargo"],
        r"^cargo\s+(outdated|audit)\b",
        "outdated dependencies vulnerabilities audit",
        Refuse,
    ),
    entry(
        "pub-outdated",
        &["flutter", "dart"],
        r"^(flutter|dart)\s+pub\s+outdated\b",
        "outdated dependencies",
        Refuse,
    ),
    entry(
        "pip-outdated",
        &["pip", "pip3"],
        r"^pip3?\s+list\b.*--outdated",
        "outdated dependencies",
        Refuse,
    ),
    entry(
        "secrets-scan",
        &["gitleaks", "trufflehog"],
        r"^(gitleaks|trufflehog)\b",
        "secrets scan",
        Refuse,
    ),
    entry(
        "licenses",
        &["license-checker", "licensee"],
        r"^(license-checker|licensee)\b",
        "dependency licenses",
        Refuse,
    ),
    // PDF.
    entry(
        "pdf-merge",
        &[
            "qpdf",
            "pdfunite",
            "pdftk",
            "pdfjam",
            "pdfseparate",
            "mutool",
        ],
        r"^(qpdf|pdfunite|pdftk|pdfjam|pdfseparate|mutool)\b",
        "PDF merge split pages",
        Refuse,
    ),
    entry(
        "pdf-text",
        &["pdftotext"],
        r"^pdftotext\b",
        "PDF read text",
        Refuse,
    ),
    entry("pdf-ocr", &["ocrmypdf"], r"^ocrmypdf\b", "PDF OCR", Refuse),
    entry(
        "pdf-gs",
        &["gs"],
        r"^gs\b.*-sDEVICE=pdfwrite",
        "PDF compress",
        Refuse,
    ),
    // Video and audio.
    entry(
        "video-download",
        &["yt-dlp", "youtube-dl"],
        r"^(yt-dlp|youtube-dl)\b",
        "video download",
        Refuse,
    ),
    entry(
        "transcribe",
        &["whisper"],
        r"^whisper\b",
        "transcribe video audio",
        Refuse,
    ),
    entry(
        "video-probe",
        &["ffprobe"],
        r"^ffprobe\b",
        "video analyze",
        Refuse,
    ),
    // Hosted services through their own CLI.
    entry(
        "cloudflare-deploy",
        &["wrangler"],
        r"^wrangler\s+(deploy|publish|rollback|deployments|versions|pages\s+(deploy|publish|deployment))\b",
        "Cloudflare deploy",
        Refuse,
    ),
    entry(
        "cloudflare-storage",
        &["wrangler"],
        r"^wrangler\s+(kv|r2|d1|secret)\b",
        "Cloudflare KV R2 D1 secrets",
        Refuse,
    ),
    entry(
        "supabase-cli",
        &["supabase"],
        r"^supabase\s+(db|migration|functions|secrets|projects)\b",
        "Supabase database tables SQL",
        Refuse,
    ),
    entry(
        "stripe-cli",
        &["stripe"],
        r"^stripe\s+(get|post|delete|customers|charges|subscriptions|prices|products|invoices|payment_intents)\b",
        "Stripe",
        Refuse,
    ),
    entry(
        "sentry-cli",
        &["sentry-cli"],
        r"^sentry-cli\s+(issues|events|releases)\b",
        "Sentry issues errors",
        Refuse,
    ),
];

/// Hosts a command line fetches (`curl`, `wget`, `http`, `xh`), most specific first.
const HOSTS: &[Entry] = &[
    entry("host-stripe", &[], r"api\.stripe\.com", "Stripe", Refuse),
    entry(
        "host-cloudflare",
        &[],
        r"api\.cloudflare\.com",
        "Cloudflare account Workers DNS",
        Refuse,
    ),
    entry(
        "host-supabase",
        &[],
        r"(api\.supabase\.com|\.supabase\.co/(rest|storage|auth))",
        "Supabase database tables SQL",
        Refuse,
    ),
    entry(
        "host-github",
        &[],
        r"api\.github\.com",
        "GitHub repositories issues pull requests",
        Refuse,
    ),
    entry(
        "host-sentry",
        &[],
        r"sentry\.io/api",
        "Sentry issues errors",
        Refuse,
    ),
    entry(
        "host-notion",
        &[],
        r"api\.notion\.com",
        "Notion pages databases",
        Refuse,
    ),
    entry(
        "host-huggingface",
        &[],
        r"huggingface\.co/api",
        "Hugging Face models datasets",
        Refuse,
    ),
    entry(
        "host-resend",
        &[],
        r"api\.resend\.com",
        "send email",
        Refuse,
    ),
    entry(
        "host-revenuecat",
        &[],
        r"api\.revenuecat\.com",
        "RevenueCat subscriptions",
        Refuse,
    ),
    entry(
        "host-pagespeed",
        &[],
        r"(pagespeedonline\.googleapis\.com|pagespeed\.web\.dev)",
        "Lighthouse performance audit",
        Refuse,
    ),
    entry(
        "host-npm",
        &[],
        r"registry\.(npmjs\.org|yarnpkg\.com)",
        "package versions documentation",
        Hint,
    ),
];

const FETCHER_PROGRAMS: &[&str] = &["curl", "wget", "http", "https", "xh"];

struct Compiled {
    entry: &'static Entry,
    pattern: OnceLock<Regex>,
}

impl Compiled {
    fn regex(&self) -> &Regex {
        self.pattern
            .get_or_init(|| Regex::new(self.entry.pattern).expect("dictionary pattern"))
    }
}

fn slots(entries: &'static [Entry]) -> Vec<Compiled> {
    entries
        .iter()
        .map(|entry| Compiled {
            entry,
            pattern: OnceLock::new(),
        })
        .collect()
}

static COMPILED_COMMANDS: LazyLock<Vec<Compiled>> = LazyLock::new(|| slots(COMMANDS));
static COMPILED_HOSTS: LazyLock<Vec<Compiled>> = LazyLock::new(|| slots(HOSTS));
/// Any URL a fetcher reads, with its host (an IPv6 literal reads as `[`).
static ANY_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://([^\s/:'"]+)"#).expect("url"));

fn leading_program(command: &str) -> &str {
    command
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .next()
        .unwrap_or("")
}

fn need(c: &Compiled) -> Need {
    Need {
        key: c.entry.key,
        query: c.entry.query,
        reach: c.entry.reach,
    }
}

/// The need of one command, read from its start (as `route_guard` reads Bash lines).
pub fn command_need(command: &str) -> Option<Need> {
    let program = leading_program(command);
    if program.is_empty() {
        return None;
    }
    if let Some(found) = COMPILED_COMMANDS
        .iter()
        .filter(|c| c.entry.programs.contains(&program))
        .find(|c| c.regex().is_match(command))
    {
        return Some(need(found));
    }
    if !FETCHER_PROGRAMS.contains(&program) {
        return None;
    }
    if let Some(found) = COMPILED_HOSTS.iter().find(|c| c.regex().is_match(command)) {
        return Some(need(found));
    }
    // Any other remote page: worth a note only (an agent fetches many URLs for good reasons).
    let remote = ANY_URL.captures_iter(command).any(|c| {
        let host = c[1].to_ascii_lowercase();
        !matches!(host.as_str(), "127.0.0.1" | "localhost" | "0.0.0.0" | "[")
            && !host.ends_with(".localhost")
            && !host.ends_with(".test")
    });
    remote.then_some(Need {
        key: "host-any",
        query: "read web page",
        reach: Hint,
    })
}

/// The need of a built-in tool that is not a shell: a web search, a page fetch.
pub fn tool_need(tool: &str) -> Option<Need> {
    match tool {
        "WebSearch" => Some(Need {
            key: "web-search",
            query: "web search",
            reach: Refuse,
        }),
        "WebFetch" => Some(Need {
            key: "web-fetch",
            query: "read web page",
            reach: Hint,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(command: &str) -> Option<&'static str> {
        command_need(command).map(|n| n.key)
    }

    #[test]
    fn every_pattern_compiles() {
        assert_eq!(COMPILED_COMMANDS.len(), COMMANDS.len());
        for c in COMPILED_COMMANDS.iter() {
            assert!(!c.entry.programs.is_empty(), "{}", c.entry.key);
            let _ = c.regex();
        }
        assert_eq!(COMPILED_HOSTS.len(), HOSTS.len());
        for c in COMPILED_HOSTS.iter() {
            let _ = c.regex();
        }
    }

    #[test]
    fn commands_read_as_needs() {
        assert_eq!(
            key("xcrun simctl io booted screenshot /tmp/a.png"),
            Some("simctl-screenshot")
        );
        assert_eq!(
            key("xcrun simctl launch booted com.example.app"),
            Some("simctl-launch")
        );
        assert_eq!(key("xcrun simctl list devices"), Some("simctl"));
        assert_eq!(key("adb shell input tap 100 200"), Some("adb-input"));
        assert_eq!(key("npm outdated --json"), Some("deps-outdated"));
        assert_eq!(key("pnpm audit --prod"), Some("deps-audit"));
        assert_eq!(
            key("qpdf --empty --pages a.pdf b.pdf -- out.pdf"),
            Some("pdf-merge")
        );
        assert_eq!(key("ffprobe -v error demo.mp4"), Some("video-probe"));
        assert_eq!(
            key("lighthouse https://example.com --output json"),
            Some("lighthouse")
        );
        assert_eq!(key("wrangler deploy"), Some("cloudflare-deploy"));
        assert_eq!(
            key("wrangler kv key list --binding X"),
            Some("cloudflare-storage")
        );
    }

    #[test]
    fn fetched_hosts_read_as_needs() {
        assert_eq!(
            key("curl -s https://api.stripe.com/v1/invoices"),
            Some("host-stripe")
        );
        assert_eq!(
            key("curl https://abc.supabase.co/rest/v1/users"),
            Some("host-supabase")
        );
        assert_eq!(
            key("curl -s http://127.0.0.1:9222/json/version"),
            Some("cdp")
        );
        let any = command_need("curl -sL https://example.com/page").expect("a page");
        assert_eq!((any.key, any.reach), ("host-any", Reach::Hint));
    }

    #[test]
    fn plain_local_work_reads_as_nothing() {
        for command in [
            "ls -la",
            "git status",
            "cargo build --release",
            "npm install",
            "npm run build",
            "ffmpeg -i in.mov -c:v libx265 out.mp4",
            "curl -s http://localhost:5173/",
            "curl http://127.0.0.1:24680/api/status",
            "curl https://myapp.test/api",
            "python3 script.py",
            "open .",
            "wrangler dev",
        ] {
            assert_eq!(key(command), None, "{command}");
        }
    }

    #[test]
    fn built_in_tools_read_as_needs() {
        assert_eq!(tool_need("WebSearch").map(|n| n.reach), Some(Reach::Refuse));
        assert_eq!(tool_need("WebFetch").map(|n| n.reach), Some(Reach::Hint));
        assert_eq!(tool_need("Read"), None);
    }
}
