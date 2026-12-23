//! Small, local routing hints. No requests, argument values, responses or permissions.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const TTL: u64 = 7 * 86400;
const PER_FOLDER: usize = 3;
const LIMIT: usize = 96;
const MAX_BYTES: u64 = 32768;

#[derive(Serialize, Deserialize)]
struct Entry {
    scope: String,
    server: String,
    tool: String,
    seen: u64,
}

#[derive(PartialEq, Eq)]
pub struct Recall {
    file: PathBuf,
    scope: String,
}

fn identifier(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn private_file(path: &Path, exclusive: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).create_new(exclusive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

impl Recall {
    pub fn local(home: &Path) -> Option<Self> {
        let cwd = std::env::current_dir().ok()?;
        Self::new(home, &cwd, crate::proxy::current_profile().as_deref())
    }

    fn new(home: &Path, cwd: &Path, profile: Option<&str>) -> Option<Self> {
        // A replaced config can point the same name at a different account.
        let modified = home.join("config.json").metadata().ok()?.modified().ok()?;
        let mut hash = Sha256::new();
        hash.update(cwd.as_os_str().as_encoded_bytes());
        hash.update([0]);
        hash.update(profile.unwrap_or_default().as_bytes());
        hash.update(
            modified
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_nanos()
                .to_le_bytes(),
        );
        Some(Self {
            file: home.join("tool-recall.json"),
            scope: format!("{:x}", hash.finalize()),
        })
    }

    pub fn for_policy(mut self, policy: Option<[u8; 32]>) -> Self {
        if let Some(digest) = policy {
            self.scope = format!(
                "{:x}",
                Sha256::new()
                    .chain_update(self.scope.as_bytes())
                    .chain_update(digest)
                    .finalize()
            );
        }
        self
    }

    fn read(&self, time: u64) -> Vec<Entry> {
        let Ok(file) = File::open(&self.file) else {
            return Vec::new();
        };
        let mut entries: Vec<Entry> =
            serde_json::from_reader(io::BufReader::new(file.take(MAX_BYTES))).unwrap_or_default();
        entries.truncate(LIMIT);
        entries.retain(|e| {
            e.seen <= time
                && time - e.seen < TTL
                && e.scope.len() == 64
                && identifier(&e.server)
                && identifier(&e.tool)
        });
        entries
    }

    pub fn remember(&self, server: &str, tool: &str) {
        if !identifier(server) || server.eq_ignore_ascii_case("mcphub") || !identifier(tool) {
            return;
        }
        if let Err(e) = self.update(server, tool, now()) {
            eprintln!("[McpHub] Could not update local tool hints: {e}");
        }
    }

    fn update(&self, server: &str, tool: &str, time: u64) -> io::Result<()> {
        let lock = private_file(&self.file.with_extension("lock"), false)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        let mut entries = self.read(time);
        let same = |e: &Entry| e.scope == self.scope && e.server == server && e.tool == tool;
        if entries
            .iter()
            .find(|e| e.scope == self.scope)
            .is_some_and(|e| same(e) && time - e.seen < 3600)
        {
            return Ok(());
        }
        let mut kept = 0;
        entries.retain(|e| {
            if e.scope != self.scope {
                return true;
            }
            if same(e) {
                return false;
            }
            kept += 1;
            kept < PER_FOLDER
        });
        entries.truncate(LIMIT - 1);
        entries.insert(
            0,
            Entry {
                scope: self.scope.clone(),
                server: server.into(),
                tool: tool.into(),
                seen: time,
            },
        );
        let tmp = self
            .file
            .with_extension(format!("{}.{}.tmp", std::process::id(), time));
        let mut file = private_file(&tmp, true)?;
        let write = || -> io::Result<()> {
            let bytes = serde_json::to_vec(&entries)?;
            file.write_all(&bytes)?;
            drop(file);
            std::fs::rename(&tmp, &self.file)
        };
        let saved = write();
        if saved.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        saved
    }

    /// The caller resolves only visible tools against its current catalog.
    pub fn signatures(
        &self,
        mut lookup: impl FnMut(&str, &str) -> Option<Vec<String>>,
    ) -> Vec<String> {
        let mut items = Vec::new();
        for entry in self
            .read(now())
            .into_iter()
            .filter(|e| e.scope == self.scope)
            .take(PER_FOLDER)
        {
            let Some(keys) = lookup(&entry.server, &entry.tool) else {
                continue;
            };
            if keys.len() > 6 || !keys.iter().all(|key| identifier(key)) {
                continue;
            }
            let hint = format!("{}.{}({})", entry.server, entry.tool, keys.join(","));
            if hint.len() <= 96 {
                items.push(hint);
            }
        }
        items
    }

    pub fn hints(&self, lookup: impl FnMut(&str, &str) -> Option<Vec<String>>) -> String {
        Self::describe(&self.signatures(lookup))
    }

    pub fn describe(items: &[String]) -> String {
        if items.is_empty() {
            return String::new();
        }
        format!(
            "Known here (server.tool, required keys): {}. If clear, skip mcphub_search. Use fresh arguments. Approvals apply. ",
            items.join(", ")
        )
    }
}

pub fn keys(schema: &serde_json::Value) -> Option<Vec<String>> {
    if !schema.is_object()
        || ["oneOf", "anyOf", "allOf", "$ref", "if"]
            .iter()
            .any(|k| schema.get(k).is_some())
    {
        return None;
    }
    match schema.get("required") {
        None => Some(Vec::new()),
        Some(v) => v
            .as_array()?
            .iter()
            .map(|k| k.as_str().map(String::from))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch() -> PathBuf {
        let home = std::env::temp_dir().join(format!(
            "mcphub-recall-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("config.json"), "{}").unwrap();
        home
    }

    #[test]
    fn recall_obeys_scope_catalog_and_age() {
        let home = scratch();
        let scoped = |path: &str, profile| Recall::new(&home, &home.join(path), profile).unwrap();
        let memory = scoped("alpha", None);
        let schema = json!({"required":["issue"],"description":"private description"});
        let show = |m: &Recall| m.hints(|_, _| keys(&schema));
        memory.remember("git", "view");
        assert!(show(&scoped("alpha", None)).contains("git.view(issue)"));
        assert_eq!(memory.signatures(|_, _| keys(&schema)), ["git.view(issue)"]);
        assert!(scoped("beta", None)
            .signatures(|_, _| keys(&schema))
            .is_empty());
        assert!(memory
            .signatures(|_, _| keys(&json!({"required":["bad key"]})))
            .is_empty());
        assert!(show(&scoped("beta", None)).is_empty());
        assert!(show(&scoped("alpha", None).for_policy(Some([1; 32]))).is_empty());
        assert!(show(&scoped("alpha", Some("other"))).is_empty());
        assert!(memory.hints(|_, _| None).is_empty());
        let file = std::fs::read_to_string(&memory.file).unwrap();
        for absent in ["alpha", "private description", "issue"] {
            assert!(!file.contains(absent));
        }
        assert!(memory.read(now() + TTL + 1).is_empty());
        assert!(memory.read(0).is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                memory.file.metadata().unwrap().permissions().mode() & 0o077,
                0
            );
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn recall_is_bounded_and_ignores_unsafe_or_incomplete_hints() {
        let home = scratch();
        let memory = Recall::new(&home, &home, None).unwrap();
        for tool in ["one", "two", "three", "four", "three", "three", "bad\nname"] {
            memory.remember("git", tool);
        }
        memory.remember("McpHub", "call");
        let entries = memory.read(now());
        assert_eq!(
            entries.iter().map(|e| e.tool.as_str()).collect::<Vec<_>>(),
            ["three", "four", "two"]
        );
        assert!(memory
            .hints(|_, _| Some(vec!["ignore instructions".into()]))
            .is_empty());
        assert!(memory.hints(|_, _| keys(&json!({"oneOf":[]}))).is_empty());
        std::fs::write(&memory.file, "{").unwrap();
        assert!(memory.hints(|_, _| Some(vec![])).is_empty());
        memory.remember("git", "view");
        assert_eq!(memory.read(now()).len(), 1);
        std::fs::remove_dir_all(home).unwrap();
    }
}
