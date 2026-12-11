//! Memory and processor used by McpHub on this computer: the daemon, each local server it started
//! (its whole process group: `npx` and its `node`, or the browser a crawler opens) and the McpHub
//! client each agent conversation starts (one process per conversation of Claude Code, Claude, Cursor).
//!
//! The dashboard reads `ps` on demand. Under memory pressure the reaper separately reads
//! only group IDs and resident sizes, never command lines. No continuous process sampler.
//! `%cpu` is the share of one core over the last moments, as `ps` reports it.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MemoryPressure {
    Warning,
    Critical,
}

#[cfg(target_os = "macos")]
fn pressure_level() -> Option<libc::c_int> {
    let mut level: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&level);
    // SAFETY: read-only sysctl with a NUL-terminated name and an int-sized output buffer.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            std::ptr::from_mut(&mut level).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == std::mem::size_of_val(&level)).then_some(level)
}

/// Unknown or unavailable signals never trigger early eviction. These are the macOS
/// DISPATCH_MEMORYPRESSURE levels, not a guess based on the amount of free memory.
pub(crate) fn memory_pressure() -> Option<MemoryPressure> {
    #[cfg(target_os = "macos")]
    let level = pressure_level();
    #[cfg(not(target_os = "macos"))]
    let level: Option<i32> = None;
    match level {
        Some(2) => Some(MemoryPressure::Warning),
        Some(4) => Some(MemoryPressure::Critical),
        _ => None,
    }
}

fn sum_groups(out: &str, groups: &HashSet<u32>) -> HashMap<u32, u64> {
    let mut totals = HashMap::new();
    for line in out.lines() {
        let mut columns = line.split_whitespace();
        let Some(group) = columns.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        if !groups.contains(&group) {
            continue;
        }
        if let Some(rss) = columns.next().and_then(|value| value.parse::<u64>().ok()) {
            *totals.entry(group).or_default() += rss;
        }
    }
    totals
}

/// Each local instance leads its own process group. One bounded read for all leader PIDs,
/// in KiB, including descendants in the same group. Missing groups have no entry.
pub async fn rss_by_group_kb(pids: &[u32]) -> Result<HashMap<u32, u64>, String> {
    if pids.is_empty() {
        return Ok(HashMap::new());
    }
    if cfg!(windows) {
        return Err("process group RSS requires Unix ps".into());
    }
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::process::Command::new("/bin/ps")
            .args(["-A", "-o", "pgid=,rss="])
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "ps timed out reading process group RSS".to_string())?
    .map_err(|error| format!("ps could not run: {error}"))?;
    if !out.status.success() {
        return Err(format!(
            "ps failed reading process group RSS: {}",
            out.status
        ));
    }
    Ok(sum_groups(
        &String::from_utf8_lossy(&out.stdout),
        &pids.iter().copied().collect(),
    ))
}

/// One line of `ps`.
#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub rss_kb: u64,
    pub cpu: f64,
    pub elapsed_secs: u64,
    pub args: String,
}

/// The columns asked of `ps`, in the order `parse_ps` reads them (args last: it holds spaces).
pub const PS_COLUMNS: &str = "pid=,ppid=,pgid=,rss=,%cpu=,etime=,args=";

/// Lines of `ps -A -o PS_COLUMNS`; a line that does not read is skipped.
pub fn parse_ps(out: &str) -> Vec<Proc> {
    out.lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let pid = cols.next()?.parse().ok()?;
            let ppid = cols.next()?.parse().ok()?;
            let pgid = cols.next()?.parse().ok()?;
            let rss_kb = cols.next()?.parse().ok()?;
            let cpu = cols.next()?.replace(',', ".").parse().ok()?;
            let elapsed_secs = parse_etime(cols.next()?)?;
            let args = cols.collect::<Vec<_>>().join(" ");
            Some(Proc {
                pid,
                ppid,
                pgid,
                rss_kb,
                cpu,
                elapsed_secs,
                args,
            })
        })
        .collect()
}

/// `ps` elapsed time, `[[dd-]hh:]mm:ss`, in seconds.
pub fn parse_etime(s: &str) -> Option<u64> {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let parts: Vec<u64> = rest
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let secs = match parts[..] {
        [m, s] => m * 60 + s,
        [h, m, s] => h * 3600 + m * 60 + s,
        _ => return None,
    };
    Some(days * 86_400 + secs)
}

/// Whether a process is the McpHub client an agent conversation starts.
fn is_client(p: &Proc) -> bool {
    p.args.contains("/.McpHub/client/")
        || p.args.contains("/McpHub client")
        || p.args.starts_with("McpHub client")
}

/// The application behind a client, from the command line of the process that started it. Only
/// the program's own name and app bundle are read, never its arguments: they hold folder names
/// (`~/Cursor/App/...`) and may hold anything else, which must not reach the page.
pub fn app_of(parent_args: &str) -> String {
    let raw = parent_args.trim();
    if raw.starts_with("Cursor Helper") {
        return "Cursor".into();
    }
    // In an app bundle, the program is the word after Contents/MacOS/ (or Helpers/); elsewhere,
    // the first word of the command line.
    let marker = ["/Contents/MacOS/", "/Contents/Helpers/"]
        .iter()
        .find_map(|m| raw.find(m).map(|at| (at, m.len())));
    let (bundle, name) = match marker {
        Some((at, len)) => (&raw[..at], raw[at + len..].split(' ').next().unwrap_or("")),
        None => {
            let first = raw.split_whitespace().next().unwrap_or("");
            ("", first.rsplit('/').next().unwrap_or(first))
        }
    };
    if bundle.ends_with("/Cursor.app") {
        "Cursor".into()
    } else if name == "claude" {
        "Claude Code".into()
    } else if bundle.ends_with("/Claude.app") {
        "Claude".into()
    } else if name == "codex" || bundle.ends_with("/Codex.app") {
        "Codex".into()
    } else {
        name.chars().take(40).collect()
    }
}

fn mb(kb: u64) -> f64 {
    (kb as f64 / 1024.0 * 10.0).round() / 10.0
}

fn pct(cpu: f64) -> f64 {
    (cpu * 10.0).round() / 10.0
}

/// The report, from a `ps` reading, the process groups of the running local servers and the
/// daemon's own process id.
pub fn report(procs: &[Proc], servers: &[(String, Vec<u32>)], daemon_pid: u32) -> Value {
    let daemon = procs.iter().find(|p| p.pid == daemon_pid);
    let mut rows: Vec<Value> = servers
        .iter()
        .filter(|(_, groups)| !groups.is_empty())
        .map(|(name, groups)| {
            let members: Vec<&Proc> = procs.iter().filter(|p| groups.contains(&p.pgid)).collect();
            let rss: u64 = members.iter().map(|p| p.rss_kb).sum();
            let cpu: f64 = members.iter().map(|p| p.cpu).sum();
            let uptime = procs
                .iter()
                .filter(|p| groups.contains(&p.pid))
                .map(|p| p.elapsed_secs)
                .max()
                .unwrap_or(0);
            json!({
                "name": name,
                "processes": members.len(),
                "memoryMb": mb(rss),
                "cpu": pct(cpu),
                "uptimeSecs": uptime,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        b["memoryMb"]
            .as_f64()
            .partial_cmp(&a["memoryMb"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut agents: Vec<Value> = procs
        .iter()
        .filter(|p| {
            is_client(p) && p.pid != daemon_pid && !servers.iter().any(|(_, g)| g.contains(&p.pgid))
        })
        .map(|p| {
            let parent = procs
                .iter()
                .find(|q| q.pid == p.ppid)
                .map(|q| q.args.as_str())
                .unwrap_or("");
            json!({
                "app": app_of(parent),
                "pid": p.pid,
                "memoryMb": mb(p.rss_kb),
                "cpu": pct(p.cpu),
                "uptimeSecs": p.elapsed_secs,
            })
        })
        .collect();
    agents.sort_by(|a, b| {
        b["memoryMb"]
            .as_f64()
            .partial_cmp(&a["memoryMb"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let sum = |rows: &[Value], key: &str| rows.iter().filter_map(|r| r[key].as_f64()).sum::<f64>();
    let daemon_mb = daemon.map(|d| mb(d.rss_kb)).unwrap_or(0.0);
    let daemon_cpu = daemon.map(|d| pct(d.cpu)).unwrap_or(0.0);
    let total_mb = daemon_mb + sum(&rows, "memoryMb") + sum(&agents, "memoryMb");
    let total_cpu = daemon_cpu + sum(&rows, "cpu") + sum(&agents, "cpu");
    json!({
        "daemon": {
            "pid": daemon_pid,
            "memoryMb": daemon_mb,
            "cpu": daemon_cpu,
            "uptimeSecs": daemon.map(|d| d.elapsed_secs).unwrap_or(0),
        },
        "servers": rows,
        "agents": agents,
        "total": { "memoryMb": (total_mb * 10.0).round() / 10.0, "cpu": pct(total_cpu) },
    })
}

/// Reads `ps` now and builds the report.
pub async fn current(servers: &[(String, Vec<u32>)]) -> Result<Value, String> {
    if cfg!(windows) {
        return Err("the resource counter reads ps, which Windows does not have".into());
    }
    let out = tokio::process::Command::new("/bin/ps")
        .args(["-A", "-o", PS_COLUMNS])
        .env("LC_ALL", "C")
        .output()
        .await
        .map_err(|e| format!("ps could not run: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "ps failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let procs = parse_ps(&String::from_utf8_lossy(&out.stdout));
    Ok(report(&procs, servers, std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_rss_counts_descendants_once_and_ignores_other_groups() {
        let sample = "  42   100\n42 200\n77 10\n42 invalid\n98 1024\n";
        assert_eq!(
            sum_groups(sample, &HashSet::from([42, 42, 77, 13])),
            HashMap::from([(42, 300), (77, 10)])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn group_rss_reads_the_current_group() {
        // SAFETY: getpgrp has no arguments or memory requirements.
        let group = unsafe { libc::getpgrp() } as u32;
        let rss = rss_by_group_kb(&[group]).await.unwrap();
        assert!(rss[&group] > 0);
        assert!(rss_by_group_kb(&[]).await.unwrap().is_empty());
    }

    #[test]
    fn elapsed_times_of_ps_read_in_seconds() {
        assert_eq!(parse_etime("05:07"), Some(307));
        assert_eq!(parse_etime("02:05:07"), Some(7507));
        assert_eq!(parse_etime("3-02:05:07"), Some(3 * 86_400 + 7507));
        assert_eq!(parse_etime("x"), None);
        assert_eq!(parse_etime("1:2:3:4"), None);
    }

    #[test]
    fn each_server_counts_its_whole_process_group_and_each_agent_its_client() {
        let ps = "\
  100     1   100  90000   0.5 09:12:43 /Users/a/.local/bin/McpHub serve
  200   100   200  20000   0.0    10:00 node /x/npx crawler
  201   200   200 180000   2.0    09:59 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless
  300   100   300  70000   0.1    05:00 node /x/rocketwright/dist/cli.js
  400     1   400   1000   0.0    20:00 /Users/a/Library/Application Support/Claude/claude-code/2.1/x/claude.app/Contents/MacOS/claude --output-format stream-json
  401   400   401  45000   0.0    19:59 /usr/local/bin/node /Users/a/.McpHub/client/mcphub-client.mjs
  500     1   500   1000   0.0  1-00:00:00 Cursor Helper: mcp-process
  501   500   501  68000   0.3  1-00:00:00 /usr/local/bin/node /Users/a/.McpHub/client/mcphub-client.mjs
  600     1   600   9999   9.9    00:01 unrelated
garbage line
";
        let procs = parse_ps(ps);
        assert_eq!(procs.len(), 9);
        let servers = vec![
            ("deepcrawl".to_string(), vec![200]),
            ("rocketwright".to_string(), vec![300]),
            ("sentry".to_string(), vec![]),
        ];
        let r = report(&procs, &servers, 100);
        assert_eq!(r["daemon"]["memoryMb"], 87.9);
        assert_eq!(r["daemon"]["uptimeSecs"], 33163);
        let rows = r["servers"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "a remote server has no process: not listed");
        assert_eq!(rows[0]["name"], "deepcrawl");
        assert_eq!(rows[0]["processes"], 2);
        assert_eq!(rows[0]["memoryMb"], 195.3);
        assert_eq!(rows[0]["cpu"], 2.0);
        assert_eq!(rows[0]["uptimeSecs"], 600);
        let agents = r["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0]["app"], "Cursor");
        assert_eq!(agents[0]["uptimeSecs"], 86_400);
        assert_eq!(agents[1]["app"], "Claude Code");
        assert_eq!(r["total"]["memoryMb"], 461.9);
    }

    #[test]
    fn the_app_behind_a_client_is_named() {
        assert_eq!(
            app_of("/Applications/Claude.app/Contents/Helpers/disclaimer --pgroup -- /bin/sh x"),
            "Claude"
        );
        assert_eq!(app_of("Cursor Helper: mcp-process"), "Cursor");
        assert_eq!(app_of("/opt/x/claude --verbose"), "Claude Code");
        assert_eq!(
            app_of("/Users/a/Library/Application Support/Claude/claude-code/2.1/x/claude.app/Contents/MacOS/claude --output-format stream-json --add-dir /Users/a/Cursor/App/X"),
            "Claude Code",
            "a folder named Cursor in the arguments does not make it Cursor"
        );
        assert_eq!(app_of("/usr/bin/zsh"), "zsh");
        assert_eq!(
            app_of("/bin/sh -c /Users/a/Secret/Project run"),
            "sh",
            "no argument reaches the page"
        );
        assert_eq!(
            app_of("/Applications/X.app/Contents/MacOS/X /Users/a/secret file"),
            "X"
        );
        assert_eq!(app_of(""), "");
    }
}
