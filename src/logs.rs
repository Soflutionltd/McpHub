use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;
use std::thread;
use std::time::Duration;

use crate::redaction::redact_text;

/// Maximum size of `mcphub.log` before copy-truncate rotation into `mcphub.log.1`.
/// Keeps at most ~10 MB on disk (current file + one backup) without breaking launchd's
/// open stderr descriptor.
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// How often the daemon checks `mcphub.log` for rotation.
const ROTATION_CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Copy-truncates `log_path` into `<log_path>.1` when its size exceeds `max_bytes`.
/// Truncating in place preserves the inode so a service supervisor (launchd/systemd)
/// writing through an already-open `O_APPEND` file descriptor keeps writing cleanly.
/// Returns `true` when rotation happened.
pub fn rotate_if_needed(log_path: &Path, max_bytes: u64) -> bool {
    let Ok(meta) = fs::metadata(log_path) else {
        return false;
    };
    if meta.len() <= max_bytes {
        return false;
    }

    let mut backup_os = log_path.as_os_str().to_os_string();
    backup_os.push(".1");
    let backup_path = std::path::PathBuf::from(backup_os);

    let mut tmp_os = log_path.as_os_str().to_os_string();
    tmp_os.push(".1.tmp");
    let tmp_path = std::path::PathBuf::from(tmp_os);

    if fs::copy(log_path, &tmp_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    if fs::rename(&tmp_path, &backup_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }

    if let Ok(file) = OpenOptions::new().write(true).open(log_path) {
        let _ = file.set_len(0);
    }
    true
}

/// Rotates `mcphub.log` at daemon startup and checks periodically in the background.
pub fn spawn_rotation_task() {
    let log_path = crate::instance::hub_dir().join("mcphub.log");
    rotate_if_needed(&log_path, MAX_LOG_BYTES);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(ROTATION_CHECK_INTERVAL);
        // First tick fires immediately; startup already rotated.
        interval.tick().await;
        loop {
            interval.tick().await;
            let path = log_path.clone();
            let _ = tokio::task::spawn_blocking(move || rotate_if_needed(&path, MAX_LOG_BYTES))
                .await;
        }
    });
}

pub fn run(server_filter: Option<&str>, level_filter: Option<&str>) {
    let log_path = crate::instance::hub_dir().join("mcphub.log");
    if !log_path.exists() {
        eprintln!("Log file not found at {}", log_path.display());
        return;
    }

    let file = File::open(&log_path).expect("Could not open log file");
    let mut reader = BufReader::new(file);

    // Seek to the end for a `tail -f` equivalent
    let mut pos = reader.seek(SeekFrom::End(0)).unwrap();

    println!("Tailing logs from {}...", log_path.display());
    if let Some(srv) = server_filter {
        println!("  Filter server: {}", srv);
    }
    if let Some(lvl) = level_filter {
        println!("  Filter level: {}", lvl);
    }

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => {
                // EOF — check if the file was copy-truncated by rotation
                thread::sleep(Duration::from_millis(100));
                if fs::metadata(&log_path).is_ok_and(|m| m.len() < pos) {
                    pos = 0;
                }
                reader.seek(SeekFrom::Start(pos)).unwrap();
            }
            Ok(len) => {
                pos += len as u64;
                let line_trim = line.trim();

                // Filtering
                let mut show = true;
                if let Some(srv) = server_filter {
                    if !line_trim.contains(&format!("[{}]", srv)) && !line_trim.contains(srv) {
                        show = false;
                    }
                }
                if let Some(lvl) = level_filter {
                    let lvl_upper = lvl.to_uppercase();
                    if !line_trim.contains(&format!("[{}]", lvl_upper)) && !line_trim.contains(lvl)
                    {
                        show = false;
                    }
                }

                if show && !line_trim.is_empty() {
                    println!("{}", redact_text(line_trim));
                }
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(100));
                reader.seek(SeekFrom::Start(pos)).unwrap();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mcphub-{name}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rotate_if_needed_leaves_small_log_alone() {
        let dir = temp_dir("logs-small");
        let log = dir.join("mcphub.log");
        fs::write(&log, "hello\n").unwrap();
        assert!(!rotate_if_needed(&log, 1024));
        assert!(!dir.join("mcphub.log.1").exists());
        assert_eq!(fs::read_to_string(&log).unwrap(), "hello\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_if_needed_copy_truncates_and_keeps_one_backup() {
        let dir = temp_dir("logs-rotate");
        let log = dir.join("mcphub.log");
        let first = "a".repeat(200);
        fs::write(&log, &first).unwrap();

        assert!(rotate_if_needed(&log, 100));
        assert_eq!(fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(fs::read_to_string(dir.join("mcphub.log.1")).unwrap(), first);

        let second = "b".repeat(150);
        fs::write(&log, &second).unwrap();
        assert!(rotate_if_needed(&log, 100));
        assert_eq!(fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(
            fs::read_to_string(dir.join("mcphub.log.1")).unwrap(),
            second
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
