//! Moves a running conversation onto a new McpHub binary on Unix.
//!
//! Each conversation keeps its own `McpHub client` process for as long as it
//! is open. Without this module an update left those processes on the old
//! code (their checks, their bugs) until the conversation was closed. Now the
//! client watches its own executable: once it has been replaced, and while no
//! call is in progress, it `exec`s the new binary in place. The process keeps
//! its pid and its stdin/stdout pipes, so the agent sees nothing: the new code
//! replays the conversation's `initialize` request to itself (its answer is not
//! written out) and reads on from where the old one stopped.
//!
//! Nothing read from stdin may be lost on the way. Stdin is therefore read
//! without blocking (no read is pending in a helper thread when `exec`
//! happens) and handed to rmcp one whole line at a time, so every byte that
//! has left the kernel is either a message rmcp already received or a byte
//! still in [`InputBuffer`], which goes to the new process in the handover
//! file.

use std::collections::HashSet;
#[cfg(any(unix, test))]
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::{
    io,
    os::fd::{AsRawFd, RawFd},
    path::{Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use rmcp::model::{JsonRpcMessage, RequestId};
use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::RoleServer;
#[cfg(any(unix, test))]
use serde_json::json;
use serde_json::Value;
#[cfg(unix)]
use tokio::io::{unix::AsyncFd, AsyncRead, ReadBuf};

/// Environment variable naming the handover file of a relaunched client.
#[cfg(unix)]
pub const RESUME_FILE_ENV: &str = "MCPHUB_RESUME_FILE";
/// Set to `0` to keep a client on the binary it started with.
#[cfg(unix)]
pub const RELAUNCH_ENV: &str = "MCPHUB_CLIENT_RELAUNCH";

#[cfg(unix)]
const CHECK_INTERVAL: Duration = Duration::from_secs(3);
/// A binary younger than this may still be being written.
#[cfg(unix)]
const SETTLE_TIME: Duration = Duration::from_secs(2);
#[cfg(unix)]
const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(unix)]
const READ_CHUNK: usize = 64 * 1024;

const SUBSCRIPTIONS_LISTEN: &str = "subscriptions/listen";

#[cfg(unix)]
fn log_line(message: &str) {
    eprintln!("[McpHub client] {message}");
}

/// Bytes read from stdin and not yet handed to rmcp.
#[cfg(any(unix, test))]
#[derive(Default)]
pub struct InputBuffer {
    bytes: Vec<u8>,
    /// Bytes of the line being handed out that rmcp has not taken yet.
    /// While it is not zero the line is split between rmcp and this buffer.
    delivering: usize,
    eof: bool,
}

/// What one client knows about its conversation, shared by the stdin reader,
/// the transport and the relaunch watcher.
pub struct RelaunchState {
    #[cfg(any(unix, test))]
    input: Mutex<InputBuffer>,
    in_flight: Mutex<HashSet<String>>,
    sends: AtomicUsize,
    initialize: Mutex<Option<Value>>,
    initialized: AtomicBool,
}

impl RelaunchState {
    #[cfg(any(unix, test))]
    pub fn new(pending_input: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            input: Mutex::new(InputBuffer {
                bytes: pending_input,
                delivering: 0,
                eof: false,
            }),
            in_flight: Mutex::new(HashSet::new()),
            sends: AtomicUsize::new(0),
            initialize: Mutex::new(None),
            initialized: AtomicBool::new(false),
        })
    }

    /// Records a message received from the agent.
    pub fn on_receive(&self, msg: &RxJsonRpcMessage<RoleServer>) {
        match msg {
            JsonRpcMessage::Request(request) => {
                let Ok(value) = serde_json::to_value(msg) else {
                    return;
                };
                let method = value
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if method == "initialize" {
                    *lock(&self.initialize) = Some(value.clone());
                }
                // A listen request stays open for the whole conversation: it does not hold
                // a relaunch back (the agent subscribes again if it wants to).
                if method != SUBSCRIPTIONS_LISTEN {
                    lock(&self.in_flight).insert(id_key(&request.id));
                }
            }
            JsonRpcMessage::Notification(_) => {
                let method = serde_json::to_value(msg)
                    .ok()
                    .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_string));
                if method.as_deref() == Some("notifications/initialized") {
                    self.initialized.store(true, Ordering::SeqCst);
                }
            }
            _ => {}
        }
    }

    /// Wraps the sending of `item`: the call it answers stays in progress until it is written.
    pub fn track_send<F, E>(
        self: &Arc<Self>,
        answered: Option<String>,
        send: F,
    ) -> impl std::future::Future<Output = Result<(), E>> + Send + 'static
    where
        F: std::future::Future<Output = Result<(), E>> + Send + 'static,
    {
        let state = Arc::clone(self);
        state.sends.fetch_add(1, Ordering::SeqCst);
        async move {
            let outcome = send.await;
            if let Some(id) = answered {
                lock(&state.in_flight).remove(&id);
            }
            state.sends.fetch_sub(1, Ordering::SeqCst);
            outcome
        }
    }

    /// Starts from a handover: the next relaunch replays the same `initialize`.
    #[cfg(unix)]
    pub fn seed(&self, handover: &Handover) {
        if let Some(init) = &handover.initialize {
            *lock(&self.initialize) = serde_json::to_value(init).ok();
        }
        self.initialized
            .store(handover.initialized, Ordering::SeqCst);
    }

    /// No call in progress, nothing being written and no line half handed to rmcp.
    #[cfg(any(unix, test))]
    fn idle(&self) -> bool {
        self.sends.load(Ordering::SeqCst) == 0
            && lock(&self.in_flight).is_empty()
            && lock(&self.input).delivering == 0
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn id_key(id: &RequestId) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

/// The request id an outgoing answer closes, if it is one.
pub fn answered_id(item: &TxJsonRpcMessage<RoleServer>) -> Option<String> {
    match item {
        JsonRpcMessage::Response(response) => Some(id_key(&response.id)),
        JsonRpcMessage::Error(error) => error.id.as_ref().map(id_key),
        _ => None,
    }
}

/// What a relaunched client starts from.
#[cfg(any(unix, test))]
pub struct Handover {
    pub session_id: Option<String>,
    /// The `initialize` request of the conversation, replayed to the new code.
    pub initialize: Option<RxJsonRpcMessage<RoleServer>>,
    /// The id of that request: its answer is not written out a second time.
    pub initialize_id: Option<String>,
    pub initialized: bool,
    pub pending_input: Vec<u8>,
}

#[cfg(any(unix, test))]
impl Handover {
    #[cfg(unix)]
    pub fn empty() -> Self {
        Self {
            session_id: None,
            initialize: None,
            initialize_id: None,
            initialized: false,
            pending_input: Vec::new(),
        }
    }

    /// Messages to give rmcp before reading stdin.
    pub fn replay(&self) -> VecDeque<RxJsonRpcMessage<RoleServer>> {
        let mut queue = VecDeque::new();
        if let Some(init) = &self.initialize {
            queue.push_back(init.clone());
            if self.initialized {
                if let Ok(notification) = serde_json::from_value(
                    json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                ) {
                    queue.push_back(notification);
                }
            }
        }
        queue
    }
}

/// Reads the handover file named by [`RESUME_FILE_ENV`], if any, and deletes it.
#[cfg(unix)]
pub fn take_handover() -> Handover {
    let Some(path) = std::env::var_os(RESUME_FILE_ENV) else {
        return Handover::empty();
    };
    std::env::remove_var(RESUME_FILE_ENV);
    let path = PathBuf::from(path);
    let text = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    let value: Value = match text
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(value) => value,
        Err(err) => {
            log_line(&format!(
                "relaunch: handover file {} unreadable ({err}); starting fresh",
                path.display()
            ));
            return Handover::empty();
        }
    };
    decode_handover(value)
}

#[cfg(any(unix, test))]
fn decode_handover(value: Value) -> Handover {
    let initialize: Option<RxJsonRpcMessage<RoleServer>> = value
        .get("initialize")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let initialize_id = value
        .get("initialize")
        .and_then(|v| v.get("id"))
        .map(|id| id.to_string());
    let pending_input: Vec<u8> = value
        .get("pendingInput")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    Handover {
        session_id: value
            .get("session")
            .and_then(Value::as_str)
            .filter(|id| id.len() == 36 && super::format_uuid_v4_from_hex(id) == *id)
            .map(str::to_owned),
        initialize,
        initialize_id,
        initialized: value
            .get("initialized")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        pending_input,
    }
}

#[cfg(unix)]
struct StdinFd;

#[cfg(unix)]
impl AsRawFd for StdinFd {
    fn as_raw_fd(&self) -> RawFd {
        0
    }
}

#[cfg(unix)]
fn set_nonblocking(fd: RawFd, on: bool) -> io::Result<()> {
    // SAFETY: fcntl on an fd this process owns, with valid commands and flags.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let wanted = if on {
            flags | libc::O_NONBLOCK
        } else {
            flags & !libc::O_NONBLOCK
        };
        if wanted != flags && libc::fcntl(fd, libc::F_SETFL, wanted) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// True when stdin is a pipe or a socket, as when an agent starts the client.
#[cfg(unix)]
fn stdin_is_stream() -> bool {
    // SAFETY: fstat fills a zeroed stat struct for fd 0.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(0, &mut st) != 0 {
            return false;
        }
        let kind = st.st_mode & libc::S_IFMT;
        kind == libc::S_IFIFO || kind == libc::S_IFSOCK
    }
}

/// Stdin read without blocking and handed out one whole line at a time.
#[cfg(unix)]
pub struct StdinLines {
    fd: AsyncFd<StdinFd>,
    state: Arc<RelaunchState>,
}

#[cfg(unix)]
impl StdinLines {
    /// `None` when stdin cannot be read this way (a terminal, a file): the client then
    /// reads it as before and stays on its binary.
    pub fn open(state: Arc<RelaunchState>) -> Option<Self> {
        if !stdin_is_stream() {
            return None;
        }
        set_nonblocking(0, true).ok()?;
        // SAFETY: fd 0 is open for the whole life of the process: nothing in the client
        // closes stdin, and dropping tokio's unused `Stdin` handle leaves it open.
        match unsafe { AsyncFd::register(StdinFd) } {
            Ok(fd) => Some(Self { fd, state }),
            Err(err) => {
                let _ = set_nonblocking(0, false);
                log_line(&format!("relaunch: stdin cannot be watched ({err}); updates apply when the conversation is reopened"));
                None
            }
        }
    }
}

#[cfg(unix)]
impl AsyncRead for StdinLines {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            {
                let mut input = lock(&this.state.input);
                if input.delivering == 0 {
                    if let Some(newline) = input.bytes.iter().position(|&b| b == b'\n') {
                        input.delivering = newline + 1;
                    } else if input.eof {
                        input.delivering = input.bytes.len();
                    }
                }
                if input.delivering > 0 {
                    let n = input.delivering.min(buf.remaining());
                    buf.put_slice(&input.bytes[..n]);
                    input.bytes.drain(..n);
                    input.delivering -= n;
                    return Poll::Ready(Ok(()));
                }
                if input.eof {
                    return Poll::Ready(Ok(())); // end of stream
                }
            }
            let mut guard = match this.fd.poll_read_ready(cx) {
                Poll::Ready(Ok(guard)) => guard,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            };
            let mut chunk = vec![0u8; READ_CHUNK];
            // SAFETY: read into a buffer this function owns, sized to its length.
            let read = unsafe { libc::read(0, chunk.as_mut_ptr().cast(), chunk.len()) };
            if read < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    guard.clear_ready();
                    continue;
                }
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Poll::Ready(Err(err));
            }
            let mut input = lock(&this.state.input);
            if read == 0 {
                input.eof = true;
            } else {
                input.bytes.extend_from_slice(&chunk[..read as usize]);
            }
        }
    }
}

#[cfg(unix)]
#[derive(PartialEq, Eq, Clone, Copy)]
struct BinaryIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
}

#[cfg(unix)]
fn identity(path: &Path) -> Option<(BinaryIdentity, SystemTime)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok();
    Some((
        BinaryIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified,
        },
        modified.unwrap_or(SystemTime::UNIX_EPOCH),
    ))
}

/// Hooks the watcher needs from the client.
#[cfg(unix)]
pub struct RelaunchHooks {
    pub session_id: String,
    /// True while a slow call keeps running in the background.
    pub busy: Box<dyn Fn() -> bool + Send + Sync>,
    /// Saves what the client keeps in memory (usage counters) before `exec`.
    pub before_exec: Box<dyn Fn() + Send + Sync>,
}

/// Starts the watcher. It never returns when it relaunches: the process becomes the new binary.
#[cfg(unix)]
pub fn spawn_watcher(state: Arc<RelaunchState>, hub_dir: PathBuf, hooks: RelaunchHooks) {
    if std::env::var(RELAUNCH_ENV).is_ok_and(|v| v == "0") {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some((mut started_with, _)) = identity(&exe) else {
        return;
    };
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CHECK_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some((now, modified)) = identity(&exe) else {
                continue;
            };
            if now == started_with {
                continue;
            }
            if modified.elapsed().map_or(true, |age| age < SETTLE_TIME) {
                continue;
            }
            if !state.idle() || (hooks.busy)() {
                continue;
            }
            if !new_binary_starts(&exe).await {
                log_line("relaunch: the new McpHub binary does not start; staying on this one");
                started_with = now;
                continue;
            }
            // The version check yielded: look again before leaving.
            if !state.idle() || (hooks.busy)() {
                continue;
            }
            match relaunch(&state, &exe, &hub_dir, &hooks) {
                Ok(never) => match never {},
                Err(err) => {
                    log_line(&format!("relaunch: {err}; staying on this binary"));
                    started_with = now;
                }
            }
        }
    });
}

#[cfg(unix)]
async fn new_binary_starts(exe: &Path) -> bool {
    let mut command = tokio::process::Command::new(exe);
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    matches!(
        tokio::time::timeout(VERSION_CHECK_TIMEOUT, command.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

/// Writes the handover file and becomes the new binary. Returns only on failure,
/// with the client left as it was.
#[cfg(unix)]
fn relaunch(
    state: &RelaunchState,
    exe: &Path,
    hub_dir: &Path,
    hooks: &RelaunchHooks,
) -> Result<std::convert::Infallible, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;

    // Bytes, not text: a read may have stopped inside a UTF-8 character.
    let pending_input = lock(&state.input).bytes.clone();
    let handover = json!({
        "session": hooks.session_id,
        "initialize": lock(&state.initialize).clone(),
        "initialized": state.initialized.load(Ordering::SeqCst),
        "pendingInput": pending_input,
    });
    let dir = hub_dir.join("relaunch");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(format!(
        "{}-{}.json",
        std::process::id(),
        super::generate_session_id()?
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if let Err(err) = file
        .write_all(handover.to_string().as_bytes())
        .and_then(|_| file.sync_all())
    {
        let _ = std::fs::remove_file(&path);
        return Err(format!("{}: {err}", path.display()));
    }
    drop(file);

    (hooks.before_exec)();
    let _ = set_nonblocking(0, false);
    log_line("relaunch: McpHub was updated, moving this conversation onto the new binary");
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let err = std::process::Command::new(exe)
        .args(args)
        .env(RESUME_FILE_ENV, &path)
        .exec();
    // Only reached when exec failed: the client keeps running as it was.
    let _ = set_nonblocking(0, true);
    let _ = std::fs::remove_file(&path);
    Err(format!("cannot start {}: {err}", exe.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relaunch_preserves_only_well_formed_session_ids() {
        let id = super::super::generate_session_id().unwrap();
        assert_eq!(decode_handover(json!({"session":id})).session_id, Some(id));
        assert!(decode_handover(json!({"session":"id?other=1"}))
            .session_id
            .is_none());
        assert!(decode_handover(json!({})).session_id.is_none());
    }

    #[test]
    fn handover_keeps_the_answer_id_and_partial_input_bytes() {
        let handover = decode_handover(json!({
            "initialize": {"jsonrpc": "2.0", "id": 7, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "client", "version": "1"}
            }},
            "pendingInput": [123, 34, 195]
        }));
        assert_eq!(handover.initialize_id.as_deref(), Some("7"));
        let state = RelaunchState::new(handover.pending_input);
        let input = lock(&state.input);
        assert_eq!(input.bytes, b"{\"\xc3");
        assert!(!input.eof);
    }

    #[test]
    fn handover_replays_initialize_then_initialized() {
        let init = json!({"jsonrpc": "2.0", "id": 7, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "1"}
        }});
        let message: RxJsonRpcMessage<RoleServer> =
            serde_json::from_value(init.clone()).expect("initialize parses");
        let handover = Handover {
            session_id: None,
            initialize: Some(message),
            initialize_id: Some(init["id"].to_string()),
            initialized: true,
            pending_input: Vec::new(),
        };
        let replay: Vec<Value> = handover
            .replay()
            .iter()
            .map(|m| serde_json::to_value(m).unwrap())
            .collect();
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0]["method"], "initialize");
        assert_eq!(replay[0]["id"], 7);
        assert_eq!(replay[1]["method"], "notifications/initialized");
    }

    #[test]
    fn a_call_stays_in_progress_until_its_answer_is_written() {
        let state = RelaunchState::new(Vec::new());
        let call: RxJsonRpcMessage<RoleServer> = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": "a1", "method": "tools/list"
        }))
        .unwrap();
        state.on_receive(&call);
        assert!(!state.idle());
        let answer: TxJsonRpcMessage<RoleServer> =
            serde_json::from_value(json!({"jsonrpc": "2.0", "id": "a1", "result": {"tools": []}}))
                .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime
            .block_on(
                state.track_send(answered_id(&answer), async { Ok::<(), std::io::Error>(()) }),
            )
            .unwrap();
        assert!(state.idle());
    }

    #[test]
    fn a_listen_request_does_not_hold_a_relaunch_back() {
        let state = RelaunchState::new(Vec::new());
        let listen: RxJsonRpcMessage<RoleServer> = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 3, "method": "subscriptions/listen", "params": {"filter": {}}
        }))
        .unwrap();
        state.on_receive(&listen);
        assert!(state.idle());
    }

    #[test]
    fn a_half_delivered_line_holds_a_relaunch_back() {
        let state = RelaunchState::new(b"{\"jsonrpc\":\"2.0\"}\n".to_vec());
        lock(&state.input).delivering = 4;
        assert!(!state.idle());
    }
}
