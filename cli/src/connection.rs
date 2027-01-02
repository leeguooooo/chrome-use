use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::native::local_auth::{dashboard_token_path, session_token_path};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(windows)]
use windows_sys::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

#[derive(Serialize)]
#[allow(dead_code)]
pub struct Request {
    pub id: String,
    pub action: String,
    #[serde(flatten)]
    pub extra: Value,
}

#[derive(Deserialize, Serialize, Default)]
pub struct Response {
    pub success: bool,
    pub data: Option<Value>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Where the daemon spent the time: `{ms, cdpMs, cdpCalls, slowest}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<Value>,
    /// `{actionId, before, after}` on a command that carried `_panelActionId`.
    #[serde(
        default,
        rename = "actionContext",
        skip_serializing_if = "Option::is_none"
    )]
    pub action_context: Option<Value>,
    /// Native recovery admission and foreground restoration observations.
    #[serde(
        default,
        rename = "nativeFocus",
        skip_serializing_if = "Option::is_none"
    )]
    pub native_focus: Option<Value>,
}

#[allow(dead_code)]
pub enum Connection {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.read(buf),
            Connection::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.write(buf),
            Connection::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.flush(),
            Connection::Tcp(s) => s.flush(),
        }
    }
}

impl Connection {
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.set_read_timeout(dur),
            Connection::Tcp(s) => s.set_read_timeout(dur),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.set_write_timeout(dur),
            Connection::Tcp(s) => s.set_write_timeout(dur),
        }
    }
}

/// Cross-process lock for one session's daemon lifecycle.
///
/// A CLI invocation holds this across relay recovery and daemon startup so two
/// processes cannot unlink, stop, or replace the same session concurrently.
/// The guard explicitly unlocks before closing its file. A concurrent fork can
/// retain the open file description briefly before exec, even with CLOEXEC;
/// relying on close alone can therefore prolong the lock past this guard.
pub struct SessionLifecycleLock {
    _file: FileLockGuard,
}

/// Cross-process lock for the global extension relay recovery path.
///
/// The native-messaging host is shared by every session, so only one process
/// may restart it while the relay endpoint is absent.
pub struct RelayRecoveryLock {
    _file: FileLockGuard,
}

struct FileLockGuard {
    file: fs::File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Whether `path` still names the file that is open as `file`.
#[cfg(unix)]
fn same_file_identity(file: &fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), fs::metadata(path)) {
        (Ok(fd_meta), Ok(path_meta)) => {
            fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino()
        }
        _ => false,
    }
}

/// Lock files are never removed off Unix (see `gc_stale_sessions_in`), so the
/// one that was opened is still the one at its path.
#[cfg(not(unix))]
fn same_file_identity(_file: &fs::File, _path: &Path) -> bool {
    true
}

/// Acquire a cross-platform, cross-process exclusive advisory lock on `path`,
/// blocking until it's available.
///
/// Was `#[cfg(unix)]`-only (flock via libc) with a `#[cfg(not(unix))]` stub
/// that returned an empty struct locking NOTHING — so on Windows two
/// concurrent `chrome-use` invocations both observed "no daemon exists," both
/// spawned one, and raced on the port file. That race is the root cause behind
/// wedged daemons holding stale debugger attachments after concurrent agents
/// collide. `std::fs::File::lock` is `flock(LOCK_EX)` on Unix and `LockFileEx`
/// on Windows, so this now actually locks on both — no third-party crate.
///
/// The wait is unbounded on purpose: the OS drops the lock when the holder
/// exits, so the only way to block forever is a live peer that is itself stuck,
/// and timing out would just replace a wait with the concurrent-spawn race this
/// exists to prevent. It is announced instead — a silent multi-second stall
/// during daemon startup is indistinguishable from a hang.
fn acquire_file_lock(path: &std::path::Path, label: &str) -> Result<FileLockGuard, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {label} lock directory: {e}"))?;
    }
    let mut announced_wait = false;
    loop {
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|e| format!("Failed to open {label} lock {}: {e}", path.display()))?;
        if file.try_lock().is_err() {
            if !announced_wait {
                eprintln!(
                    "{} waiting for another chrome-use process to release the {label} lock...",
                    crate::color::warning_indicator()
                );
                announced_wait = true;
            }
            file.lock()
                .map_err(|e| format!("Failed to acquire {label} lock {}: {}", path.display(), e))?;
        }
        let guard = FileLockGuard { file };
        if !same_file_identity(&guard.file, path) {
            // Another process (such as stale-session GC) unlinked this lock
            // file while we waited; re-open and lock the live directory entry.
            continue;
        }
        return Ok(guard);
    }
}

pub fn lock_session_lifecycle(session: &str) -> Result<SessionLifecycleLock, String> {
    let path = get_socket_dir().join(format!("{session}.lifecycle.lock"));
    let file = acquire_file_lock(&path, "session lifecycle")?;
    Ok(SessionLifecycleLock { _file: file })
}

/// [`lock_session_lifecycle`] without waiting: `None` when another process
/// holds it (that session is starting or stopping right now).
pub fn try_lock_session_lifecycle(session: &str) -> Option<SessionLifecycleLock> {
    let path = get_socket_dir().join(format!("{session}.lifecycle.lock"));
    fs::create_dir_all(get_socket_dir()).ok()?;
    for _ in 0..3 {
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        file.try_lock().ok()?;
        let guard = FileLockGuard { file };
        if !same_file_identity(&guard.file, &path) {
            continue;
        }
        return Some(SessionLifecycleLock { _file: guard });
    }
    None
}

/// Held (shared) by every CLI process while it works with a session, from
/// before its daemon starts until the process exits: a session with a client
/// holding it is not over, even when its daemon is gone for a moment (#687).
pub struct ClientPresence {
    _file: FileLockGuard,
}

fn client_presence_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{session}.clients.lock"))
}

/// Mark this process as a client of `session`. Best effort: `None` when the
/// lock file cannot be opened.
pub fn hold_client_presence(session: &str) -> Option<ClientPresence> {
    let path = client_presence_path(session);
    fs::create_dir_all(get_socket_dir()).ok()?;
    for _ in 0..3 {
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        file.lock_shared().ok()?;
        let guard = FileLockGuard { file };
        if !same_file_identity(&guard.file, &path) {
            continue;
        }
        return Some(ClientPresence { _file: guard });
    }
    None
}

/// Whether some CLI process is working with `session` right now: a command
/// in flight, or one starting its daemon.
pub fn session_has_client(session: &str) -> bool {
    let Ok(file) = fs::OpenOptions::new()
        .write(true)
        .open(client_presence_path(session))
    else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

/// The few most recent top-level commands of a session, newest last, as its
/// daemon recorded them: what ran and how it ended, never its arguments or
/// output. Read by `session last` without touching the daemon (#687).
pub fn last_commands_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{session}.last-commands.json"))
}

pub fn read_last_commands(session: &str) -> Vec<Value> {
    fs::read_to_string(last_commands_path(session))
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
        .unwrap_or_default()
}

/// Insert or update the entry with the same `id`, keeping the last few.
pub fn write_last_command(session: &str, entry: Value) {
    const KEEP: usize = 8;
    let mut entries = read_last_commands(session);
    let id = entry.get("id").cloned();
    match entries
        .iter_mut()
        .find(|e| id.is_some() && e.get("id") == id.as_ref())
    {
        Some(existing) => *existing = entry,
        None => entries.push(entry),
    }
    if entries.len() > KEEP {
        let drop = entries.len() - KEEP;
        entries.drain(..drop);
    }
    let path = last_commands_path(session);
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Ok(raw) = serde_json::to_vec(&entries) {
        if fs::write(&tmp, raw).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

pub fn lock_relay_recovery() -> Result<RelayRecoveryLock, String> {
    let path = config_home().join("relay-recovery.lock");
    let file = acquire_file_lock(&path, "relay recovery")?;
    Ok(RelayRecoveryLock { _file: file })
}

/// Brand-compat config directory basename. The project renamed
/// `agent-browser` → `chrome-use`, but this dotfile dir is invisible internal
/// plumbing: it's shared with the native-messaging host (the `relay-cdp-url`
/// handoff) and holds saved auth/daemon state. Renaming it would break existing
/// installs and re-pop the "Allow remote debugging?" dialog when the relay
/// can't be located. So decide ONCE per run: prefer the new `.chrome-use`, but
/// keep using an existing `.agent-browser` install if that's the only one
/// present; fresh installs get `.chrome-use`. `dotted` picks the home-dir form
/// (`.chrome-use`) vs the XDG/tmp subdir form (`chrome-use`); both agree.
pub fn config_dir_basename(dotted: bool) -> &'static str {
    let prefer_old = dirs::home_dir()
        .map(|h| !h.join(".chrome-use").exists() && h.join(".agent-browser").exists())
        .unwrap_or(false);
    match (prefer_old, dotted) {
        (true, true) => ".agent-browser",
        (true, false) => "agent-browser",
        (false, true) => ".chrome-use",
        (false, false) => "chrome-use",
    }
}

/// The home-based config dir (`~/.chrome-use`, or `~/.agent-browser` on an
/// existing install — see [`config_dir_basename`]). Single source of truth so
/// sockets, auth, and the relay handoff all agree within one run.
pub fn config_home() -> PathBuf {
    match dirs::home_dir() {
        Some(home) => home.join(config_dir_basename(true)),
        None => env::temp_dir().join(config_dir_basename(false)),
    }
}

/// Get the base directory for socket/pid files.
/// Priority: AGENT_BROWSER_SOCKET_DIR > XDG_RUNTIME_DIR > config_home() > tmpdir
pub fn get_socket_dir() -> PathBuf {
    // 1. Explicit override (ignore empty string)
    if let Ok(dir) = env::var("AGENT_BROWSER_SOCKET_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }

    // 2. XDG_RUNTIME_DIR (Linux standard, ignore empty string)
    if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.is_empty() {
            return PathBuf::from(runtime_dir).join(config_dir_basename(false));
        }
    }

    // 3. Home directory fallback (like Docker Desktop's ~/.docker/run/)
    if dirs::home_dir().is_some() {
        return config_home();
    }

    // 4. Last resort: temp dir
    env::temp_dir().join(config_dir_basename(false))
}

/// Reject a socket path that cannot fit in `sun_path` before anything is
/// created, and say how the 103 bytes were spent.
#[cfg(unix)]
fn ensure_socket_path_fits(session: &str) -> Result<(), String> {
    socket_path_length_error(&get_socket_dir(), session).map_or(Ok(()), Err)
}

/// `Some(message)` when `dir/<session>.sock` exceeds the 103-byte `sun_path`
/// limit. Takes the directory so it can be tested without touching the
/// environment (the env is process-global and parallel tests share it).
///
/// Blaming the session name is wrong whenever the directory is what used up
/// the budget — and it often is, since the name may be one we generated
/// (`doctor` does, and a deep HOME then makes its check fail with advice the
/// user cannot act on, issue #259). Say how the bytes were spent so the reader
/// can see which half to change.
#[cfg(unix)]
fn socket_path_length_error(dir: &std::path::Path, session: &str) -> Option<String> {
    let path_len = dir.join(format!("{session}.sock")).as_os_str().len();
    if path_len <= 103 {
        return None;
    }
    let dir_len = dir.as_os_str().len();
    let budget = 103usize.saturating_sub(dir_len + 1 + ".sock".len());
    Some(format!(
        "Socket path is {path_len} bytes; the unix limit is 103.\n\
         The directory {} takes {dir_len} of them, leaving {budget} for a session name, \
         and '{session}' is {}.\n\
         Point AGENT_BROWSER_SOCKET_DIR at a shorter directory \
         (e.g. AGENT_BROWSER_SOCKET_DIR=/tmp/cu), or use a shorter --session name.",
        dir.display(),
        session.len(),
    ))
}

#[cfg(unix)]
fn get_socket_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.sock", session))
}

fn get_pid_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.pid", session))
}

pub(crate) fn read_registered_daemon_pid(session: &str) -> Option<u32> {
    fs::read_to_string(get_pid_path(session))
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
}

/// Marker that this session drives a browser chrome-use launched (`--launch`),
/// not the user's Chrome through the extension relay.
///
/// Follow-up commands omit `--launch`, and while the session's daemon is alive
/// that does not matter: the daemon already holds the launched browser. Once
/// it is gone (idle-reaped, killed, crashed), the next command has nothing but
/// its own flags to go on, read them as "use the real Chrome", and on a machine
/// with the native host registered but no relay up it waited for a relay that
/// was never part of this session — `close` and `get url` hung. The marker
/// outlives the daemon, like the `.reaped` note, and `close` removes it.
fn get_launched_marker_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.launched", session))
}

pub fn mark_session_launched(session: &str) {
    let path = get_launched_marker_path(session);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, "launch");
}

pub fn session_was_launched(session: &str) -> bool {
    get_launched_marker_path(session).exists()
}

pub fn clear_session_launched(session: &str) {
    let _ = fs::remove_file(get_launched_marker_path(session));
}

/// What `tab list` says for a session that `done` or `close` ended.
pub const SESSION_ENDED_TAB_LIST_NOTE: &str = "This session has ended (`done` or `close`), so it \
    has no tabs; nothing was opened to list them. `chrome-use open <url>` starts a new task; \
    `chrome-use tab list --all` lists every tab in Chrome without connecting.";

/// Payload `tab list` returns when a session ended (`done` or `close`). When
/// another session initiated the close (e.g. `close --all`), include that
/// recorded reason so the first `tab list` identifies the external close.
pub fn ended_tab_list_data(reason: Option<&str>) -> serde_json::Value {
    match reason.map(str::trim).filter(|r| !r.is_empty()) {
        Some(reason) => serde_json::json!({
            "tabs": [],
            "ended": true,
            "reason": reason,
            "note": format!(
                "This session has ended ({reason}), so it has no tabs; nothing was opened to list \
                 them. `chrome-use open <url>` starts a new task; `chrome-use tab list --all` \
                 lists every tab in Chrome without connecting."
            ),
        }),
        None => serde_json::json!({
            "tabs": [],
            "ended": true,
            "note": SESSION_ENDED_TAB_LIST_NOTE,
        }),
    }
}

/// Marker that `done` or `close` ended this session and nothing has connected
/// since. A plain `tab list` then answers "no tabs" instead of connecting:
/// over the relay, connecting opens a first `about:blank` tab only to list it,
/// and that tab stays behind. Outlives the daemon, like the `.launched`
/// marker; the next command that connects removes it.
fn get_ended_marker_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.ended", session))
}

pub fn mark_session_ended(session: &str) {
    let path = get_ended_marker_path(session);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, "ended");
}

pub fn session_has_ended(session: &str) -> bool {
    get_ended_marker_path(session).exists()
}

pub fn clear_session_ended(session: &str) {
    let _ = fs::remove_file(get_ended_marker_path(session));
}

fn get_version_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.version", session))
}

fn get_profile_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.profile", session))
}

/// The Chrome profile id a relay-bound session is bound to (issue #472),
/// written next to `<session>.profile`, which holds only the endpoint the
/// binding was made on. The relay host's ws URL changes on every restart; the
/// profile does not, so this is what the binding is checked against and what
/// the daemon reconnects to.
fn get_relay_profile_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.relay-profile", session))
}

/// The relay profile this session is bound to. `Ok(None)`: not bound to a
/// relay profile (a launched browser, a raw CDP endpoint, the generic relay of
/// an old extension). `Err`: a binding exists but can't be read, which callers
/// must treat as "bound to something unknown", never as "unbound".
pub fn session_relay_profile(session: &str) -> Result<Option<String>, String> {
    read_relay_profile_file(&get_relay_profile_path(session), session)
}

fn read_relay_profile_file(
    path: &std::path::Path,
    session: &str,
) -> Result<Option<String>, String> {
    read_binding_file(path, session, "profile binding")
}

/// Read one binding record strictly. `Ok(None)` only when the file does not
/// exist. Empty or unreadable is an unknown binding, which callers refuse on:
/// it is never "not bound", and it is never overwritten.
fn read_binding_file(
    path: &std::path::Path,
    session: &str,
    what: &str,
) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        Ok(_) => Err(format!(
            "Session '{session}' has an empty {what} record ({}), so what it is bound to is unknown. Stop it with `chrome-use session stop {session}` or use another --session.",
            path.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!(
            "Session '{session}' {what} record ({}) cannot be read: {e}. What it is bound to is unknown; stop it with `chrome-use session stop {session}` or use another --session.",
            path.display()
        )),
    }
}

/// Record what this session is bound to: the endpoint, and the relay profile
/// that owns it. See [`commit_binding_at`].
fn write_session_binding(
    session: &str,
    endpoint: Option<&str>,
    relay_profile: Option<&str>,
) -> Result<(), String> {
    commit_binding_at(
        &get_profile_path(session),
        &get_relay_profile_path(session),
        endpoint,
        relay_profile,
    )
    .map_err(|e| format!("Could not record session '{session}' binding: {e}"))
}

fn staging_path(path: &std::path::Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp-{}", std::process::id()));
    path.with_file_name(name)
}

/// Replace a file atomically with `contents`, or remove it for `None`.
fn put_or_remove(path: &std::path::Path, contents: Option<&[u8]>) -> std::io::Result<()> {
    match contents {
        Some(bytes) => {
            let tmp = staging_path(path);
            if let Err(e) = fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, path)) {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
            Ok(())
        }
        None => match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// Commit a binding pair (endpoint record, profile pin) all or nothing.
///
/// The pin is what constrains the session, so it is changed first and each
/// file is replaced atomically. If the pin can't be changed nothing has been;
/// if the endpoint then can't be, the pin is put back as it was. `Err` means
/// the previous binding is still in place (or, if even the roll-back failed,
/// says so).
fn commit_binding_at(
    endpoint_path: &std::path::Path,
    pin_path: &std::path::Path,
    endpoint: Option<&str>,
    pin: Option<&str>,
) -> Result<(), String> {
    let old_pin = match fs::read(pin_path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "the profile pin {} cannot be read: {e}",
                pin_path.display()
            ))
        }
    };
    put_or_remove(pin_path, pin.map(str::as_bytes)).map_err(|e| {
        format!(
            "the profile pin {} cannot be written: {e}; the previous binding is unchanged",
            pin_path.display()
        )
    })?;
    if let Err(e) = put_or_remove(endpoint_path, endpoint.map(str::as_bytes)) {
        let restored = put_or_remove(pin_path, old_pin.as_deref());
        return Err(match restored {
            Ok(()) => format!(
                "the endpoint record {} cannot be written: {e}; the previous binding is unchanged",
                endpoint_path.display()
            ),
            Err(re) => format!(
                "the endpoint record {} cannot be written ({e}) and the previous profile pin could not be put back ({re}); the binding is inconsistent, stop the session with `chrome-use session stop`",
                endpoint_path.display()
            ),
        });
    }
    Ok(())
}

/// The relay profile behind a requested endpoint, if any. `opts.profile` may
/// be a launch-mode path rather than an endpoint; only `ws://` URLs are looked
/// up.
fn requested_relay_profile(requested: &str) -> Result<Option<String>, String> {
    crate::connect::relay_profile_for_endpoint(requested)
}

/// What a session does with an endpoint asked for on this command.
#[derive(Debug, PartialEq)]
enum BindingDecision {
    /// Same endpoint, or nothing to compare.
    Keep,
    /// Record this binding: a first binding, or the same Chrome profile on a
    /// new relay endpoint (its host restarted), which is not a switch.
    Bind {
        endpoint: String,
        profile: Option<String>,
    },
    Refuse(String),
}

/// Pure binding decision. `bound` is the endpoint record, `bound_profile` the
/// profile pin; either being unknown (`Err`) refuses. An existing pin always
/// constrains the request, whether or not an endpoint record is there.
/// `requested_profile` is only consulted when the endpoint differs.
fn decide_binding(
    session: &str,
    bound: Result<Option<String>, String>,
    bound_profile: Result<Option<String>, String>,
    requested: &str,
    requested_profile: impl FnOnce() -> Result<Option<String>, String>,
) -> BindingDecision {
    let req = requested.trim();
    if req.is_empty() {
        return BindingDecision::Keep;
    }
    let unknown =
        |e: String| BindingDecision::Refuse(format!("{e} Refusing to bind it to '{req}'."));
    let bound = match bound {
        Ok(b) => b,
        Err(e) => return unknown(e),
    };
    let bound_id = match bound_profile {
        Ok(p) => p,
        Err(e) => return unknown(e),
    };
    if bound
        .as_deref()
        .is_some_and(|b| b.trim_end_matches('/') == req.trim_end_matches('/'))
    {
        return BindingDecision::Keep;
    }
    let shown = bound.as_deref().unwrap_or("(no live endpoint)");
    let refuse = |extra: &str| {
        BindingDecision::Refuse(format!(
            "Session '{session}' is already bound to profile/endpoint '{shown}'{extra}. Cannot switch to '{req}' on an existing session. Start a new session with --session <name>.",
        ))
    };
    match (bound_id, bound.as_deref()) {
        (Some(bound_id), _) => match requested_profile() {
            Ok(Some(id)) if id == bound_id => BindingDecision::Bind {
                endpoint: req.to_string(),
                profile: Some(id),
            },
            Ok(Some(id)) => refuse(&format!(
                " (Chrome profile {bound_id}); '{req}' is Chrome profile {id}"
            )),
            Ok(None) => refuse(&format!(" (Chrome profile {bound_id})")),
            Err(e) => BindingDecision::Refuse(format!(
                "Session '{session}' is bound to Chrome profile {bound_id}, and the profile behind '{req}' can't be determined: {e}. Refusing to rebind. Start a new session with --session <name> once the relay has settled.",
            )),
        },
        // Bound before profile identity existed: the old endpoint rule.
        (None, Some(_)) => refuse(""),
        // Not bound yet.
        (None, None) => match requested_profile() {
            Ok(profile) => BindingDecision::Bind {
                endpoint: req.to_string(),
                profile,
            },
            Err(e) => BindingDecision::Refuse(format!(
                "Cannot bind session '{session}' to '{req}': {e}. Refusing rather than guessing which Chrome profile it is; check `chrome-use browsers` and retry.",
            )),
        },
    }
}

/// A running session asked for `requested` (`--browser`, `--cdp`, a profile
/// path): check it against the recorded binding and commit any change.
/// Nothing asked: nothing to check here (the daemon enforces the pin itself
/// when it reconnects).
fn reconcile_running_binding(
    session: &str,
    endpoint_path: &std::path::Path,
    pin_path: &std::path::Path,
    requested: Option<&str>,
    lookup: impl FnOnce(&str) -> Result<Option<String>, String>,
) -> Result<(), String> {
    let Some(req) = requested.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(());
    };
    match decide_binding(
        session,
        read_binding_file(endpoint_path, session, "endpoint binding"),
        read_relay_profile_file(pin_path, session),
        req,
        || lookup(req),
    ) {
        BindingDecision::Keep => Ok(()),
        BindingDecision::Bind { endpoint, profile } => {
            commit_binding_at(endpoint_path, pin_path, Some(&endpoint), profile.as_deref())
                .map_err(|e| format!("Could not record session '{session}' binding: {e}"))
        }
        BindingDecision::Refuse(msg) => Err(msg),
    }
}

/// The binding a daemon about to be spawned gets, decided BEFORE anything
/// starts. The endpoint record of a dead daemon is stale and doesn't
/// constrain anything, but a profile pin does: it survives a failed recovery
/// so the next command can't land on another profile. Nothing requested keeps
/// the pin as it is, for the daemon to reconnect to.
fn spawn_binding(
    session: &str,
    pin_path: &std::path::Path,
    requested: Option<&str>,
    lookup: impl FnOnce(&str) -> Result<Option<String>, String>,
) -> Result<(Option<String>, Option<String>), String> {
    let pin = read_relay_profile_file(pin_path, session)?;
    let Some(req) = requested.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok((None, pin));
    };
    match decide_binding(session, Ok(None), Ok(pin.clone()), req, || lookup(req)) {
        BindingDecision::Keep => Ok((None, pin)),
        BindingDecision::Bind { endpoint, profile } => Ok((Some(endpoint), profile)),
        BindingDecision::Refuse(msg) => Err(msg),
    }
}

/// Path to the sidecar file that records the URL the previous daemon was on,
/// used to restore navigation after a version-mismatch restart. Only written
/// when the version-mismatch branch fires; cleared after the new daemon
/// reads it. Manual `close` does not write this file, so a clean shutdown
/// won't trigger surprise navigation.
pub fn get_restore_url_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.restore-url", session))
}

fn get_created_targets_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.created-targets.json", session))
}

/// Where a session's tab ownership record lives, for its modification time.
pub(crate) fn created_targets_path(session: &str) -> PathBuf {
    get_created_targets_path(session)
}

/// Hand `from`'s tab ownership record to `to`: the targets join `to`'s record
/// (or become it), keeping the endpoint and browser identity they were
/// recorded under, so they grant `to` exactly what they granted `from` and
/// nothing on another browser. Records of two different browsers are not
/// merged. A tab `to` adopted by name stays adopted: it leaves `from`'s record
/// without joining `to`'s, so nothing closes it (#993). The caller holds `from`'s lifecycle lock and has checked its
/// daemon is gone.
pub(crate) fn merge_created_targets(from: &str, to: &str) -> Result<(), String> {
    let source = get_created_targets_path(from);
    let destination = get_created_targets_path(to);
    let Some(mut theirs) = read_created_target_registry(from) else {
        return Err(format!("session {from} has no readable tab record"));
    };
    let adopted = named_adopted_targets(to);
    let without_adopted = |theirs: &mut CreatedTargetRegistry| {
        theirs.target_ids.retain(|t| !adopted.contains(t));
        theirs.chrome_tab_ids.retain(|t, _| !adopted.contains(t));
        theirs.inherited_target_ids.retain(|t| !adopted.contains(t));
    };
    let Some(mut ours) = read_created_target_registry(to) else {
        if destination.exists() {
            return Err(format!("session {to}'s tab record is unreadable"));
        }
        without_adopted(&mut theirs);
        if theirs.target_ids.is_empty() {
            return fs::remove_file(&source).map_err(|e| e.to_string());
        }
        // Every target is now an inherited one (#937).
        theirs.inherited_target_ids = theirs.target_ids.iter().cloned().collect();
        let encoded = serde_json::to_vec(&theirs).map_err(|e| e.to_string())?;
        let temporary = destination.with_extension(format!("json.{}.tmp", std::process::id()));
        fs::write(&temporary, encoded).map_err(|e| e.to_string())?;
        fs::rename(&temporary, &destination).map_err(|e| e.to_string())?;
        return fs::remove_file(&source).map_err(|e| e.to_string());
    };
    let same_browser = ours.endpoint_sha256 == theirs.endpoint_sha256
        || (ours.browser_sha256.is_some() && ours.browser_sha256 == theirs.browser_sha256);
    if !same_browser {
        return Err(format!(
            "sessions {from} and {to} recorded tabs in different browsers"
        ));
    }
    without_adopted(&mut theirs);
    for target in theirs.target_ids {
        if !ours.target_ids.contains(&target) {
            ours.inherited_target_ids.insert(target.clone());
            ours.target_ids.push(target);
        }
    }
    for (target, tab) in theirs.chrome_tab_ids {
        ours.chrome_tab_ids.entry(target).or_insert(tab);
    }
    ours.target_ids.sort_unstable();
    let encoded = serde_json::to_vec(&ours).map_err(|e| e.to_string())?;
    let temporary = destination.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&temporary, encoded).map_err(|e| e.to_string())?;
    fs::rename(&temporary, &destination).map_err(|e| e.to_string())?;
    fs::remove_file(&source).map_err(|e| e.to_string())
}

/// Ask a running daemon to relabel this session's existing tab group.
///
/// Returns whether the group was actually relabelled. Best effort by design:
/// there may be no daemon yet (nothing is open, so nothing needs renaming) or
/// the live extension may predate `ABExt.renameGroup`. Both cases mean
/// already-open tabs keep the old label, and the caller says so rather than
/// implying the new name applied everywhere.
pub fn rename_session_group(session: &str, from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    let cmd = internal(serde_json::json!({
        "id": "session-name",
        "action": "renameGroup",
        "from": from,
        "to": to,
    }));
    match send_command(cmd, session) {
        Ok(resp) => resp
            .data
            .as_ref()
            .and_then(|d| d.get("renamed"))
            .and_then(|v| v.as_u64())
            .is_some_and(|n| n > 0),
        Err(_) => false,
    }
}

/// Ownership survives idle daemon exit; explicit stop must not silently ignore it.
/// How many tabs the saved ownership record lists, regardless of endpoint —
/// for telling the user what a stale record is about.
pub fn created_target_count(session: &str) -> usize {
    fs::read_to_string(get_created_targets_path(session))
        .ok()
        .and_then(|value| serde_json::from_str::<CreatedTargetRegistry>(&value).ok())
        .map(|registry| registry.target_ids.len())
        .unwrap_or(0)
}

/// Where a daemon records the tab refs of a browser connection that died,
/// until a new connection has been bound to them (#473).
pub fn carried_tabs_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.carried-tabs.json", session))
}

/// Remove the carried tab refs record. Missing is fine; any other failure is
/// returned, because a record left behind brings old tab ids back on the
/// next daemon.
pub fn remove_carried_tabs(session: &str) -> Result<(), String> {
    let path = carried_tabs_path(session);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "could not remove the record of this session's tab ids at {}: {e}",
            path.display()
        )),
    }
}

/// Drop the saved ownership record without closing anything. The tabs stay
/// open; only the session's claim on them is forgotten.
pub fn forget_created_targets(session: &str) -> Result<(), String> {
    write_created_targets(session, "", &HashSet::new())
}

/// Why a `keep` tab was left behind, recorded per session.
///
/// `keep` works by DROPPING ownership: the target leaves `created_targets` and
/// the sidecar, which is what exempts it from the shutdown sweep. That erases
/// the only record we had, so a kept tab is afterwards indistinguishable from a
/// tab we never touched — `tab list` renders it `foreign` and cannot say why it
/// is still open. This store is the missing half: the REASON, kept separately.
///
/// **It grants no rights.** Deletion rights come only from
/// `<session>.created-targets.json`; nothing here is ever consulted to decide
/// whether a tab may be closed. Keeping the two apart is deliberate — a second
/// source of deletion rights is exactly the v1.5.95 shape. This file is
/// presentation and bookkeeping, so it needs no endpoint guard and fails open:
/// an unreadable or malformed file means "no reason recorded", never "closable".
fn get_kept_tabs_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.kept-tabs.json", session))
}

/// Read the recorded reasons as `target_id -> reason`. Missing or malformed
/// reads as empty: a lost reason costs a label, never a tab.
pub fn read_kept_tabs(session: &str) -> BTreeMap<String, String> {
    fs::read_to_string(get_kept_tabs_path(session))
        .ok()
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, String>>(&raw).ok())
        .unwrap_or_default()
}

/// Replace the whole map. An empty map removes the file rather than leaving
/// `{}` behind, so "no kept tabs" has one representation, not two.
pub fn write_kept_tabs(session: &str, kept: &BTreeMap<String, String>) -> Result<(), String> {
    let path = get_kept_tabs_path(session);
    if kept.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        };
    }
    fs::create_dir_all(get_socket_dir()).map_err(|error| error.to_string())?;
    let encoded = serde_json::to_vec(kept).map_err(|error| error.to_string())?;
    fs::write(&path, encoded).map_err(|error| error.to_string())
}

/// Record one tab's reason. Returns the reason it replaced, if any.
pub fn set_kept_tab(
    session: &str,
    target_id: &str,
    reason: &str,
) -> Result<Option<String>, String> {
    let mut kept = read_kept_tabs(session);
    let previous = kept.insert(target_id.to_string(), reason.to_string());
    write_kept_tabs(session, &kept)?;
    Ok(previous)
}

/// Forget one tab's reason. Returns the reason that was recorded, if any.
pub fn clear_kept_tab(session: &str, target_id: &str) -> Result<Option<String>, String> {
    let mut kept = read_kept_tabs(session);
    let previous = kept.remove(target_id);
    if previous.is_some() {
        write_kept_tabs(session, &kept)?;
    }
    Ok(previous)
}

fn get_adopted_targets_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{session}.adopted-targets.json"))
}

/// The tabs a session took without opening them (`tab adopt`, `--tab … --force`,
/// a pop-up of its own tab), so a restarted daemon of the SAME session drives
/// them again. Drive rights only: never closing rights, never inherited by a
/// successor session, and only on the browser it was written for.
#[derive(Deserialize, Serialize)]
struct AdoptedTargetRecord {
    endpoint_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browser_sha256: Option<String>,
    target_ids: Vec<String>,
    /// The targets in `target_ids` taken by name (`tab adopt`, `--force`),
    /// not picked up from the project's group. The session never gains the
    /// right to close one, also when it takes over the record of the session
    /// that opened it (#993). `None` in records written before this field:
    /// every target then counts as taken by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    named_target_ids: Option<Vec<String>>,
}

/// Replace the session's adoption record; an empty set removes it. `named`
/// are the targets taken by name, a subset of `targets`.
pub fn write_adopted_targets(
    session: &str,
    endpoint: &str,
    targets: &HashSet<String>,
    named: &HashSet<String>,
) -> Result<(), String> {
    let path = get_adopted_targets_path(session);
    if targets.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        };
    }
    let mut target_ids: Vec<String> = targets.iter().cloned().collect();
    target_ids.sort_unstable();
    let mut named_target_ids: Vec<String> = named.intersection(targets).cloned().collect();
    named_target_ids.sort_unstable();
    let record = AdoptedTargetRecord {
        endpoint_sha256: endpoint_sha256(endpoint),
        browser_sha256: browser_sha256(endpoint),
        target_ids,
        named_target_ids: Some(named_target_ids),
    };
    fs::create_dir_all(get_socket_dir()).map_err(|error| error.to_string())?;
    let encoded = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&temporary, encoded).map_err(|error| error.to_string())?;
    fs::rename(&temporary, &path).map_err(|error| error.to_string())
}

/// The session's recorded adoptions on the browser behind `endpoint` (same
/// endpoint, or the same relay profile after a host restart). Anything else,
/// or no record: none.
pub fn read_adopted_targets(session: &str, endpoint: &str) -> HashSet<String> {
    read_adopted_targets_in(session, endpoint, browser_sha256(endpoint).as_deref())
}

/// Every target the session's adoption record says it took by name, whatever
/// browser it was on. Only ever used to withhold closing rights.
pub fn named_adopted_targets(session: &str) -> HashSet<String> {
    fs::read_to_string(get_adopted_targets_path(session))
        .ok()
        .and_then(|raw| serde_json::from_str::<AdoptedTargetRecord>(&raw).ok())
        .map(|record| record.named_target_ids.unwrap_or(record.target_ids))
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn read_adopted_targets_in(
    session: &str,
    endpoint: &str,
    browser: Option<&str>,
) -> HashSet<String> {
    let Some(record) = fs::read_to_string(get_adopted_targets_path(session))
        .ok()
        .and_then(|raw| serde_json::from_str::<AdoptedTargetRecord>(&raw).ok())
    else {
        return HashSet::new();
    };
    let same_browser = record.endpoint_sha256 == endpoint_sha256(endpoint)
        || matches!((record.browser_sha256.as_deref(), browser), (Some(a), Some(b)) if a == b);
    if same_browser {
        record.target_ids.into_iter().collect()
    } else {
        HashSet::new()
    }
}

pub fn has_created_targets(session: &str) -> bool {
    fs::read_to_string(get_created_targets_path(session))
        .ok()
        .and_then(|value| serde_json::from_str::<CreatedTargetRegistry>(&value).ok())
        .is_some_and(|registry| !registry.target_ids.is_empty())
}

#[derive(Deserialize, Serialize)]
struct CreatedTargetRegistry {
    endpoint_sha256: String,
    /// Stable identity of the browser behind `endpoint_sha256` (issue #461).
    ///
    /// The relay native host binds a fresh `ws://127.0.0.1:<port>/<guid>` every
    /// time it starts, so the endpoint alone forgets a session's tabs across a
    /// host restart even though Chrome, and every target id in `target_ids`,
    /// is unchanged. For a relay endpoint this holds the hash of the Chrome
    /// profile's `profileId`, which survives the restart. `None` for anything
    /// that is not a relay profile, and in records written before this field
    /// existed; those still match by endpoint only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browser_sha256: Option<String>,
    target_ids: Vec<String>,
    /// The Chrome tab id each target was last seen in, where it is known
    /// (relay sessions are `cb-tab-<tabId>`), as target id -> tab id (#899).
    ///
    /// `ABExt.tabPresence` proves a tab gone only when Chrome no longer lists
    /// the target AND the exact tab id is missing. A daemon keeps these ids in
    /// memory only; one that idled out took them with it, so a tab closed by
    /// hand afterwards could never be confirmed closed by a later daemon.
    /// Kept here, they seed that read-back. They grant nothing: deletion
    /// rights come from `target_ids` alone, and an id is only ever used for a
    /// target the record grants on the same browser. Absent in records written
    /// before #899 and omitted when empty, so such a record reads (and is
    /// written) exactly as before.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    chrome_tab_ids: BTreeMap<String, i64>,
    /// The targets in `target_ids` this session took over from an ended
    /// session of its project (#937), a subset of `target_ids`. It never
    /// had a page for them, so when the record it took over had no tab id for
    /// one and Chrome no longer lists the target, `close` drops the record
    /// instead of reporting it unverified forever. Grants nothing; omitted
    /// when empty.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    inherited_target_ids: BTreeSet<String>,
}

fn endpoint_sha256(endpoint: &str) -> String {
    format!("{:x}", Sha256::digest(endpoint.as_bytes()))
}

/// The stable key for the browser behind `endpoint`, if it has one: the relay
/// profile the endpoint currently belongs to. A launched browser or a raw CDP
/// port has no such identity and keeps the endpoint-only rule.
fn browser_sha256(endpoint: &str) -> Option<String> {
    crate::connect::relay_profile_id_for_endpoint(endpoint)
        .map(|profile_id| endpoint_sha256(&format!("relay-profile:{profile_id}")))
}

/// Automatic cleanup requires a direct, current-endpoint creation record.
/// A surviving profile, inherited tab, or absent Chrome tab id is insufficient.
pub(crate) struct IdleRecord {
    pub targets: HashSet<String>,
    pub eligible: BTreeMap<String, i64>,
}

pub(crate) fn idle_record(session: &str, endpoint: &str) -> Option<IdleRecord> {
    let record = read_created_target_registry(session)?;
    if record.endpoint_sha256 != endpoint_sha256(endpoint)
        || get_kept_tabs_path(session).try_exists().ok()?
    {
        return None;
    }
    let claimed = targets_claimed_by_other_sessions(session).ok()?;
    let targets: HashSet<_> = record.target_ids.into_iter().collect();
    let eligible = record
        .chrome_tab_ids
        .into_iter()
        .filter(|(target, _)| {
            targets.contains(target)
                && !record.inherited_target_ids.contains(target)
                && !claimed.contains(target)
        })
        .collect();
    Some(IdleRecord { targets, eligible })
}

fn read_created_target_registry(session: &str) -> Option<CreatedTargetRegistry> {
    fs::read_to_string(get_created_targets_path(session))
        .ok()
        .and_then(|value| serde_json::from_str::<CreatedTargetRegistry>(&value).ok())
}

/// How a session's record relates to the browser behind `endpoint`.
#[derive(Debug, PartialEq, Eq)]
enum RegistryOwnership {
    /// Recorded on this endpoint: every recorded target.
    SameEndpoint(HashSet<String>),
    /// Recorded under the same relay profile on an earlier endpoint (the relay
    /// host restarted): the recorded targets no other session claims. The
    /// record must be rewritten to exactly this set before it grants anything.
    Reassociated(HashSet<String>),
    /// Another browser, or no way to tell: nothing.
    Unrelated,
}

/// Which recorded targets a session may treat as its own on `endpoint`.
///
/// - Same endpoint: every recorded target, as before.
/// - Different endpoint, same relay profile (the relay host restarted): the
///   recorded targets, minus any another session's record also claims. Target
///   ids come from Chrome and do not change when the relay does, so these are
///   the same tabs; a tab some other session records is never taken over.
/// - Anything else, including an old record with no browser identity: none.
///   Unknown fails closed, because these ids carry deletion rights. If the
///   other sessions' claims cannot be read in full, that is an error, never
///   "no claims".
fn owned_registry_targets(
    registry: &CreatedTargetRegistry,
    endpoint: &str,
    browser: Option<&str>,
    claimed_by_others: impl FnOnce() -> Result<HashSet<String>, String>,
) -> Result<RegistryOwnership, String> {
    if registry.endpoint_sha256 == endpoint_sha256(endpoint) {
        return Ok(RegistryOwnership::SameEndpoint(
            registry.target_ids.iter().cloned().collect(),
        ));
    }
    match (registry.browser_sha256.as_deref(), browser) {
        (Some(recorded), Some(current)) if recorded == current => {
            let claimed = claimed_by_others()?;
            Ok(RegistryOwnership::Reassociated(
                registry
                    .target_ids
                    .iter()
                    .filter(|target_id| !claimed.contains(*target_id))
                    .cloned()
                    .collect(),
            ))
        }
        _ => Ok(RegistryOwnership::Unrelated),
    }
}

pub(crate) const CREATED_TARGETS_SUFFIX: &str = ".created-targets.json";

/// Target ids that any session other than `session` records as created.
fn targets_claimed_by_other_sessions(session: &str) -> Result<HashSet<String>, String> {
    targets_claimed_by_other_sessions_in(&get_socket_dir(), session)
}

/// Every other session's claims in `dir`. Fails if any of them cannot be
/// known: the directory or an entry cannot be read, or another session's
/// record is unreadable or corrupt. A record removed between listing and
/// reading has dropped its claim and counts as none.
fn targets_claimed_by_other_sessions_in(
    dir: &Path,
    session: &str,
) -> Result<HashSet<String>, String> {
    let own = format!("{session}{CREATED_TARGETS_SUFFIX}");
    let entries = fs::read_dir(dir)
        .map_err(|error| format!("cannot list other sessions in {}: {error}", dir.display()))?;
    let mut claimed = HashSet::new();
    for entry in entries {
        let entry = entry
            .map_err(|error| format!("cannot list other sessions in {}: {error}", dir.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            if name.to_string_lossy().ends_with(CREATED_TARGETS_SUFFIX) {
                return Err(format!(
                    "cannot read the session record {}",
                    entry.path().display()
                ));
            }
            continue;
        };
        if !name.ends_with(CREATED_TARGETS_SUFFIX) || name == own {
            continue;
        }
        let text = match fs::read_to_string(entry.path()) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "cannot read the session record {}: {error}",
                    entry.path().display()
                ))
            }
        };
        let registry = serde_json::from_str::<CreatedTargetRegistry>(&text).map_err(|error| {
            format!(
                "the session record {} is corrupt: {error}",
                entry.path().display()
            )
        })?;
        claimed.extend(registry.target_ids);
    }
    Ok(claimed)
}

/// The target IDs a session has recorded as created, whatever endpoint it was
/// on. Only for telling the user whose tab something is; never for permission.
pub fn created_target_ids(session: &str) -> HashSet<String> {
    read_created_target_registry(session)
        .map(|registry| registry.target_ids.into_iter().collect())
        .unwrap_or_default()
}

/// Every other session's recorded created targets, as target id → session
/// name, read from the ownership records in the socket dir. Best effort: an
/// unreadable record is skipped. Only for telling the agent and the user
/// whose a tab is (`tab list --all`, `--force` results); never for permission.
pub fn created_targets_by_other_sessions(own: &str) -> std::collections::HashMap<String, String> {
    created_targets_by_other_sessions_in(&get_socket_dir(), own)
}

fn created_targets_by_other_sessions_in(
    dir: &Path,
    own: &str,
) -> std::collections::HashMap<String, String> {
    let mut by_target = std::collections::HashMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return by_target;
    };
    let mut sessions: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()?
                .strip_suffix(CREATED_TARGETS_SUFFIX)
                .map(str::to_string)
        })
        .filter(|session| session != own)
        .collect();
    // Deterministic when two records name one target.
    sessions.sort();
    for session in sessions {
        let Some(registry) =
            fs::read_to_string(dir.join(format!("{session}{CREATED_TARGETS_SUFFIX}")))
                .ok()
                .and_then(|text| serde_json::from_str::<CreatedTargetRegistry>(&text).ok())
        else {
            continue;
        };
        for target in registry.target_ids {
            by_target.entry(target).or_insert_with(|| session.clone());
        }
    }
    by_target
}

/// Read the target IDs this named session created in an earlier daemon lifetime.
/// Missing, malformed, or mismatched state fails closed: no tab receives
/// deletion rights. A record from the same relay profile on a restarted relay
/// host still matches (issue #461); see [`owned_registry_targets`].
pub fn read_created_targets(session: &str, endpoint: &str) -> HashSet<String> {
    read_created_targets_in(session, endpoint, browser_sha256(endpoint).as_deref()).unwrap_or_else(
        |error| {
            eprintln!("tab ownership for session {session} was not restored: {error}");
            HashSet::new()
        },
    )
}

/// [`read_created_targets`] with the browser identity given. `Err` grants no
/// rights and leaves the record as it was.
fn read_created_targets_in(
    session: &str,
    endpoint: &str,
    browser: Option<&str>,
) -> Result<HashSet<String>, String> {
    let Some(registry) = read_created_target_registry(session) else {
        return Ok(HashSet::new());
    };
    match owned_registry_targets(&registry, endpoint, browser, || {
        targets_claimed_by_other_sessions(session)
    })? {
        RegistryOwnership::SameEndpoint(targets) => {
            // Migrate a record from before #461 to carry the profile key, so
            // it survives the next relay restart.
            if !targets.is_empty() && registry.browser_sha256.is_none() && browser.is_some() {
                write_created_targets_in(session, endpoint, browser, &targets)
                    .map_err(|error| format!("could not update the record: {error}"))?;
            }
            Ok(targets)
        }
        RegistryOwnership::Reassociated(targets) => {
            // Re-key the record to the current endpoint holding exactly what
            // re-association granted, before granting it. When another
            // session's claim took every id, this removes the record: the
            // rights are gone for good, and do not come back later once that
            // other record is gone while the tab is still open.
            write_created_targets_in(session, endpoint, browser, &targets)
                .map_err(|error| format!("could not re-key the record: {error}"))?;
            Ok(targets)
        }
        RegistryOwnership::Unrelated => Ok(HashSet::new()),
    }
}

/// Persist deletion rights across daemon restarts. An empty set removes the
/// sidecar so stale session names do not accumulate empty registry files.
pub fn write_created_targets(
    session: &str,
    endpoint: &str,
    targets: &HashSet<String>,
) -> Result<(), String> {
    write_created_targets_with_tabs(session, endpoint, targets, &HashMap::new())
}

/// [`write_created_targets`], also recording the Chrome tab ids in `tabs`
/// (target id -> tab id) for the targets in `targets` (#899). Ids the record
/// already holds for targets it keeps, on the same browser, are kept unless
/// `tabs` names a newer one, so a writer that does not know them (a sweep,
/// a close over a new connection) never erases them.
pub fn write_created_targets_with_tabs(
    session: &str,
    endpoint: &str,
    targets: &HashSet<String>,
    tabs: &HashMap<String, i64>,
) -> Result<(), String> {
    let browser = if targets.is_empty() {
        None
    } else {
        browser_sha256(endpoint)
    };
    write_created_targets_with_tabs_in(session, endpoint, browser.as_deref(), targets, tabs)
}

/// The Chrome tab ids the session's record keeps (#899), as target id ->
/// tab id, when the record belongs to the browser behind `endpoint` (the same
/// endpoint, or the same relay profile). Anything else, or no record: none.
/// Only for reading a tab back by its id; callers use them only for targets
/// they already hold rights to.
pub fn created_target_chrome_tabs(session: &str, endpoint: &str) -> HashMap<String, i64> {
    created_target_chrome_tabs_in(session, endpoint, browser_sha256(endpoint).as_deref())
}

fn created_target_chrome_tabs_in(
    session: &str,
    endpoint: &str,
    browser: Option<&str>,
) -> HashMap<String, i64> {
    match read_created_target_registry(session) {
        Some(registry) if same_recorded_browser(&registry, endpoint, browser) => registry
            .chrome_tab_ids
            .into_iter()
            .filter(|(target, _)| registry.target_ids.contains(target))
            .collect(),
        _ => HashMap::new(),
    }
}

/// The targets of the session's record that it took over from an ended
/// session of its project (#937), when the record belongs to the browser
/// behind `endpoint`. Anything else, or no record: none.
pub fn created_target_inherited(session: &str, endpoint: &str) -> HashSet<String> {
    match read_created_target_registry(session) {
        Some(registry)
            if same_recorded_browser(&registry, endpoint, browser_sha256(endpoint).as_deref()) =>
        {
            registry
                .inherited_target_ids
                .into_iter()
                .filter(|target| registry.target_ids.contains(target))
                .collect()
        }
        _ => HashSet::new(),
    }
}

/// Whether `registry` was recorded on the browser behind `endpoint`: the same
/// endpoint, or the same relay profile (#461).
fn same_recorded_browser(
    registry: &CreatedTargetRegistry,
    endpoint: &str,
    browser: Option<&str>,
) -> bool {
    registry.endpoint_sha256 == endpoint_sha256(endpoint)
        || (registry.browser_sha256.is_some() && registry.browser_sha256.as_deref() == browser)
}

fn write_created_targets_in(
    session: &str,
    endpoint: &str,
    browser: Option<&str>,
    targets: &HashSet<String>,
) -> Result<(), String> {
    write_created_targets_with_tabs_in(session, endpoint, browser, targets, &HashMap::new())
}

fn write_created_targets_with_tabs_in(
    session: &str,
    endpoint: &str,
    browser: Option<&str>,
    targets: &HashSet<String>,
    tabs: &HashMap<String, i64>,
) -> Result<(), String> {
    let path = get_created_targets_path(session);
    if targets.is_empty() {
        // A session with no tabs left has nothing to be swept for.
        let _ = fs::remove_file(get_socket_dir().join(format!("{session}.activity")));
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        };
    }
    fs::create_dir_all(get_socket_dir()).map_err(|error| error.to_string())?;
    let mut target_ids: Vec<String> = targets.iter().cloned().collect();
    target_ids.sort_unstable();
    // Carry over the tab ids of targets the record keeps on the same browser;
    // a newer id in `tabs` wins.
    let mut chrome_tab_ids: BTreeMap<String, i64> = read_created_target_registry(session)
        .filter(|previous| same_recorded_browser(previous, endpoint, browser))
        .map(|previous| previous.chrome_tab_ids)
        .unwrap_or_default();
    chrome_tab_ids.extend(tabs.iter().map(|(target, tab)| (target.clone(), *tab)));
    chrome_tab_ids.retain(|target, _| targets.contains(target));
    // Which of them were taken over from an ended session (#937), likewise.
    let mut inherited_target_ids: BTreeSet<String> = read_created_target_registry(session)
        .filter(|previous| same_recorded_browser(previous, endpoint, browser))
        .map(|previous| previous.inherited_target_ids)
        .unwrap_or_default();
    inherited_target_ids.retain(|target| targets.contains(target));
    let encoded = serde_json::to_vec(&CreatedTargetRegistry {
        endpoint_sha256: endpoint_sha256(endpoint),
        browser_sha256: browser.map(str::to_string),
        target_ids,
        chrome_tab_ids,
        inherited_target_ids,
    })
    .map_err(|error| error.to_string())?;
    let temporary_path = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&temporary_path).map_err(|error| error.to_string())?;
        file.write_all(&encoded)
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        match fs::rename(&temporary_path, &path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                fs::remove_file(&path).map_err(|error| error.to_string())?;
                fs::rename(&temporary_path, &path).map_err(|error| error.to_string())
            }
            Err(error) => Err(error.to_string()),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary_path);
    }
    result
}

/// Atomically replace `to` with `from` across Unix and Windows (where
/// `fs::rename` fails with `AlreadyExists` when the destination exists).
pub(crate) fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(to);
            fs::rename(from, to)
        }
        Err(error) => Err(error),
    }
}

/// Rotate `path` to `<path>.1` when its size reaches `max_bytes`.
/// Never follows symlinks. Returns `true` when rotation occurred.
pub(crate) fn rotate_log_if_oversized(path: &Path, max_bytes: u64) -> bool {
    if max_bytes == 0 {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < max_bytes {
        return false;
    }
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    replace_file(path, Path::new(&rotated)).is_ok()
}

/// Environment variable overriding the stale session sidecar GC TTL in seconds.
/// Default is 86400 (24 hours); `0` disables automatic stale-session GC.
pub const SESSION_GC_TTL_ENV: &str = "AGENT_BROWSER_SESSION_GC_TTL_SECS";
const DEFAULT_SESSION_GC_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const SESSION_GC_INTERVAL: Duration = Duration::from_secs(60 * 60);
const SESSION_GC_STAMP_FILE: &str = ".session-gc";

/// Summary of one stale-session garbage-collection pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionGcReport {
    pub sessions_pruned: usize,
    pub files_removed: usize,
}

const PROTECTED_SESSION_SUFFIXES: &[&str] = &[
    ".created-targets.json",
    ".adopted-targets.json",
    ".carried-tabs.json",
    ".kept-tabs.json",
    ".handoff.json",
    ".owner",
    // A session with its own launched browser that nobody closed (`close`
    // clears the marker). Without it the next command would go to the user's
    // Chrome instead.
    ".launched",
];

/// A session's choice of Chrome profile, kept until the session has ended.
const PROFILE_PIN_SUFFIXES: &[&str] = &[".relay-profile", ".profile"];

/// What a session coming back after a while still needs: the project group it
/// joined, and the notes that say another session closed or took its tabs.
const LONG_LIVED_SUFFIXES: &[&str] = &[".group", ".reaped", ".moved-to"];
const LONG_LIVED_TTL: Duration = Duration::from_secs(30 * 24 * 3600);

/// Lock files locked in canonical order before deleting a stale session's files.
const SESSION_LOCK_SUFFIXES: &[&str] = &[".lifecycle.lock", ".binding.lock", ".clients.lock"];

/// Non-ownership per-session sidecar suffixes (longest-first). `.title` is
/// left out: the name the user gave a session outlives its daemon.
const PRUNABLE_SESSION_SUFFIXES: &[&str] = &[
    ".upgrade-handoff.json",
    ".last-commands.json",
    ".browser-profile",
    ".daemon-version",
    ".relay-profile",
    ".no-current-tab",
    ".legacy-label",
    ".handoff-done",
    ".restore-url",
    ".origin.json",
    ".stream-token",
    ".extensions",
    ".activity",
    ".moved-to",
    ".provider",
    ".version",
    ".profile",
    ".reaped",
    ".stream",
    ".engine",
    ".ended",
    ".group",
    ".caps",
    ".sock",
    ".port",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidecarKind {
    Pid,
    Protected,
    Lock,
    Prunable { is_socket: bool },
    DebugLog,
    TempFile { pid: u32 },
}

fn classify_session_entry(name: &str) -> Option<(&str, SidecarKind)> {
    if let Some((session, pid)) = name.rsplit_once(".stream-token.tmp.") {
        let pid = pid.parse().ok()?;
        return (!session.is_empty()).then_some((session, SidecarKind::TempFile { pid }));
    }
    if let Some(without_tmp) = name.strip_suffix(".tmp") {
        if let Some((prefix, pid_str)) = without_tmp.rsplit_once('.') {
            if let Ok(pid) = pid_str.parse::<u32>() {
                let session = prefix
                    .strip_suffix(".last-commands.json")
                    .or_else(|| prefix.strip_suffix(".created-targets.json"))
                    .filter(|s| !s.is_empty() && *s != "dashboard")?;
                return Some((session, SidecarKind::TempFile { pid }));
            }
        }
        return None;
    }

    for suffix in PROTECTED_SESSION_SUFFIXES {
        if let Some(session) = name.strip_suffix(suffix) {
            if !session.is_empty() && session != "dashboard" {
                return Some((session, SidecarKind::Protected));
            }
            return None;
        }
    }

    for suffix in SESSION_LOCK_SUFFIXES {
        if let Some(session) = name.strip_suffix(suffix) {
            if !session.is_empty() && session != "dashboard" {
                return Some((session, SidecarKind::Lock));
            }
            return None;
        }
    }

    if let Some(session) = name.strip_suffix(".pid") {
        if !session.is_empty() && session != "dashboard" {
            return Some((session, SidecarKind::Pid));
        }
        return None;
    }

    for suffix in PRUNABLE_SESSION_SUFFIXES {
        if let Some(session) = name.strip_suffix(suffix) {
            if !session.is_empty() && session != "dashboard" {
                return Some((
                    session,
                    SidecarKind::Prunable {
                        is_socket: *suffix == ".sock",
                    },
                ));
            }
            return None;
        }
    }

    if let Some(session) = name.strip_suffix(".log") {
        if !session.is_empty()
            && !matches!(
                session,
                "dashboard" | "nm-host" | "connect-mode" | "gui-setup"
            )
        {
            return Some((session, SidecarKind::DebugLog));
        }
    }

    None
}

fn session_gc_ttl_from(raw: Option<&str>) -> Option<Duration> {
    match raw.map(str::trim) {
        None | Some("") => Some(DEFAULT_SESSION_GC_TTL),
        Some(raw) => match raw.parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(Duration::from_secs(secs)),
            // A typo keeps the default rather than silently turning GC off.
            Err(_) => Some(DEFAULT_SESSION_GC_TTL),
        },
    }
}

fn session_gc_ttl() -> Option<Duration> {
    session_gc_ttl_from(env::var(SESSION_GC_TTL_ENV).ok().as_deref())
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn stamp_due(last_secs: Option<u64>, now_secs: u64, interval: Duration) -> bool {
    match last_secs {
        None => true,
        Some(last) => match now_secs.checked_sub(last) {
            Some(elapsed) => elapsed >= interval.as_secs(),
            // Clock moved backward; run and refresh the stamp so GC is never wedged.
            None => true,
        },
    }
}

/// Fast check (one file read, no lock) for whether periodic stale-session GC is due.
pub fn session_gc_due() -> bool {
    if session_gc_ttl().is_none() {
        return false;
    }
    let dir = get_socket_dir();
    if !dir.is_dir() {
        return false;
    }
    let last = fs::read_to_string(dir.join(SESSION_GC_STAMP_FILE))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    stamp_due(last, unix_secs(SystemTime::now()), SESSION_GC_INTERVAL)
}

/// Periodically prune stale sidecar files left behind by ended sessions (#1018).
/// Throttled to once per hour via `<socket_dir>/.session-gc` so normal commands
/// never pay for directory walks.
pub fn maybe_gc_stale_sessions(exclude_session: Option<&str>) -> Option<SessionGcReport> {
    let ttl = session_gc_ttl()?;
    let dir = get_socket_dir();
    maybe_gc_stale_sessions_in(
        &dir,
        SystemTime::now(),
        ttl,
        SESSION_GC_INTERVAL,
        exclude_session,
    )
}

/// Unthrottled stale-session GC pass (used by explicit `chrome-use session prune`).
pub fn gc_stale_sessions_now(exclude_session: Option<&str>) -> SessionGcReport {
    let ttl = session_gc_ttl().unwrap_or(DEFAULT_SESSION_GC_TTL);
    gc_stale_sessions_in(&get_socket_dir(), SystemTime::now(), ttl, exclude_session)
}

fn maybe_gc_stale_sessions_in(
    dir: &Path,
    now: SystemTime,
    ttl: Duration,
    interval: Duration,
    exclude_session: Option<&str>,
) -> Option<SessionGcReport> {
    if !dir.is_dir() {
        return None;
    }
    let now_secs = unix_secs(now);
    let stamp_path = dir.join(SESSION_GC_STAMP_FILE);
    let last = fs::read_to_string(&stamp_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    if !stamp_due(last, now_secs, interval) {
        return None;
    }

    let mut stamp_opts = fs::OpenOptions::new();
    stamp_opts
        .read(true)
        .write(true)
        .create(true)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        stamp_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let stamp_file = stamp_opts.open(&stamp_path).ok()?;
    // Non-blocking: if another daemon is sweeping right now, skip.
    stamp_file.try_lock().ok()?;
    // Wrap in FileLockGuard so Drop explicitly unlocks even if another thread
    // forked a child between open and exec.
    let mut stamp_guard = FileLockGuard { file: stamp_file };
    let mut raw = String::new();
    let _ = stamp_guard.file.read_to_string(&mut raw);
    let locked_last = raw.trim().parse::<u64>().ok();
    if !stamp_due(locked_last, now_secs, interval) {
        return None;
    }

    let report = gc_stale_sessions_in(dir, now, ttl, exclude_session);
    let _ = stamp_guard.file.set_len(0);
    let _ = std::io::Seek::seek(&mut stamp_guard.file, std::io::SeekFrom::Start(0));
    let _ = write!(stamp_guard.file, "{now_secs}");
    Some(report)
}

#[derive(Default)]
struct SessionGcCandidate {
    non_lock_files: Vec<PathBuf>,
    has_protected_record: bool,
    has_live_pid: bool,
    latest_mtime: Option<SystemTime>,
    unreadable_mtime: bool,
}

impl SessionGcCandidate {
    fn observe_mtime(&mut self, meta: &fs::Metadata) {
        match meta.modified() {
            Ok(mtime) => {
                self.latest_mtime = Some(match self.latest_mtime {
                    Some(prev) if prev > mtime => prev,
                    _ => mtime,
                });
            }
            Err(_) => self.unreadable_mtime = true,
        }
    }
}

fn is_older_than(mtime: SystemTime, now: SystemTime, ttl: Duration) -> bool {
    now.duration_since(mtime).is_ok_and(|age| age >= ttl)
}

fn meta_matches_sidecar(meta: &fs::Metadata, kind: SidecarKind) -> bool {
    if meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    match kind {
        SidecarKind::Prunable { is_socket: true } => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                meta.is_file() || meta.file_type().is_socket()
            }
            #[cfg(not(unix))]
            {
                meta.is_file()
            }
        }
        _ => meta.is_file(),
    }
}

/// Remove stale per-session sidecar files under `dir` whose sessions have no
/// live daemon, no active CLI client, no tab-ownership or handoff records, and
/// no sidecar modified within `ttl`.
pub fn gc_stale_sessions_in(
    dir: &Path,
    now: SystemTime,
    ttl: Duration,
    exclude_session: Option<&str>,
) -> SessionGcReport {
    let mut report = SessionGcReport::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return report;
    };

    let mut candidates: BTreeMap<String, SessionGcCandidate> = BTreeMap::new();
    let mut debug_logs: HashMap<String, (PathBuf, fs::Metadata)> = HashMap::new();

    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some((session, kind)) = classify_session_entry(&name) else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta_matches_sidecar(&meta, kind) {
            continue;
        }
        if kind == SidecarKind::DebugLog {
            debug_logs.insert(session.to_string(), (path, meta));
            continue;
        }

        let cand = candidates.entry(session.to_string()).or_default();
        cand.observe_mtime(&meta);
        match kind {
            SidecarKind::Protected => {
                cand.has_protected_record = true;
            }
            SidecarKind::Pid => {
                if let Some(pid) = fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                {
                    if is_pid_alive(pid) {
                        cand.has_live_pid = true;
                    }
                }
                cand.non_lock_files.push(path);
            }
            SidecarKind::TempFile { pid } => {
                if is_pid_alive(pid) {
                    cand.has_live_pid = true;
                }
                cand.non_lock_files.push(path);
            }
            SidecarKind::Lock => {}
            SidecarKind::Prunable { .. } => {
                cand.non_lock_files.push(path);
            }
            SidecarKind::DebugLog => unreachable!(),
        }
    }

    // Only attach `<session>.log` to sessions discovered via unambiguous
    // sidecars so unrelated `*.log` files are never touched.
    for (session, (path, meta)) in debug_logs {
        if let Some(cand) = candidates.get_mut(&session) {
            cand.observe_mtime(&meta);
            cand.non_lock_files.push(path);
        }
    }

    for (session, cand) in candidates {
        if exclude_session == Some(session.as_str()) {
            continue;
        }
        if cand.has_live_pid || cand.has_protected_record || cand.unreadable_mtime {
            continue;
        }
        let Some(latest) = cand.latest_mtime else {
            continue;
        };
        if !is_older_than(latest, now, ttl) {
            continue;
        }

        // Acquire non-blocking exclusive locks on every existing session lock
        // file in canonical order so we never collide with a concurrent CLI or
        // daemon starting up for this session.
        let mut locked_paths: Vec<(PathBuf, FileLockGuard)> = Vec::new();
        let mut busy = false;
        for suffix in SESSION_LOCK_SUFFIXES {
            let lock_path = dir.join(format!("{session}{suffix}"));
            let Ok(meta) = fs::symlink_metadata(&lock_path) else {
                continue;
            };
            if !meta.is_file() || meta.file_type().is_symlink() {
                continue;
            }
            let file = match fs::OpenOptions::new().write(true).open(&lock_path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    busy = true;
                    break;
                }
            };
            if file.try_lock().is_err() {
                busy = true;
                break;
            }
            let guard = FileLockGuard { file };
            if !same_file_identity(&guard.file, &lock_path) {
                busy = true;
                break;
            }
            locked_paths.push((lock_path, guard));
        }
        if busy {
            continue;
        }

        // Re-verify under the locks that the session did not become active,
        // gain ownership records, or receive any fresh writes.
        let became_protected = PROTECTED_SESSION_SUFFIXES
            .iter()
            .any(|suffix| fs::symlink_metadata(dir.join(format!("{session}{suffix}"))).is_ok());
        if became_protected {
            continue;
        }
        let pid_path = dir.join(format!("{session}.pid"));
        if let Some(pid) = fs::read_to_string(&pid_path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            if is_pid_alive(pid) {
                continue;
            }
        }
        let still_stale = cand
            .non_lock_files
            .iter()
            .chain(locked_paths.iter().map(|(p, _)| p))
            .all(|path| match fs::symlink_metadata(path) {
                Ok(meta) => meta
                    .modified()
                    .is_ok_and(|mtime| is_older_than(mtime, now, ttl)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
            });
        if !still_stale {
            continue;
        }

        let ended = dir.join(format!("{session}.ended")).exists();
        let mut removed = 0usize;
        for path in &cand.non_lock_files {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !ended && PROFILE_PIN_SUFFIXES.iter().any(|s| name.ends_with(s)) {
                continue;
            }
            if LONG_LIVED_SUFFIXES.iter().any(|s| name.ends_with(s))
                && !fs::symlink_metadata(path)
                    .and_then(|meta| meta.modified())
                    .is_ok_and(|mtime| is_older_than(mtime, now, ttl.max(LONG_LIVED_TTL)))
            {
                continue;
            }
            if fs::remove_file(path).is_ok() {
                removed += 1;
            }
        }

        // Remove lock files last (.clients.lock, .binding.lock, .lifecycle.lock).
        #[cfg(unix)]
        {
            for (lock_path, _) in locked_paths.iter().rev() {
                if fs::remove_file(lock_path).is_ok() {
                    removed += 1;
                }
            }
            drop(locked_paths);
        }
        // Elsewhere a waiter cannot tell that the file it locked was removed,
        // and two processes could each hold "the" lock. Empty files stay.
        #[cfg(not(unix))]
        drop(locked_paths);

        if removed > 0 {
            report.sessions_pruned += 1;
            report.files_removed += removed;
        }
    }

    report
}

/// Clean up stale socket and PID files for a session
pub fn cleanup_stale_files(session: &str) {
    cleanup_stale_runtime_files(session);
    remove_browser_profile_record(session);
    let _ = fs::remove_file(get_profile_path(session));
    let _ = fs::remove_file(get_relay_profile_path(session));
    // A failed `adopt`'s no-current-tab state (#507) ends with the session.
    let _ = fs::remove_file(get_socket_dir().join(format!("{session}.no-current-tab")));
}

/// Which Chrome profile the session used and why (#437); the next first
/// attach decides again.
fn remove_browser_profile_record(session: &str) {
    let _ = fs::remove_file(get_socket_dir().join(format!("{}.browser-profile", session)));
}

/// [`cleanup_stale_files`] minus everything that records what the session is
/// bound to (`.profile`, `.relay-profile`, `.browser-profile`): only the
/// daemon's runtime files. Used by the spawn path, which replaces the binding
/// itself, and by relay recovery, which must leave it untouched.
fn cleanup_stale_runtime_files(session: &str) {
    let pid_path = get_pid_path(session);
    let _ = fs::remove_file(&pid_path);
    let version_path = get_version_path(session);
    let _ = fs::remove_file(&version_path);
    let _ = fs::remove_file(crate::upgrade_handoff::caps_path_in(
        &get_socket_dir(),
        session,
    ));
    let stream_path = get_socket_dir().join(format!("{}.stream", session));
    let _ = fs::remove_file(&stream_path);
    let _ = fs::remove_file(session_token_path(&get_socket_dir(), session));
    // Drop the ownership sidecar too (issue #89): a dead session's handoff
    // state must not leak into a fresh same-named session, which would start
    // silently blocked. Absence ⇒ agent-owned, the right default.
    let owner_path = get_socket_dir().join(format!("{}.owner", session));
    let _ = fs::remove_file(&owner_path);
    crate::handoff_wait::clear_sidecars(session);
    // The tab-group label is deliberately NOT removed here. `cleanup_stale_files`
    // also runs when a daemon is merely found stale — including on the very
    // first command of a session, before any daemon exists — so deleting the
    // label here wiped a name the moment it was set: `session name` wrote the
    // sidecar, its own best-effort rename call went through `send_command`,
    // that reached this cleanup, and the file was gone before the ✓ printed.
    // A label is the human's choice rather than daemon state, and a stale one
    // is harmless because the next `session name` replaces it.
    // Note: the .restore-url sidecar is intentionally NOT removed here —
    // it lives across the brief window between killing the old daemon
    // and the new daemon reading it back. The new daemon deletes it after
    // restoring (see actions::auto_launch).

    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        let _ = fs::remove_file(&socket_path);
    }

    #[cfg(windows)]
    {
        let port_path = get_port_path(session);
        let _ = fs::remove_file(&port_path);
    }
}

/// Returns whether a process with the given PID is currently alive.
///
/// On unix, EPERM (process exists but we can't signal it) counts as alive
/// so we don't mis-clean a live daemon owned by a different uid. Only ESRCH
/// ("no such process") is treated as dead.
pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    unsafe {
        if libc::kill(pid as i32, 0) == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle != 0 {
            CloseHandle(handle);
            true
        } else {
            false
        }
    }
}

/// A currently-running daemon session discovered by [`walk_daemons`].
#[derive(Debug, Clone)]
pub struct ActiveSession {
    pub name: String,
    pub pid: u32,
    /// Contents of the session's `.version` file if present and non-empty.
    pub version: Option<String>,
}

/// Why a session's sidecar files were cleaned up during a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanReason {
    /// The `.pid` file referenced a process that no longer exists.
    ProcessGone,
    /// The `.pid` file could not be parsed as a PID.
    UnreadablePidFile,
    /// A `.sock` file had no corresponding `.pid` file (unix only).
    OrphanedSocket,
    /// The `dashboard.pid` referenced a process that no longer exists.
    DashboardGone,
}

/// A session whose sidecar files were removed as a side effect of a walk.
#[derive(Debug, Clone)]
pub struct CleanedSession {
    pub name: String,
    pub reason: CleanReason,
}

/// Information about the standalone dashboard process, if any.
#[derive(Debug, Clone, Copy)]
pub struct DashboardInfo {
    pub pid: u32,
    pub alive: bool,
}

/// Snapshot of daemon state under [`get_socket_dir()`] after a walk. Stale
/// sidecar files are cleaned up as a side effect and recorded in `cleaned`.
#[derive(Debug, Default)]
pub struct DaemonInventory {
    pub sessions: Vec<ActiveSession>,
    pub cleaned: Vec<CleanedSession>,
    pub dashboard: Option<DashboardInfo>,
}

/// Read the session's `.version` sidecar if present and non-empty.
pub fn read_session_version(session: &str) -> Option<String> {
    let path = get_socket_dir().join(format!("{}.version", session));
    fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Walk the socket directory and classify each `.pid` / `.sock` entry.
///
/// - Live daemons go into `sessions` with their `.version` file contents.
/// - Stale entries (process gone, unreadable pid, orphaned `.sock`) are
///   cleaned via [`cleanup_stale_files`] and recorded in `cleaned`.
/// - `dashboard.pid` lands in `dashboard` with liveness info; if the
///   process is gone, the pid file is removed and a `DashboardGone` entry
///   is added to `cleaned`.
///
/// If the socket directory doesn't exist, returns an empty inventory with
/// no side effects.
/// Names of sessions whose daemon is alive, read only: unlike
/// [`walk_daemons`] it never removes another session's files, so a daemon can
/// call it (from a blocking task) without disturbing a session that is
/// starting up.
/// The one session name to move to when `session` is stuck: `foo` → `foo-2`,
/// `foo-2` → `foo-3`, so following the advice twice does not chain suffixes.
/// Mark this process's stdin/stdout/stderr handles as not inheritable, so a
/// long-lived child spawned with handle inheritance does not keep the
/// caller's pipes open (#392).
#[cfg(windows)]
fn clear_std_handle_inheritance() {
    use windows_sys::Win32::Foundation::{
        SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle and SetHandleInformation take no pointers; a
        // null or invalid handle makes SetHandleInformation fail harmlessly.
        unsafe {
            let h = GetStdHandle(which);
            if h != 0 && h != INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

pub fn successor_session(session: &str) -> String {
    match session.rsplit_once('-') {
        Some((base, n)) if !base.is_empty() => match n.parse::<u32>() {
            Ok(n) => format!("{base}-{}", n + 1),
            Err(_) => format!("{session}-2"),
        },
        _ => format!("{session}-2"),
    }
}

pub fn live_session_names() -> Vec<String> {
    let Ok(entries) = fs::read_dir(get_socket_dir()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let session = name.strip_suffix(".pid").filter(|s| !s.is_empty())?;
            if session == "dashboard" {
                return None;
            }
            let pid = fs::read_to_string(entry.path())
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()?;
            is_pid_alive(pid).then(|| session.to_string())
        })
        .collect()
}

pub fn walk_daemons() -> DaemonInventory {
    let socket_dir = get_socket_dir();
    let mut inventory = DaemonInventory::default();

    let entries = match fs::read_dir(&socket_dir) {
        Ok(e) => e,
        Err(_) => return inventory,
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();

        if name == "dashboard.pid" {
            if let Ok(s) = fs::read_to_string(entry.path()) {
                if let Ok(pid) = s.trim().parse::<u32>() {
                    let alive = is_pid_alive(pid);
                    inventory.dashboard = Some(DashboardInfo { pid, alive });
                    if !alive {
                        let _ = fs::remove_file(entry.path());
                        let _ = fs::remove_file(dashboard_token_path(&get_socket_dir()));
                        inventory.cleaned.push(CleanedSession {
                            name: "dashboard".to_string(),
                            reason: CleanReason::DashboardGone,
                        });
                    }
                }
            }
            continue;
        }

        let session_name = match name.strip_suffix(".pid") {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => continue,
        };

        let pid = match fs::read_to_string(entry.path())
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            Some(p) => p,
            None => {
                cleanup_stale_files(&session_name);
                inventory.cleaned.push(CleanedSession {
                    name: session_name,
                    reason: CleanReason::UnreadablePidFile,
                });
                continue;
            }
        };

        if !is_pid_alive(pid) {
            cleanup_stale_files(&session_name);
            inventory.cleaned.push(CleanedSession {
                name: session_name,
                reason: CleanReason::ProcessGone,
            });
            continue;
        }

        let version = read_session_version(&session_name);
        inventory.sessions.push(ActiveSession {
            name: session_name,
            pid,
            version,
        });
    }

    // Orphaned .sock files without a corresponding .pid (unix only).
    #[cfg(unix)]
    if let Ok(entries) = fs::read_dir(&socket_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(session_name) = name.strip_suffix(".sock") {
                if session_name.is_empty() {
                    continue;
                }
                let pid_path = socket_dir.join(format!("{}.pid", session_name));
                if !pid_path.exists() {
                    cleanup_stale_files(session_name);
                    inventory.cleaned.push(CleanedSession {
                        name: session_name.to_string(),
                        reason: CleanReason::OrphanedSocket,
                    });
                }
            }
        }
    }

    inventory
}

#[cfg(windows)]
fn get_port_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{}.port", session))
}

#[cfg(windows)]
/// The port a daemon for `session` PREFERS to bind. Mirrors the daemon's own
/// copy in `native/daemon.rs`, which a test pins to this one.
///
/// Below 49152 on purpose: the old 49152-65534 range is the Windows ephemeral
/// range that the OS hands to every other program's sockets, so the preferred
/// port was routinely occupied by something unrelated (#327).
pub fn get_port_for_session(session: &str) -> u16 {
    let mut hash: i32 = 0;
    for c in session.chars() {
        hash = ((hash << 5).wrapping_sub(hash)).wrapping_add(c as i32);
    }
    // Take the absolute modulo first, then cast to u16.
    // `unsigned_abs()` handles i32::MIN safely.
    21000 + ((hash.unsigned_abs() % 11000) as u16)
}

/// The port a daemon for `session` has ANNOUNCED, from the `.port` file it
/// writes once it is listening. `None` when no daemon has announced one.
///
/// It used to fall back to `get_port_for_session` when the file was missing,
/// and that fallback is the Windows hang in #327. The derived port lives in
/// 49152-65534 — the Windows ephemeral range, which is exactly what the OS
/// hands out to every other program's sockets — so on a busy box an unrelated
/// process is routinely already listening there. Connecting then SUCCEEDS
/// against a stranger: `daemon_ready` reports a healthy daemon, no daemon is
/// started, the command is written, and nothing ever answers. That is the
/// reported symptom exactly — a first command on a fresh session name hanging
/// with no output and no error, indefinitely.
///
/// The `.port` file is the only evidence that the listener on a port is ours,
/// so it is now the only source. A missing file means "no daemon yet", which
/// the callers turn into "start one" instead of "connect to whoever is there".
#[cfg(windows)]
pub fn announced_port(session: &str) -> Option<u16> {
    fs::read_to_string(get_port_path(session))
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|port| *port != 0)
}

/// The announced port, or the derived one for display/diagnostics only.
///
/// Never use this to decide whether to CONNECT — see [`announced_port`].
#[cfg(windows)]
pub fn resolve_port(session: &str) -> u16 {
    announced_port(session).unwrap_or_else(|| get_port_for_session(session))
}

pub fn daemon_ready(session: &str) -> bool {
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        UnixStream::connect(&socket_path).is_ok()
    }
    #[cfg(windows)]
    {
        // Only a port the daemon announced counts. Probing the derived port
        // would call a stranger's listener a ready daemon (#327).
        let Some(port) = announced_port(session) else {
            return false;
        };
        TcpStream::connect_timeout(
            &format!("127.0.0.1:{}", port).parse().unwrap(),
            Duration::from_millis(50),
        )
        .is_ok()
    }
}

/// Result of ensure_daemon indicating whether a new daemon was started
pub struct DaemonResult {
    /// True if we connected to an existing daemon, false if we started a new one
    pub already_running: bool,
}

/// Options forwarded to the daemon process as environment variables.
/// Note: `confirm_interactive` is intentionally absent -- it is a CLI-side
/// UX concern (prompting the user on stdin) and not a daemon configuration.
/// The daemon only needs `confirm_actions` to gate action categories.
pub struct DaemonOptions<'a> {
    pub headed: bool,
    pub debug: bool,
    pub executable_path: Option<&'a str>,
    pub extensions: &'a [String],
    pub init_scripts: &'a [String],
    pub enable: &'a [String],
    pub args: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub proxy: Option<&'a str>,
    pub proxy_bypass: Option<&'a str>,
    pub proxy_username: Option<&'a str>,
    pub proxy_password: Option<&'a str>,
    pub ignore_https_errors: bool,
    pub allow_file_access: bool,
    pub hide_scrollbars: bool,
    pub profile: Option<&'a str>,
    pub state: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub device: Option<&'a str>,
    pub session_name: Option<&'a str>,
    pub download_path: Option<&'a str>,
    pub allowed_domains: Option<&'a [String]>,
    pub action_policy: Option<&'a str>,
    pub confirm_actions: Option<&'a str>,
    pub engine: Option<&'a str>,
    pub auto_connect: bool,
    pub force_launch: bool,
    pub idle_timeout: Option<&'a str>,
    pub default_timeout: Option<u64>,
    pub cdp: Option<&'a str>,
    pub no_auto_dialog: bool,
}

fn apply_daemon_env(cmd: &mut Command, session: &str, opts: &DaemonOptions) {
    cmd.env("AGENT_BROWSER_DAEMON", "1")
        .env("AGENT_BROWSER_SESSION", session)
        // For `op` only (`auth login --1password`): the daemon never runs it,
        // and must not keep a token that reads the user's vault.
        .env_remove("OP_SERVICE_ACCOUNT_TOKEN")
        // Who started this daemon, for `~/.chrome-use/connect-mode.log`: a
        // detached daemon's own parent is init, which names nobody.
        .env(
            "CHROME_USE_SPAWNED_BY",
            crate::connect::caller_description(),
        );

    if opts.headed {
        cmd.env("AGENT_BROWSER_HEADED", "1");
    }
    if opts.debug {
        cmd.env("AGENT_BROWSER_DEBUG", "1");
    }
    if let Some(path) = opts.executable_path {
        cmd.env("AGENT_BROWSER_EXECUTABLE_PATH", path);
    }
    if !opts.extensions.is_empty() {
        cmd.env("AGENT_BROWSER_EXTENSIONS", opts.extensions.join(","));
    }
    if !opts.init_scripts.is_empty() {
        cmd.env("AGENT_BROWSER_INIT_SCRIPTS", opts.init_scripts.join(","));
    }
    if !opts.enable.is_empty() {
        cmd.env("AGENT_BROWSER_ENABLE", opts.enable.join(","));
    }
    if let Some(a) = opts.args {
        cmd.env("AGENT_BROWSER_ARGS", a);
    }
    if let Some(ua) = opts.user_agent {
        cmd.env("AGENT_BROWSER_USER_AGENT", ua);
    }
    if let Some(p) = opts.proxy {
        cmd.env("AGENT_BROWSER_PROXY", p);
    }
    if let Some(pb) = opts.proxy_bypass {
        cmd.env("AGENT_BROWSER_PROXY_BYPASS", pb);
    }
    if let Some(pu) = opts.proxy_username {
        cmd.env("AGENT_BROWSER_PROXY_USERNAME", pu);
    }
    if let Some(pp) = opts.proxy_password {
        cmd.env("AGENT_BROWSER_PROXY_PASSWORD", pp);
    }
    if opts.ignore_https_errors {
        cmd.env("AGENT_BROWSER_IGNORE_HTTPS_ERRORS", "1");
    }
    if opts.allow_file_access {
        cmd.env("AGENT_BROWSER_ALLOW_FILE_ACCESS", "1");
    }
    cmd.env(
        "AGENT_BROWSER_HIDE_SCROLLBARS",
        if opts.hide_scrollbars { "1" } else { "0" },
    );
    if let Some(prof) = opts.profile {
        cmd.env("AGENT_BROWSER_PROFILE", prof);
    }
    if let Some(st) = opts.state {
        cmd.env("AGENT_BROWSER_STATE", st);
    }
    if let Some(p) = opts.provider {
        cmd.env("AGENT_BROWSER_PROVIDER", p);
    }
    if let Some(d) = opts.device {
        cmd.env("AGENT_BROWSER_IOS_DEVICE", d);
    }
    if let Some(sn) = opts.session_name {
        cmd.env("AGENT_BROWSER_SESSION_NAME", sn);
    }
    if let Some(dp) = opts.download_path {
        cmd.env("AGENT_BROWSER_DOWNLOAD_PATH", dp);
    }
    if let Some(ad) = opts.allowed_domains {
        cmd.env("AGENT_BROWSER_ALLOWED_DOMAINS", ad.join(","));
    }
    if let Some(ap) = opts.action_policy {
        cmd.env("AGENT_BROWSER_ACTION_POLICY", ap);
    }
    if let Some(ca) = opts.confirm_actions {
        cmd.env("AGENT_BROWSER_CONFIRM_ACTIONS", ca);
    }
    if let Some(engine) = opts.engine {
        cmd.env("AGENT_BROWSER_ENGINE", engine);
    }
    if opts.auto_connect {
        cmd.env("AGENT_BROWSER_AUTO_CONNECT", "1");
    }
    if opts.force_launch {
        cmd.env("AGENT_BROWSER_FORCE_LAUNCH", "1");
    }
    if let Some(idle) = opts.idle_timeout {
        cmd.env("AGENT_BROWSER_IDLE_TIMEOUT_MS", idle);
    }
    if let Some(timeout) = opts.default_timeout {
        cmd.env("AGENT_BROWSER_DEFAULT_TIMEOUT", timeout.to_string());
    }
    if let Some(cdp) = opts.cdp {
        cmd.env("AGENT_BROWSER_CDP", cdp);
    }
    if opts.no_auto_dialog {
        cmd.env("AGENT_BROWSER_NO_AUTO_DIALOG", "1");
    }
}

/// Check if the running daemon's version matches this CLI binary.
/// Returns false when the version file is missing — an unversioned daemon
/// is most likely a stale leftover from before version tracking was added
/// (or from the Node.js era), and silently reusing it is the exact bug
/// this check exists to prevent. The one-time cost of an unnecessary
/// restart on the first upgrade is preferable to silent failures.
fn daemon_version_matches(session: &str) -> bool {
    let version_path = get_version_path(session);
    match fs::read_to_string(&version_path) {
        Ok(v) => v.trim() == crate::upgrade_handoff::build_version(),
        Err(_) => false,
    }
}

/// One-shot socket query for the running daemon's current URL.
/// Returns None on any kind of failure — caller must treat as best-effort.
fn query_current_url(session: &str) -> Option<String> {
    let cmd = serde_json::json!({
        "id": format!("restore-url-probe-{}", std::process::id()),
        "action": "url",
    });
    let resp = send_command_once(&cmd, session).ok()?;
    if !resp.success {
        return None;
    }
    resp.data
        .as_ref()
        .and_then(|d| d.get("url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Replace a daemon from another chrome-use version without losing the
/// session's tab (see `upgrade_handoff`).
///
/// A daemon that advertises the handoff writes the handoff file itself (tab,
/// URL, refs) and exits without closing tabs. An older daemon cannot, so its
/// active tab is read from `tab_list` and it is stopped with SIGKILL, which
/// skips the shutdown that would close the tab. Either way the new daemon
/// finds the handoff file on its first connect. Only a tab the session owned
/// is ever recorded; a launched browser closes with its daemon as before, and
/// the new daemon reopens the URL.
fn replace_daemon_for_upgrade(session: &str) {
    use crate::upgrade_handoff::{self, UpgradeHandoff};

    let old_version = fs::read_to_string(get_version_path(session))
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let new_version = upgrade_handoff::build_version();
    let mut handoff = UpgradeHandoff::new(&old_version, &new_version);
    let warn = crate::color::warning_indicator();

    if upgrade_handoff::daemon_supports_handoff(session) {
        let pid = read_registered_daemon_pid(session);
        let cmd = serde_json::json!({
            "id": format!("upgrade-handoff-{}", std::process::id()),
            "action": upgrade_handoff::HANDOFF_ACTION,
            "fromVersion": old_version,
            "toVersion": new_version,
        });
        if let Ok(resp) = send_command_once(&cmd, session) {
            if resp.success {
                let data = resp.data.unwrap_or(Value::Null);
                let kept = data.get("tabKept").and_then(Value::as_bool) == Some(true);
                if kept {
                    // The daemon is exiting on its own, tabs untouched. Never
                    // SIGTERM it now: that is the path that closes them.
                    if !wait_for_pid_exit(pid, DAEMON_SHUTDOWN_GRACE) {
                        kill_daemon_keeping_tabs(session);
                    }
                    cleanup_stale_files(session);
                } else {
                    kill_stale_daemon(session);
                }
                let url = data.get("url").and_then(Value::as_str).unwrap_or("");
                let refs = data.get("refs").and_then(Value::as_u64).unwrap_or(0);
                handoff.url = Some(url.to_string()).filter(|u| !u.is_empty());
                if kept && refs > 0 {
                    eprintln!(
                        "{warn} {}; this session's tab was kept ({url}) and its {refs} refs \
                         carried over.",
                        handoff.upgraded_prefix()
                    );
                } else {
                    eprintln!("{warn} {}", handoff.refs_lost_note(kept));
                }
                return;
            }
        }
    }

    // A daemon from before the handoff (or one that did not answer it).
    let owned_tab = if session_was_launched(session) {
        None
    } else {
        let cmd = serde_json::json!({
            "id": format!("upgrade-tab-probe-{}", std::process::id()),
            "action": "tab_list",
        });
        send_command_once(&cmd, session)
            .ok()
            .filter(|resp| resp.success)
            .and_then(|resp| resp.data)
            .and_then(|data| upgrade_handoff::owned_active_tab(&data))
    };
    match owned_tab {
        Some((target_id, url)) => {
            handoff.target_id = Some(target_id);
            handoff.url = Some(url).filter(|u| !u.is_empty() && u != "about:blank");
            handoff.tab_kept = true;
            let _ = upgrade_handoff::write(session, &handoff);
            kill_daemon_keeping_tabs(session);
        }
        None => {
            handoff.url =
                query_current_url(session).filter(|u| !u.is_empty() && u != "about:blank");
            let _ = upgrade_handoff::write(session, &handoff);
            kill_stale_daemon(session);
        }
    }
    eprintln!("{warn} {}", handoff.refs_lost_note(handoff.tab_kept));
}

/// Wait up to `budget` for `pid` to exit. True once it is gone (or unknown).
fn wait_for_pid_exit(pid: Option<u32>, budget: Duration) -> bool {
    let Some(pid) = pid else {
        return true;
    };
    let polls = (budget.as_millis() / DAEMON_SHUTDOWN_POLL_INTERVAL.as_millis()).max(1);
    for _ in 0..polls {
        if !is_pid_alive(pid) {
            return true;
        }
        thread::sleep(DAEMON_SHUTDOWN_POLL_INTERVAL);
    }
    !is_pid_alive(pid)
}

/// How long a daemon gets between SIGTERM and SIGKILL to shut down cleanly.
///
/// This is the deadline the tab cleanup in `BrowserManager::close()` runs
/// against, so it must stay above [`native::browser::OWNED_TAB_CLEANUP_BUDGET`]
/// with room for the rest of the teardown. It was 1s until issue #192: the
/// relay allows each CDP command 8s, so a `Target.closeTarget` on a busy relay
/// routinely outlived the grace period, the daemon was SIGKILLed mid-cleanup,
/// and its tabs stayed open in the user's Chrome. Repeated across a collector's
/// restart loop, those orphans accumulated until Chrome ran out of memory.
///
/// Raising this is close to free: the poll below breaks as soon as the process
/// exits, so a healthy `session stop` still returns in a fraction of a second.
/// Only a daemon that is genuinely still finishing work spends the budget.
pub const DAEMON_SHUTDOWN_GRACE: Duration = Duration::from_secs(8);
const DAEMON_SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(100);
const DAEMON_SHUTDOWN_GRACE_POLLS: u32 =
    (DAEMON_SHUTDOWN_GRACE.as_millis() / DAEMON_SHUTDOWN_POLL_INTERVAL.as_millis()) as u32;

/// Kill a running daemon by reading its PID file and sending a kill signal.
pub fn kill_stale_daemon(session: &str) {
    kill_daemon(session, true);
}

/// Stop a daemon without letting it run its shutdown: on SIGTERM a daemon on
/// the user's Chrome closes every tab it created, which is exactly what an
/// upgrade restart must not do. Persisted tab ownership survives, so the next
/// daemon takes the tabs back.
fn kill_daemon_keeping_tabs(session: &str) {
    kill_daemon(session, false);
}

fn kill_daemon(session: &str, graceful: bool) {
    // Remove the socket first so no new connections reach the old daemon
    #[cfg(unix)]
    {
        let _ = fs::remove_file(get_socket_path(session));
    }
    if let Some(pid) = fs::read_to_string(get_pid_path(session))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    {
        stop_pid(pid, graceful);
    }
    // Clean up leftover files regardless
    cleanup_stale_files(session);
}

// --- The binding gate (#472) ---------------------------------------------------
//
// A daemon clears the session's binding records (`.profile`, `.relay-profile`)
// when it exits, but only while it is still the session's registered daemon.
// A relay recovery deregisters it and stops it, and must keep the binding.
// "Am I registered?" followed by "delete" is a check-then-act, so both sides go
// through one per-session lock, `<session>.binding.lock`:
//   - recovery takes it (blocking) and holds it from deregistration until the
//     daemon is dead;
//   - the daemon only TRY-locks it, re-checks its registration under it, and
//     clears nothing if it can't get the lock or isn't registered.
// The daemon never waits on the gate, so a CLI that holds it (and the session
// lifecycle lock) while waiting for the daemon to exit cannot deadlock.

fn binding_gate_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{session}.binding.lock"))
}

/// Whether the session's pid file names `pid`. Unreadable or garbage: no.
pub(crate) fn registered_as(pid_path: &std::path::Path, pid: u32) -> bool {
    fs::read_to_string(pid_path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        == Some(pid)
}

/// Daemon exit: clear the session's binding records if, under the binding
/// gate, this daemon (`pid`) is still the registered one. Returns whether it
/// cleared them. Must run before the daemon removes its own pid file.
pub fn clear_binding_at_daemon_exit(session: &str, pid: u32) -> bool {
    clear_binding_at_exit_with(session, pid, || {})
}

/// [`clear_binding_at_daemon_exit`] with a hook between the daemon's first
/// (unlocked, untrusted) look at its registration and the gated check, so a
/// test can run a recovery in exactly that window.
fn clear_binding_at_exit_with(session: &str, pid: u32, after_first_look: impl FnOnce()) -> bool {
    let pid_path = get_pid_path(session);
    if !registered_as(&pid_path, pid) {
        return false;
    }
    after_first_look();
    let gate_path = binding_gate_path(session);
    let Ok(file) = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&gate_path)
    else {
        return false;
    };
    // A recovery holds the gate: it is deregistering or has deregistered us.
    if file.try_lock().is_err() {
        return false;
    }
    let _gate = FileLockGuard { file };
    if !same_file_identity(&_gate.file, &gate_path) {
        return false;
    }
    if !registered_as(&pid_path, pid) {
        return false;
    }
    let _ = fs::remove_file(get_profile_path(session));
    let _ = fs::remove_file(get_relay_profile_path(session));
    true
}

/// Stop a session's daemon for relay recovery, leaving what the session is
/// bound to untouched (#472).
///
/// Under the binding gate: the daemon is deregistered (its pid file removed;
/// any error other than "already gone" aborts, the daemon is left running
/// and nothing is cleaned), stopped hard and waited for, and only then is the
/// gate released. Only runtime files are cleaned; `.profile`, `.relay-profile`
/// and `.browser-profile` are never touched. A hard stop (like an upgrade
/// restart) because a graceful one would try to close tabs over the dead
/// relay; persisted tab ownership lets the next daemon take them back. Only
/// `session stop` / `close` clear the pin.
pub fn stop_daemon_for_recovery(session: &str) -> Result<(), String> {
    let _gate = acquire_file_lock(&binding_gate_path(session), "session binding")?;
    let pid_path = get_pid_path(session);
    let pid = match fs::read_to_string(&pid_path) {
        // A registration that exists but names no stoppable process: the
        // daemon it stands for can't be stopped, so nothing is touched.
        Ok(s) => match parse_daemon_pid(&s) {
            Some(pid) => Some(pid),
            None => {
                return Err(format!(
                    "Session '{session}' daemon registration {} holds no valid pid ({:?}); not stopping anything, its profile binding is unchanged. Stop it with `chrome-use session stop {session}`.",
                    pid_path.display(),
                    s.trim()
                ))
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "Cannot read session '{session}' daemon registration {}: {e}; not stopping it.",
                pid_path.display()
            ))
        }
    };
    match fs::remove_file(&pid_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Cannot deregister session '{session}' daemon ({}: {e}); not stopping it, its profile binding is unchanged.",
                pid_path.display()
            ))
        }
    }
    #[cfg(unix)]
    {
        let _ = fs::remove_file(get_socket_path(session));
    }
    if let Some(pid) = pid {
        stop_pid(pid, false);
    }
    cleanup_stale_runtime_files(session);
    Ok(())
}

/// A daemon pid that may be signalled: strictly positive (never 0, which
/// `kill` takes as "the whole process group") and within the platform's pid
/// range (never a value that wraps to a negative `pid_t`, which `kill` takes
/// as a process group or "every process").
fn parse_daemon_pid(s: &str) -> Option<u32> {
    let pid = s.trim().parse::<u32>().ok()?;
    if pid == 0 {
        return None;
    }
    #[cfg(unix)]
    {
        if libc::pid_t::try_from(pid).is_err() {
            return None;
        }
    }
    Some(pid)
}

/// Signal a daemon process and wait for it to go (SIGTERM with a grace period
/// then SIGKILL, or SIGKILL straight away).
fn stop_pid(pid: u32, graceful: bool) {
    #[cfg(windows)]
    let _ = graceful; // taskkill /F is already a hard stop.
    #[cfg(unix)]
    {
        let signal = if graceful {
            libc::SIGTERM
        } else {
            libc::SIGKILL
        };
        unsafe {
            libc::kill(pid as i32, signal);
        }
        // Wait for graceful shutdown, then force-kill. The poll exits the
        // moment the daemon is gone, so a healthy stop still returns in well
        // under a second — the budget only gets spent when the daemon is
        // genuinely still working.
        for _ in 0..DAEMON_SHUTDOWN_GRACE_POLLS {
            thread::sleep(DAEMON_SHUTDOWN_POLL_INTERVAL);
            if unsafe { libc::kill(pid as i32, 0) } != 0 {
                break;
            }
        }
        // Force-kill if still alive
        if unsafe { libc::kill(pid as i32, 0) } == 0 {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        thread::sleep(Duration::from_millis(500));
    }
}

/// Kill every per-session daemon worker (SIGTERM→SIGKILL + sidecar cleanup),
/// leaving the Chrome-launched `__nm-host` native-messaging bridge alone — it's
/// not a tracked session daemon, so the extension relay stays up. Returns the
/// session names that were stopped. Powers `chrome-use daemon restart`, which
/// clears corrupted/cross-leaked daemon state (e.g. after a version-mismatch
/// restart) without the user resorting to `pgrep`/`kill` (issue #20).
pub fn restart_all_daemons() -> Vec<String> {
    let inventory = walk_daemons();
    let mut stopped = Vec::new();
    for session in &inventory.sessions {
        kill_stale_daemon(&session.name);
        stopped.push(session.name.clone());
    }
    stopped
}

pub fn ensure_daemon(session: &str, opts: &DaemonOptions) -> Result<DaemonResult, String> {
    let _lifecycle_lock = lock_session_lifecycle(session)?;
    ensure_daemon_with_lifecycle_lock(session, opts)
}

/// Start or reuse a daemon while the caller holds `SessionLifecycleLock`.
///
/// The main command path uses this after keeping the same lock held across
/// extension relay recovery and daemon replacement.
pub(crate) fn ensure_daemon_with_lifecycle_lock(
    session: &str,
    opts: &DaemonOptions,
) -> Result<DaemonResult, String> {
    // Socket connectivity remains the sole healthy-daemon check. A PID sidecar
    // is consulted only when the endpoint is missing: a live registered process
    // with no reachable socket is an orphan that must be stopped before a
    // replacement can claim the same session (issue #152).
    let mut ready = daemon_ready(session);
    if !ready {
        ready = wait_for_registered_daemon_or_reclaim(session, Duration::from_secs(5));
    }

    if ready {
        // No settle-and-recheck sleep here: it cost every command ~150ms. A
        // closing daemon unlinks its socket before its 100ms shutdown delay,
        // so a successful connect already means it is still serving.
        {
            // Check version: if the running daemon is from a different CLI
            // version (e.g. after an upgrade), kill it and start a fresh one.
            if !daemon_version_matches(session) {
                replace_daemon_for_upgrade(session);
                // Fall through to spawn a new daemon below
            } else {
                // Bound to a relay PROFILE, not to the address its host had
                // at bind time (#472): the same profile on a new endpoint is a
                // reconnect; another profile is still a switch and refused
                // (#422); an unknown binding is refused, never overwritten.
                reconcile_running_binding(
                    session,
                    &get_profile_path(session),
                    &get_relay_profile_path(session),
                    opts.cdp.or(opts.profile),
                    requested_relay_profile,
                )?;
                return Ok(DaemonResult {
                    already_running: true,
                });
            }
        }
    }

    // Which relay profile the new daemon is bound to, decided before anything
    // starts: an endpoint whose owner is ambiguous is refused, not bound.
    let (bind_endpoint, bind_profile) = spawn_binding(
        session,
        &get_relay_profile_path(session),
        opts.cdp.or(opts.profile),
        requested_relay_profile,
    )?;

    // Clean up any stale socket/pid files before starting fresh. The binding
    // records are replaced by the commit below instead, so a failed write
    // leaves the previous pin in force rather than nothing.
    cleanup_stale_runtime_files(session);
    remove_browser_profile_record(session);
    write_session_binding(session, bind_endpoint.as_deref(), bind_profile.as_deref())?;

    // Ensure socket directory exists
    let socket_dir = get_socket_dir();
    if !socket_dir.exists() {
        fs::create_dir_all(&socket_dir)
            .map_err(|e| format!("Failed to create socket directory: {}", e))?;
    }

    // Pre-flight check: Validate socket path length (Unix limit is 104 bytes including null terminator)
    #[cfg(unix)]
    ensure_socket_path_fits(session)?;

    // Pre-flight check: Verify socket directory is writable
    {
        let test_file = socket_dir.join(".write_test");
        match fs::write(&test_file, b"") {
            Ok(_) => {
                let _ = fs::remove_file(&test_file);
            }
            Err(e) => {
                return Err(format!(
                    "Socket directory '{}' is not writable: {}",
                    socket_dir.display(),
                    e
                ));
            }
        }
    }

    let exe_path = env::current_exe().map_err(|e| e.to_string())?;
    let exe_path = exe_path.canonicalize().unwrap_or(exe_path);

    #[allow(unused_assignments)]
    let mut daemon_child: Option<std::process::Child> = None;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let mut cmd = Command::new(&exe_path);
        cmd.env("AGENT_BROWSER_DAEMON", "1");
        apply_daemon_env(&mut cmd, session, opts);

        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }

        daemon_child = Some(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Failed to start daemon: {}", e))?,
        );
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let mut cmd = Command::new(&exe_path);
        cmd.env("AGENT_BROWSER_DAEMON", "1");
        apply_daemon_env(&mut cmd, session, opts);

        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const DETACHED_PROCESS: u32 = 0x00000008;

        // The daemon outlives this process by up to its idle timeout. Spawned
        // with handle inheritance on, it also received every inheritable
        // handle this process holds, including the stdout/stderr pipes of
        // whoever ran us. A caller that reads our output to the end (Rust's
        // `Command::output()`, Python's `subprocess.run`) then waited for the
        // daemon to exit, not for us: "works, then hangs after idle" in #392,
        // since a new daemon starts exactly after an idle exit or an adopt.
        // Our own children still get these handles where we ask for them:
        // Stdio::inherit duplicates them as inheritable.
        clear_std_handle_inheritance();

        daemon_child = Some(
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Failed to start daemon: {}", e))?,
        );
    }

    // 20s: a loaded machine can take well over 5s to bring a daemon up, and a
    // daemon that misses this window is stopped below, so the window has to
    // cover a slow start rather than leave every command failing on it.
    for _ in 0..200 {
        if daemon_ready(session) {
            return Ok(DaemonResult {
                already_running: false,
            });
        }

        // Detect early daemon exit and surface the real error from stderr
        if let Some(ref mut child) = daemon_child {
            if let Ok(Some(_)) = child.try_wait() {
                let mut stderr_output = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut stderr_output);
                }
                let stderr_trimmed = stderr_output.trim();

                // If the daemon failed because another instance won the bind
                // race ("Address already in use"), check whether that winner is
                // now accepting connections and piggyback on it.
                if stderr_trimmed.contains("Address already in use")
                    || stderr_trimmed.contains("Failed to bind")
                {
                    thread::sleep(Duration::from_millis(200));
                    if daemon_ready(session) {
                        return Ok(DaemonResult {
                            already_running: true,
                        });
                    }
                }

                if !stderr_trimmed.is_empty() {
                    let msg = if stderr_trimmed.len() > 500 {
                        let mut end = 500;
                        while !stderr_trimmed.is_char_boundary(end) {
                            end -= 1;
                        }
                        &stderr_trimmed[..end]
                    } else {
                        stderr_trimmed
                    };
                    return Err(format!("Daemon process exited during startup:\n{}", msg));
                }
                return Err(
                    "Daemon process exited during startup with no error output. \
                     Re-run with --debug for more details."
                        .to_string(),
                );
            }
        }

        thread::sleep(Duration::from_millis(100));
    }

    #[cfg(unix)]
    let endpoint_info = format!(
        "socket: {}",
        get_socket_dir().join(format!("{}.sock", session)).display()
    );
    #[cfg(windows)]
    let endpoint_info = format!("port: 127.0.0.1:{}", resolve_port(session));

    // Reported as not started, so it must not come up later on its own and
    // serve this session's next command: a daemon that finished starting after
    // this error once ran the script's following `eval` while the caller
    // believed the session was down. Stopped without its shutdown, so a tab it
    // may already have recorded stays recorded for the next daemon.
    if let Some(child) = daemon_child.as_mut() {
        kill_daemon_keeping_tabs(session);
        let _ = child.kill();
        let _ = child.wait();
    }

    Err(format!(
        "Daemon failed to start ({endpoint_info}); it was stopped, so nothing runs in this session \
         until a later command starts it again"
    ))
}

/// Give a concurrently-starting registered daemon its remaining startup grace.
/// If its PID stays alive but the endpoint never becomes reachable, terminate
/// and clean it so `ensure_daemon` can start a replacement without leaving an
/// unreachable process behind.
fn wait_for_registered_daemon_or_reclaim(session: &str, startup_grace: Duration) -> bool {
    let Some(pid) = read_registered_daemon_pid(session) else {
        return false;
    };
    if !is_pid_alive(pid) {
        return false;
    }

    let pid_age = fs::metadata(get_pid_path(session))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .unwrap_or(startup_grace);
    let remaining_grace = startup_grace.saturating_sub(pid_age);
    let deadline = std::time::Instant::now() + remaining_grace;

    while std::time::Instant::now() < deadline {
        if daemon_ready(session) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }

    if daemon_ready(session) {
        return true;
    }

    kill_stale_daemon(session);
    false
}

fn connect(session: &str) -> Result<Connection, String> {
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        UnixStream::connect(&socket_path)
            .map(Connection::Unix)
            .map_err(|e| format!("Failed to connect: {}", e))
    }
    #[cfg(windows)]
    {
        // No announced port means no daemon to talk to. Report it the way a
        // missing Unix socket reports itself, so the caller's existing
        // "endpoint disappeared → clear stale state, start a fresh daemon"
        // recovery runs instead of connecting to whoever holds the derived
        // port and then waiting forever (#327).
        let Some(port) = announced_port(session) else {
            return Err(format!(
                "Failed to connect: no daemon endpoint for session '{session}' (os error 2)"
            ));
        };
        // Bounded, like the readiness probe: a connect with no timeout is one
        // more way this path can hang with nothing to show for it.
        TcpStream::connect_timeout(
            &format!("127.0.0.1:{}", port)
                .parse()
                .map_err(|e| format!("Failed to connect: bad daemon address: {e}"))?,
            Duration::from_secs(5),
        )
        .map(Connection::Tcp)
        .map_err(|e| format!("Failed to connect: {}", e))
    }
}

/// Whether this invocation chose its browser explicitly (`--browser`, `--cdp`,
/// `--provider`, `--no-choosebrowser`, …). Set once by `main`, forwarded on
/// every command as `_cbSkip` so the daemon's navigation guard
/// (`profiles::guard_navigation`) honours the same choice for every step this
/// invocation sends — a direct command, each `batch` step, a script.
static CHOOSEBROWSER_SKIP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_choosebrowser_skip(skip: bool) {
    CHOOSEBROWSER_SKIP.store(skip, std::sync::atomic::Ordering::Relaxed);
}

pub fn choosebrowser_skip() -> bool {
    CHOOSEBROWSER_SKIP.load(std::sync::atomic::Ordering::Relaxed)
}

/// The side-panel action a command belongs to. The chrome_use MCP server sets
/// `CHROME_USE_PANEL_ACTION_ID` on the one CLI run a panel lease covers, and
/// the daemon stamps that command's reply with `actionContext`. Only a
/// hyphenated UUID counts; anything else is ignored.
pub(crate) fn panel_action_id(value: Option<&str>) -> Option<&str> {
    value.filter(|v| v.len() == 36 && uuid::Uuid::parse_str(v).is_ok())
}

/// Whether AGENT_BROWSER_TIMING asks for replies without `timing`.
pub(crate) fn timing_disabled(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

impl Response {
    /// Take the `alert` and `beforeunload` dialogs this reply reports
    /// (`data.dialogsHandled`), for a reply that replaces or sums it up.
    pub fn take_handled_dialogs(&mut self) -> Vec<Value> {
        match self
            .data
            .as_mut()
            .and_then(Value::as_object_mut)
            .and_then(|data| data.remove("dialogsHandled"))
        {
            Some(Value::Array(dialogs)) => dialogs,
            _ => Vec::new(),
        }
    }

    /// Report `dialogs` on this reply too, after the ones it reports already.
    pub fn add_handled_dialogs(&mut self, dialogs: Vec<Value>) {
        if dialogs.is_empty() {
            return;
        }
        let data = self.data.get_or_insert(Value::Null);
        if data.is_null() {
            *data = Value::Object(serde_json::Map::new());
        }
        let Some(data) = data.as_object_mut() else {
            return;
        };
        match data.get_mut("dialogsHandled").and_then(Value::as_array_mut) {
            Some(list) => list.extend(dialogs),
            None => {
                data.insert("dialogsHandled".to_string(), Value::Array(dialogs));
            }
        }
    }

    /// Report `earlier`, the dialogs of a reply this one replaces, before the
    /// ones this reply reports.
    pub fn prepend_handled_dialogs(&mut self, earlier: Vec<Value>) {
        let own = self.take_handled_dialogs();
        self.add_handled_dialogs(earlier);
        self.add_handled_dialogs(own);
    }
}

/// Mark `cmd` as one the CLI sends for itself and whose reply it does not
/// show: the health probe, the connection set-up before a command, a poll. The
/// daemon leaves the `alert` and `beforeunload` dialogs it accepted
/// (`dialogsHandled`) for the reply to the next command, which the user reads.
pub fn internal(mut cmd: Value) -> Value {
    cmd["_internal"] = Value::Bool(true);
    cmd
}

/// Whether `cmd` was marked by [`internal`].
pub(crate) fn is_internal(cmd: &Value) -> bool {
    cmd.get("_internal").and_then(Value::as_bool) == Some(true)
}

/// How to get past a running daemon of another build with the same version,
/// which the CLI does not replace on its own.
fn restart_daemon_advice(session: &str) -> String {
    format!(
        "end that session with `chrome-use session stop {session}` (this closes the tabs it \
         opened) and run the command again, or use another --session."
    )
}

/// Guard direct commands and batch steps at their common send point.
/// Different builds can share the same version string.
fn expected_tab_filters(cmd: &Value, session: &str) -> Result<Option<Value>, String> {
    if cmd.get("action").and_then(Value::as_str) != Some("tab_list") {
        return Ok(None);
    }
    let filter = crate::native::browser::TabListFilter::from_command(cmd)?;
    if filter.is_empty() {
        return Ok(None);
    }
    if !crate::upgrade_handoff::daemon_supports_tab_list_filters(session) {
        return Err(format!(
            "tab list --all: the daemon for session '{session}' does not advertise tab-list-filters. \
             Name the existing browser with --cdp, or {}",
            restart_daemon_advice(session)
        ));
    }
    Ok(Some(filter.to_json()))
}

/// A pending command has no inventory or filter echo yet. Return just its
/// approval metadata. A completed listing must echo the requested filters.
pub(crate) fn check_tab_list_data(
    data: &Value,
    filters: &Value,
) -> Result<Option<Value>, &'static str> {
    if data["confirmation_required"] == true {
        if data["confirmation_id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty())
            && data.get("browserTabs").is_none()
            && data.get("tabs").is_none()
        {
            return Ok(Some(crate::native::script::approval_payload(data)));
        }
    } else if data.get("filters") == Some(filters) {
        return Ok(None);
    }
    Err(
        "tab list --all: the daemon did not confirm the requested filters. \
         Listing withheld. Retry with a compatible daemon or --cdp.",
    )
}

/// A stale capabilities file or a daemon replacement between check and send
/// must not expose an unfiltered reply. Keep errors for passive recovery.
fn check_tab_filters(expected: Option<&Value>, mut response: Response) -> Result<Response, String> {
    if let Some(filters) = expected {
        if !response.success {
            response.data = None;
        } else if let Some(gate) =
            check_tab_list_data(response.data.as_ref().unwrap_or(&Value::Null), filters)?
        {
            response.data = Some(gate);
        }
    }
    Ok(response)
}

pub fn send_command(mut cmd: Value, session: &str) -> Result<Response, String> {
    // Ownership guard (issue #89, ego-lite handoff model): a session handed off
    // to the user with `session handoff` is off-limits to the agent until
    // `session resume`. Zero-impact by default — no `.owner` sidecar ⇒
    // agent-owned ⇒ this returns Ok immediately.
    {
        let action = cmd.get("action").and_then(|a| a.as_str());
        crate::ownership::guard(session, crate::ownership::owner_of(session), action)?;
    }

    if cmd["action"] == "script" {
        let supported = crate::upgrade_handoff::daemon_supports_tab_list_filters(session);
        crate::native::script::guard_tab_filters(&mut cmd, supported)
            .map_err(|e| format!("{e} To run it, {}", restart_daemon_advice(session)))?;
    }
    let expected_filters = expected_tab_filters(&cmd, session)?;

    // ChooseBrowser guard, client side: every navigation this CLI sends —
    // a direct command, each batch step, an MCP tool call (which runs this
    // binary) — is checked against the session's recorded profile before it
    // leaves. The daemon repeats the check with its live endpoint, which also
    // covers navigations it runs itself (script steps).
    crate::profiles::guard_outgoing(
        &cmd,
        session,
        CHOOSEBROWSER_SKIP.load(std::sync::atomic::Ordering::Relaxed),
    )?;

    // Forward per-invocation env to the daemon. The daemon's environment is
    // frozen at spawn, so settings like AGENT_BROWSER_CLICK_MODE /
    // AGENT_BROWSER_HUMANIZE (incl. the --humanize flag, which sets the latter)
    // are otherwise silently ignored on an already-running daemon. Carry them in
    // the envelope so they apply to THIS command.
    if let Some(obj) = cmd.as_object_mut() {
        obj.insert(
            "_cbSkip".to_string(),
            Value::Bool(CHOOSEBROWSER_SKIP.load(std::sync::atomic::Ordering::Relaxed)),
        );
        if let Ok(m) = std::env::var("AGENT_BROWSER_CLICK_MODE") {
            obj.insert("_clickMode".to_string(), Value::String(m));
        }
        if let Some(id) =
            panel_action_id(std::env::var("CHROME_USE_PANEL_ACTION_ID").ok().as_deref())
        {
            obj.insert("_panelActionId".to_string(), Value::String(id.to_string()));
        }
        // `--no-timing` / AGENT_BROWSER_TIMING=0: a compact reply without the
        // `timing` object. Default replies keep it (the --json contract).
        if timing_disabled(std::env::var("AGENT_BROWSER_TIMING").ok().as_deref()) {
            obj.insert("_timing".to_string(), Value::Bool(false));
        }
        // `--clear-extension-frames`: this command's opt-in.
        if crate::native::browser::clear_extension_frames_enabled() {
            obj.insert("_clearExtensionFrames".to_string(), Value::Bool(true));
        }
        // `--open-profile-window` / AGENT_BROWSER_OPEN_PROFILE_WINDOW (#883):
        // this command's opt-in, so a running daemon follows it.
        if crate::native::first_tab::open_profile_window_enabled() {
            obj.insert("_openProfileWindow".to_string(), Value::Bool(true));
        }
        // The position marker (#849): `--show-position` or the env var, so a
        // running daemon follows this command's setting, not its spawn env.
        if let Ok(v) = std::env::var("AGENT_BROWSER_SHOW_POSITION") {
            obj.insert("_showPosition".to_string(), Value::String(v));
        }
        // The password manager a login-wall hint names (`--bwu` /
        // `--1password`): this command's environment, not the daemon's.
        obj.insert(
            "_passwordManager".to_string(),
            Value::String(
                crate::bwu_login::Manager::from_env()
                    .map(|m| m.name())
                    .unwrap_or_default()
                    .to_string(),
            ),
        );
        if let Ok(h) = std::env::var("AGENT_BROWSER_HUMANIZE") {
            // Only forward a recognized level; warn once (like the --humanize flag
            // does) when the env var is set to garbage, instead of silently
            // ignoring it.
            if crate::native::humanize::HumanizeLevel::parse(&h).is_some() {
                obj.insert("_humanize".to_string(), Value::String(h));
            } else {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    eprintln!(
                        "warning: AGENT_BROWSER_HUMANIZE must be off|fast|human, got {h:?} (ignored)"
                    );
                });
            }
        }
    }

    // Retry logic for transient errors (EAGAIN/EWOULDBLOCK/connection issues)
    const MAX_RETRIES: u32 = 5;
    const RETRY_DELAY_MS: u64 = 200;

    let mut last_error = String::new();

    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(RETRY_DELAY_MS * (attempt as u64)));
        }

        match send_command_once(&cmd, session) {
            Ok(response) => return check_tab_filters(expected_filters.as_ref(), response),
            Err(e) => {
                // Sent and unconfirmed: never replayed (#687).
                if e.starts_with(OUTCOME_UNKNOWN) {
                    return Err(e);
                }
                if is_transient_error(&e) {
                    last_error = e;
                    continue;
                }
                if is_session_unresponsive_error(&e)
                    && crate::ownership::owner_of(session) == crate::ownership::Owner::User
                {
                    // The human is working in this session's tabs: stopping the
                    // daemon could close them and lose their input. Report only.
                    return Err(e);
                }
                if is_session_unresponsive_error(&e) {
                    kill_stale_daemon(session);
                    // "rerun to start a fresh daemon" is misleading while the
                    // name is still refusing: the next attempt answers exactly
                    // the same way, which is what led a live report to conclude
                    // the name was permanently burned. Observed instead: the
                    // name became usable again on its own, without any cleanup
                    // command. State that, and give the caller a move that
                    // works right now. Why it is busy is not established, so
                    // this does not guess at one.
                    // "Use a different --session name" sent agents through a
                    // new name per error (98 in one transcript, each leaving a
                    // daemon behind). Name one successor and say to keep it.
                    let next = successor_session(session);
                    return Err(format!(
                        "{OUTCOME_UNKNOWN} the command was sent but no reply came, so it may \
                         have run: check with `chrome-use session last` before rerunning a \
                         side-effecting command. session unresponsive: the stuck '{session}' daemon was stopped \
                         automatically. '{session}' frees up on its own after a while; until \
                         then rerunning it can return this same message. Do not start a new \
                         name for every error: each one leaves a daemon behind (`session list`). \
                         To continue now, rerun the same command with `--session {next}` and \
                         its other flags unchanged, and keep `{next}` from here on (on the \
                         extension relay, `--session {next} adopt <url>` brings your open tab \
                         along)."
                    ));
                }
                // Non-transient error, fail immediately
                return Err(e);
            }
        }
    }

    if is_missing_endpoint_error(&last_error) {
        #[cfg(unix)]
        let endpoint = get_socket_path(session).display().to_string();
        #[cfg(windows)]
        let endpoint = format!("127.0.0.1:{}", resolve_port(session));

        let had_live_daemon = read_registered_daemon_pid(session)
            .map(is_pid_alive)
            .unwrap_or(false);
        kill_stale_daemon(session);

        return Err(format!(
            "Failed to connect: the daemon endpoint for session '{session}' disappeared \
             ({endpoint}). {} Rerun the command to start a fresh daemon. \
             Last error after {MAX_RETRIES} retries: {last_error}",
            if had_live_daemon {
                "The unreachable daemon was stopped and its stale state was cleared."
            } else {
                "Stale endpoint state was cleared."
            }
        ));
    }

    Err(format!(
        "{} (after {} retries - daemon may be busy or unresponsive)",
        last_error, MAX_RETRIES
    ))
}

fn is_session_unresponsive_error(error: &str) -> bool {
    error.starts_with("session unresponsive: no response within ")
}

fn is_missing_endpoint_error(error: &str) -> bool {
    error.contains("os error 2")
}

/// Check if an error is transient and worth retrying.
/// Transient errors include:
/// - EAGAIN/EWOULDBLOCK (os error 35 on macOS, 11 on Linux)
/// - EOF errors (daemon closed connection before responding)
/// - Connection reset/broken pipe (daemon crashed or restarting)
/// - Connection refused/socket not found (daemon still starting)
fn is_transient_error(error: &str) -> bool {
    error.contains("os error 35") // EAGAIN on macOS
        || error.contains("os error 11") // EAGAIN on Linux
        || error.contains("WouldBlock")
        || error.contains("Resource temporarily unavailable")
        || error.contains("EOF")
        || error.contains("line 1 column 0") // Empty JSON response
        || error.contains("Connection reset")
        || error.contains("Broken pipe")
        || error.contains("os error 54") // Connection reset by peer (macOS)
        || error.contains("os error 104") // Connection reset by peer (Linux)
        || error.contains("os error 2") // No such file or directory (socket gone)
        || error.contains("os error 61") // Connection refused (macOS)
        || error.contains("os error 111") // Connection refused (Linux)
        || error.contains("os error 10061") // Connection refused (Windows)
        || error.contains("os error 10054") // Connection reset by peer (Windows)
}

/// The command [`probe_daemon_healthy`] sends. Its reply is thrown away, so it
/// is [`internal`].
fn health_probe() -> Value {
    internal(serde_json::json!({ "id": "probe", "action": "url" }))
}

/// Quick health probe of an existing session daemon: connect and send a
/// lightweight `url` command with a short read timeout. Returns `true` only if
/// the daemon answers within `timeout` — i.e. it's alive AND its browser is
/// responsive. A daemon bound to a dead relay HANGS on `url` and times out
/// (false); a daemon driving a launched browser answers fast (true); no daemon
/// fails to connect (false). Lets the relay self-heal avoid killing a healthy
/// `--launch` session's daemon when the relay happens to be down.
pub fn probe_daemon_healthy(session: &str, timeout: Duration) -> bool {
    let Ok(mut stream) = connect(session) else {
        return false;
    };
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok();
    let Ok(mut json_str) = serde_json::to_string(&health_probe()) else {
        return false;
    };
    json_str.push('\n');
    if stream.write_all(json_str.as_bytes()).is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).is_ok() && !line.trim().is_empty()
}

/// Daemon-side CDP budget for a command, mirrored here so the client can stay
/// above it. Kept in sync with `native::cdp::client::command_timeout` — the two
/// are separate processes, so this is a deliberate duplication with a test that
/// pins the relationship rather than a shared constant nobody re-checks.
fn daemon_cdp_budget(cmd: &Value) -> Duration {
    let is_insert = cmd.get("action").and_then(|v| v.as_str()) == Some("keyboard")
        && cmd.get("subaction").and_then(|v| v.as_str()) == Some("insertText");
    if !is_insert {
        return Duration::from_secs(30);
    }
    let len = cmd
        .get("text")
        .and_then(|v| v.as_str())
        .map(|t| t.len() as u64)
        .unwrap_or(0);
    if len == 0 {
        return Duration::from_secs(30);
    }
    // Mirrors `native::cdp::client::command_timeout`; the test below pins the
    // two together at several sizes so they cannot drift apart. The ceiling
    // rose with the extension's in #315.
    (Duration::from_secs(30) + Duration::from_micros(len.saturating_mul(4_000)))
        .min(Duration::from_secs(360))
}

/// How long each socket read waits for a reply or keepalive.
///
/// The invariant that matters: **this budget must exceed the daemon's budget for
/// the same command.** Otherwise the read fires first, we abandon the connection
/// before the daemon's own error line arrives, and the actionable diagnostic is
/// swallowed (issue #117) — and worse, the caller is told the session is
/// unresponsive when it is merely busy.
///
/// That invariant was broken again the moment the daemon's budget started
/// scaling with payload size: a flat 45s here silently became the real ceiling
/// for a large `keyboard inserttext`, cutting off at ~55s (read budget plus
/// retry and shutdown grace) no matter how much room the layers below allowed.
/// Reported from live use after a 100 KB insert. So this scales too, by the same
/// rule, plus the same 15s margin.
fn client_read_budget(cmd: &Value) -> Duration {
    if let Some(ms) = cmd.get("timeout_ms").and_then(|v| v.as_u64()) {
        return Duration::from_millis(ms.saturating_add(15_000));
    }
    // `auth login --bwu` is one command that may wait for a second page, a
    // one-time code and a passkey ceremony in turn (each CDP call stays
    // within the daemon's 30s). Cutting it off would report the session as
    // unresponsive and invite a retry that submits the login again.
    if matches!(
        cmd.get("action").and_then(|v| v.as_str()),
        Some("auth_login_bwu" | "auth_login_keytomo")
    ) {
        return Duration::from_secs(180);
    }
    daemon_cdp_budget(cmd) + Duration::from_secs(15)
}

/// One command to a session's running daemon, as is: no daemon is started,
/// no stale daemon is stopped, nothing is retried. For callers that must
/// never cause a browser launch (the mobile gateway's screenshots).
pub(crate) fn send_to_running_daemon(cmd: &Value, session: &str) -> Result<Response, String> {
    let read_to = client_read_budget(cmd);
    exchange_command(
        connect(session)?,
        cmd,
        session,
        read_to,
        client_overall_ceiling(cmd, read_to),
        false,
    )
}

/// The prefix of an error for a command that was sent and never confirmed:
/// it may have run (code `action_outcome_unknown`, never retried).
pub(crate) const OUTCOME_UNKNOWN: &str = "action_outcome_unknown:";

fn send_command_once(cmd: &Value, session: &str) -> Result<Response, String> {
    let read_to = client_read_budget(cmd);
    let stream = connect(session)?;
    // On Windows the daemon advertises its port until it exits, including
    // the shutdown grace after a close reply. Remember only this daemon so
    // a command run immediately after close won't reach it or wait on its
    // successor. An upgrade handoff already waits in replace_daemon_for_upgrade.
    #[cfg(windows)]
    let closing_pid = match cmd.get("action").and_then(Value::as_str) {
        Some("close" | "done" | "tab_close") => read_registered_daemon_pid(session),
        _ => None,
    };
    let response = exchange_command(
        stream,
        cmd,
        session,
        read_to,
        client_overall_ceiling(cmd, read_to),
        true,
    )?;
    #[cfg(windows)]
    if let Some(pid) = closing_pid {
        if ends_session(cmd, response.success, response.data.as_ref()) {
            // Never kill the daemon or replay a command just because cleanup
            // is slow. The reply already confirmed the close.
            let _ = wait_for_pid_exit(Some(pid), Duration::from_secs(1));
        }
    }
    Ok(response)
}

/// The daemon stops admitting commands and the Windows CLI waits for exit
/// on exactly the same replies. An incomplete close stays available for retry.
pub(crate) fn ends_session(cmd: &Value, success: bool, data: Option<&Value>) -> bool {
    let flag = |key: &str| data.and_then(|d| d.get(key)).and_then(Value::as_bool) == Some(true);
    match cmd.get("action").and_then(Value::as_str) {
        Some("close" | "done") => success,
        Some("tab_close") => success && flag("sessionClosed"),
        // A handoff that kept the tab exits without the SIGTERM tab sweep.
        Some(crate::upgrade_handoff::HANDOFF_ACTION) => flag("tabKept"),
        _ => false,
    }
}

/// The most a command may take overall while the daemon keeps sending
/// keepalives. An `upload` streamed over the extension relay can wait its turn
/// behind another upload and then take time in proportion to the file, so its
/// ceiling scales with the files' size; a flat 180 s cut off a busy upload
/// and reported a healthy daemon as stuck (#506).
fn client_overall_ceiling(cmd: &Value, read_to: Duration) -> Duration {
    let base = read_to.max(Duration::from_secs(180));
    let action = cmd.get("action").and_then(|v| v.as_str()).unwrap_or("");
    if action == "upload" {
        let files = cmd
            .get("files")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str());
        return base.max(crate::native::upload::client_ceiling(
            crate::native::upload::total_size(files),
        ));
    }
    if matches!(
        action,
        "download" | "download_url" | "waitfordownload" | "wait" | "script"
    ) {
        if let Some(ms) = cmd
            .get("timeout")
            .or_else(|| cmd.get("timeout_ms"))
            .and_then(|v| v.as_u64())
            .filter(|&ms| ms > 0)
        {
            return base.max(Duration::from_millis(ms).saturating_add(Duration::from_secs(30)));
        }
    }
    base
}

fn exchange_command(
    mut stream: Connection,
    cmd: &Value,
    session: &str,
    read_to: Duration,
    overall: Duration,
    stop_on_close: bool,
) -> Result<Response, String> {
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let mut cmd = cmd.clone();
    cmd["_keepalive"] = Value::Bool(true);
    #[cfg(all(
        windows,
        target_arch = "x86_64",
        feature = "windows-build-identity-prototype",
        feature = "windows-tcp-owner-prototype"
    ))]
    let focus_client = if cmd.get("allowFocusRecovery").and_then(Value::as_bool) == Some(true) {
        let mut nonce = [0u8; 32];
        getrandom::getrandom(&mut nonce)
            .map_err(|_| "could not create private focus callback nonce")?;
        crate::native::focus_recovery::control::attach_offer(&mut cmd, true, nonce)
            .map_err(|e| format!("private focus offer: {e:?}"))?
    } else {
        None
    };
    #[cfg(all(
        windows,
        target_arch = "x86_64",
        feature = "windows-build-identity-prototype",
        feature = "windows-tcp-owner-prototype"
    ))]
    let offered_focus = focus_client.is_some();
    #[cfg(not(all(
        windows,
        target_arch = "x86_64",
        feature = "windows-build-identity-prototype",
        feature = "windows-tcp-owner-prototype"
    )))]
    let offered_focus = false;
    let mut json_str = serde_json::to_string(&cmd).map_err(|e| e.to_string())?;
    json_str.push('\n');
    stream
        .write_all(json_str.as_bytes())
        .map_err(|e| if offered_focus {
            format!("{OUTCOME_UNKNOWN} focus-enabled request write failed ({e}); it may have reached the daemon. Check the session before repeating the operation.")
        } else { format!("Failed to send: {}", e) })?;

    let started = std::time::Instant::now();
    #[cfg(all(
        windows,
        target_arch = "x86_64",
        feature = "windows-build-identity-prototype",
        feature = "windows-tcp-owner-prototype"
    ))]
    if let Some(client) = focus_client {
        let mut reader = FocusReplySource {
            reader: BufReader::new(stream),
            client,
        };
        return await_reply(
            &mut reader,
            || started.elapsed(),
            session,
            read_to,
            overall,
            stop_on_close,
        );
    }
    let mut reader = BufReader::new(stream);
    await_reply(
        &mut reader,
        || started.elapsed(),
        session,
        read_to,
        overall,
        stop_on_close,
    )
}

/// One bounded read of the daemon's reply stream.
enum ReplyRead {
    /// A whole line: a blank keepalive or the reply itself.
    Line(String),
    /// Nothing complete arrived within the read's timeout.
    TimedOut,
    /// The daemon closed the connection.
    Closed,
    Failed(std::io::Error),
}

/// Where [`await_reply`] reads from: the daemon socket, or a scripted stream
/// in tests, which is what lets the stall budget and the ceiling be tested
/// without racing a real clock.
trait ReplySource {
    fn read_line_within(&mut self, timeout: Duration) -> ReplyRead;
}

#[cfg(all(
    windows,
    target_arch = "x86_64",
    feature = "windows-build-identity-prototype",
    feature = "windows-tcp-owner-prototype"
))]
struct FocusReplySource {
    reader: BufReader<Connection>,
    client: crate::native::focus_recovery::control::Client,
}

#[cfg(all(
    windows,
    target_arch = "x86_64",
    feature = "windows-build-identity-prototype",
    feature = "windows-tcp-owner-prototype"
))]
impl FocusReplySource {
    fn failure(message: impl Into<String>) -> std::io::Error {
        std::io::Error::other(message.into())
    }

    fn read_private_line(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<(Vec<u8>, bool, std::time::Instant)> {
        use crate::native::focus_recovery::control::PREFIX;
        let mut deadline = std::time::Instant::now() + timeout;
        let mut bytes = Vec::new();
        let mut control = false;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(Self::failure("private focus reply deadline expired"));
            }
            self.reader.get_ref().set_read_timeout(Some(remaining))?;
            let chunk = self.reader.fill_buf()?;
            if chunk.is_empty() {
                if bytes.is_empty() {
                    return Err(Self::failure(
                        "focus-enabled request disconnected without a reply",
                    ));
                }
                return Ok((bytes, false, deadline)); // preserve ordinary legacy EOF-delimited JSON
            }
            let n = chunk
                .iter()
                .position(|b| *b == b'\n')
                .map_or(chunk.len(), |i| i + 1);
            let complete = chunk[n - 1] == b'\n';
            bytes.extend_from_slice(&chunk[..n]);
            self.reader.consume(n);
            if bytes.starts_with(PREFIX.as_bytes()) {
                if !control {
                    control = true;
                    deadline = deadline.min(std::time::Instant::now() + Duration::from_secs(3));
                }
                if bytes.len() > 4096 {
                    return Err(Self::failure("private focus frame exceeds 4 KiB"));
                }
            }
            if complete {
                return Ok((bytes, true, deadline));
            }
        }
    }

    fn next_line(&mut self, timeout: Duration) -> std::io::Result<String> {
        use crate::native::focus_recovery::control::ClientLine;
        let (bytes, complete, line_deadline) = self.read_private_line(timeout)?;
        match self
            .client
            .inspect(&bytes)
            .map_err(|e| Self::failure(format!("private focus frame refused: {e:?}")))?
        {
            ClientLine::Ordinary => {
                String::from_utf8(bytes).map_err(|_| Self::failure("non-UTF8 daemon response"))
            }
            ClientLine::Request(request) => {
                if !complete {
                    return Err(Self::failure("incomplete private focus frame"));
                }
                let deadline =
                    line_deadline.min(std::time::Instant::now() + Duration::from_secs(3));
                let Connection::Tcp(socket) = self.reader.get_ref();
                let reply = crate::native::focus_recovery::authorize(socket, request, deadline)
                    .map_err(Self::failure)?;
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(Self::failure(
                        "private focus authorization deadline expired",
                    ));
                }
                self.reader.get_ref().set_write_timeout(Some(remaining))?;
                self.reader.get_mut().write_all(&reply.bytes)?;
                if let Some(reason) = reply.refusal {
                    // The daemon aborts this preflight, but remains healthy.
                    // Return through Failed, never kill_stale_daemon or replay.
                    return Err(Self::failure(format!(
                        "native foreground authorization refused: {reason}"
                    )));
                }
                Ok(String::new()) // consume privately; ordinary overall ceiling is unchanged
            }
        }
    }
}

#[cfg(all(
    windows,
    target_arch = "x86_64",
    feature = "windows-build-identity-prototype",
    feature = "windows-tcp-owner-prototype"
))]
impl ReplySource for FocusReplySource {
    fn read_line_within(&mut self, timeout: Duration) -> ReplyRead {
        match self.next_line(timeout) {
            Ok(line) => ReplyRead::Line(line),
            // This root may intentionally close after a callback error while
            // its daemon remains healthy. All offered-root read failures are
            // unknown outcomes, not permission to kill that daemon or retry.
            Err(error) => ReplyRead::Failed(error),
        }
    }
}

impl ReplySource for BufReader<Connection> {
    fn read_line_within(&mut self, timeout: Duration) -> ReplyRead {
        self.get_ref().set_read_timeout(Some(timeout)).ok();
        let mut line = String::new();
        match self.read_line(&mut line) {
            Ok(0) => ReplyRead::Closed,
            Ok(_) => ReplyRead::Line(line),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                ReplyRead::TimedOut
            }
            Err(e) => ReplyRead::Failed(e),
        }
    }
}

/// Wait for the reply to a command already sent. `elapsed` is the time since
/// it was sent.
///
/// Under load, commands that succeeded at 51s were killed at 45s: one
/// command can make several sequential CDP calls. Blank keepalives renew
/// the stall budget (`read_to`), not the overall ceiling (`overall`). Older
/// daemons just reply once. A daemon that closes the connection without a
/// reply is stopped and its state cleared, unless `stop_on_close` is false
/// (a caller that must leave the session's daemon alone).
fn await_reply(
    reader: &mut impl ReplySource,
    elapsed: impl Fn() -> Duration,
    session: &str,
    read_to: Duration,
    overall: Duration,
    stop_on_close: bool,
) -> Result<Response, String> {
    let mut heard_keepalive = false;
    let busy = || {
        format!(
            "{OUTCOME_UNKNOWN} daemon still busy with the previous command for session \
             '{session}'. The command was sent and may still run or have run: wait, then check \
             what happened with `chrome-use session last`; do not replay a side-effecting \
             command."
        )
    };
    loop {
        let remaining = overall.saturating_sub(elapsed());
        if remaining.is_zero() {
            return Err(busy());
        }
        let ceiling_limited = remaining < read_to;
        let response_line = match reader.read_line_within(read_to.min(remaining)) {
            ReplyRead::Line(line) => line,
            ReplyRead::TimedOut if ceiling_limited && heard_keepalive => return Err(busy()),
            ReplyRead::TimedOut => {
                return Err(format!(
                    "session unresponsive: no response within {}s — the browser connection is \
                     likely stale. Reconnect with `connect`, or close and reopen the session.",
                    read_to.as_secs()
                ))
            }
            // The command was already written: whatever ends the read now, it
            // may have run, so it is never retried and never reported as
            // done (#687).
            ReplyRead::Failed(e) => {
                return Err(format!(
                    "{OUTCOME_UNKNOWN} lost the reply from the daemon for session '{session}' \
                     ({e}). The command was sent and may have run; check what happened with \
                     `chrome-use session last` before repeating a side-effecting command."
                ))
            }
            ReplyRead::Closed if !stop_on_close => {
                return Err(format!(
                    "daemon for session '{session}' closed the connection without replying"
                ))
            }
            ReplyRead::Closed => {
                kill_stale_daemon(session);
                return Err(format!(
                    "{OUTCOME_UNKNOWN} daemon disconnected unexpectedly for session '{session}' \
                     while it ran this command, which may have run. The unreachable daemon was \
                     stopped and its stale state was cleared. Check what happened with \
                     `chrome-use session last` (and the page) before repeating a side-effecting \
                     command; a read can simply be run again."
                ));
            }
        };
        if response_line.trim().is_empty() {
            heard_keepalive = true;
            continue;
        }
        // A reply cut off midway (the daemon gave up on a stalled write or
        // died) parses as "EOF", which the retry classifier takes for a
        // command that never ran. It was sent, so it is never replayed.
        return serde_json::from_str(&response_line).map_err(|e| {
            format!(
                "{OUTCOME_UNKNOWN} invalid daemon response ({:?} at line {}, column {}); check \
                 the session before repeating the sent operation.",
                e.classify(),
                e.line(),
                e.column()
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        client_read_budget, daemon_cdp_budget, health_probe, internal, is_internal,
        panel_action_id, Response,
    };
    use serde_json::json;

    #[test]
    fn inventories_require_the_exact_filter_echo_even_after_a_capability_check() {
        let expected = json!({"match":["report"], "host":["example.com"]});
        let inventory = |data| Response {
            success: true,
            data: Some(data),
            ..Default::default()
        };
        for data in [
            json!({"browserTabs":[{"title":"unrelated"}]}),
            json!({"filters":null}),
            json!({"filters":{"match":["report"]}}),
            json!({"filters":{"match":["report"],"host":["other.example"]}}),
        ] {
            assert!(super::check_tab_filters(Some(&expected), inventory(data)).is_err());
        }
        assert!(
            super::check_tab_filters(Some(&expected), inventory(json!({"filters":expected})))
                .is_ok()
        );
        assert!(super::check_tab_filters(None, inventory(json!({}))).is_ok());
        let error = Response {
            error: Some("no browser".into()),
            data: Some(json!({"browserTabs":[{}]})),
            ..Default::default()
        };
        let error = super::check_tab_filters(Some(&expected), error).unwrap();
        assert_eq!(error.error.as_deref(), Some("no browser"));
        assert!(error.data.is_none());
    }

    #[test]
    fn filtered_inventory_preserves_pending_approval_without_tab_data() {
        let filters = json!({"host":["docs.example"]});
        let check = |data| {
            super::check_tab_filters(
                Some(&filters),
                Response {
                    success: true,
                    data: Some(data),
                    ..Default::default()
                },
            )
        };
        let gate = json!({
            "confirmation_required": true, "confirmation_id": "list-1",
            "action": "tab_list", "category": "tab_list",
            "description": "Run the requested command", "requestedActions": ["tab_list"]
        });
        let mut pending = gate.clone();
        pending["extra"] = json!("unrelated");
        assert_eq!(check(pending).unwrap().data, Some(gate.clone()));
        assert!(check(json!({"confirmation_required":true})).is_err());
        for field in ["browserTabs", "tabs"] {
            let mut mixed = gate.clone();
            mixed[field] = json!([{"title":"unrelated"}]);
            mixed["filters"] = filters.clone();
            assert!(check(mixed).is_err());
        }
    }

    #[test]
    fn only_a_completed_session_close_waits_for_exit() {
        let close = json!({"action": "close"});
        let tab = json!({"action": "tab_close"});
        let last = json!({"sessionClosed": true});
        assert!(!super::ends_session(&close, false, None));
        assert!(super::ends_session(&close, true, None));
        assert!(super::ends_session(&json!({"action": "done"}), true, None));
        assert!(!super::ends_session(&tab, true, None));
        assert!(super::ends_session(&tab, true, Some(&last)));
        assert!(!super::ends_session(&tab, false, Some(&last)));
    }

    /// The health probe and the other commands the CLI sends for itself are
    /// marked, so their replies leave the accepted dialogs for the next one.
    #[test]
    fn the_health_probe_is_an_internal_command() {
        assert!(is_internal(&health_probe()));
        assert!(is_internal(&internal(
            json!({ "id": "x", "action": "launch" })
        )));
        assert!(!is_internal(&json!({ "id": "x", "action": "launch" })));
        assert!(!is_internal(
            &json!({ "id": "x", "action": "launch", "_internal": "yes" })
        ));
    }

    /// A reply that sums up another one takes over its dialogs, after its
    /// own, also when it had no data; one that replaces it, before its own.
    #[test]
    fn handled_dialogs_move_from_one_reply_to_another() {
        let mut first: Response = serde_json::from_value(
            json!({ "success": true, "data": { "dialogsHandled": [{ "message": "a" }] } }),
        )
        .unwrap();
        let mut empty = Response::default();
        empty.add_handled_dialogs(first.take_handled_dialogs());
        assert_eq!(first.data, Some(json!({})));
        let mut second: Response = serde_json::from_value(
            json!({ "success": true, "data": { "dialogsHandled": [{ "message": "b" }] } }),
        )
        .unwrap();
        second.add_handled_dialogs(empty.take_handled_dialogs());
        assert_eq!(
            second.data,
            Some(json!({ "dialogsHandled": [{ "message": "b" }, { "message": "a" }] }))
        );
        assert!(empty.take_handled_dialogs().is_empty());
        second.prepend_handled_dialogs(vec![json!({ "message": "c" })]);
        assert_eq!(
            second.data,
            Some(json!({ "dialogsHandled": [
                { "message": "c" }, { "message": "b" }, { "message": "a" },
            ] }))
        );
        let mut none = Response::default();
        none.prepend_handled_dialogs(Vec::new());
        assert_eq!(none.data, None);
    }

    #[test]
    fn only_a_hyphenated_uuid_is_a_panel_action_id() {
        let id = "0b5c3f4e-8a7d-4c2b-9e1f-6a2d8c4b7e90";
        assert_eq!(panel_action_id(Some(id)), Some(id));
        for bad in [
            "",
            "t1",
            "0b5c3f4e8a7d4c2b9e1f6a2d8c4b7e90",
            "{0b5c3f4e-8a7d-4c2b-9e1f-6a2d8c4b7e90}",
            "0b5c3f4e-8a7d-4c2b-9e1f-6a2d8c4b7e9z",
        ] {
            assert_eq!(panel_action_id(Some(bad)), None, "{bad:?}");
        }
        assert_eq!(panel_action_id(None), None);
    }

    /// `--json` output is the serialized `Response`: the MCP server reads
    /// `actionContext` from it, on errors too.
    #[test]
    fn action_context_survives_to_json_output() {
        let reply = json!({"success": false, "error": "x", "actionContext": {"actionId": "a"}});
        let resp: Response = serde_json::from_value(reply).unwrap();
        let out = serde_json::to_value(&resp).unwrap();
        assert_eq!(out["actionContext"]["actionId"], "a");
        let plain: Response = serde_json::from_value(json!({"success": true})).unwrap();
        assert!(serde_json::to_value(&plain)
            .unwrap()
            .get("actionContext")
            .is_none());
    }

    #[test]
    fn an_upload_ceiling_scales_with_its_files_and_others_keep_180s() {
        use std::time::Duration;
        let read_to = Duration::from_secs(45);
        let flat = super::client_overall_ceiling(&json!({ "action": "click" }), read_to);
        assert_eq!(flat, Duration::from_secs(180));

        let dir = std::env::temp_dir().join(format!("cu-ceiling-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("small.bin");
        let big = dir.join("big.bin");
        std::fs::write(&small, vec![0u8; 1024]).unwrap();
        // Sparse: the length is what counts, not what is on disk.
        std::fs::File::create(&big)
            .unwrap()
            .set_len(200 * 1024 * 1024)
            .unwrap();
        let ceiling = |files: Vec<&std::path::Path>| {
            let files: Vec<String> = files.iter().map(|p| p.display().to_string()).collect();
            super::client_overall_ceiling(
                &json!({ "action": "upload", "selector": "input", "files": files }),
                read_to,
            )
        };
        let small_ceiling = ceiling(vec![&small]);
        let big_ceiling = ceiling(vec![&small, &big]);
        // The queue wait alone already passes the old flat 180 s.
        assert!(small_ceiling > flat);
        assert_eq!(
            big_ceiling,
            crate::native::upload::client_ceiling(200 * 1024 * 1024 + 1024)
        );
        assert!(big_ceiling > small_ceiling);
        let _ = std::fs::remove_dir_all(&dir);

        // Explicit long timeout on download / waitfordownload / script raises the ceiling
        // past the 180s default with a 30s grace buffer.
        for action in ["download", "download_url", "waitfordownload", "script"] {
            let dl_ceiling = super::client_overall_ceiling(
                &json!({ "action": action, "timeout": 300_000 }),
                read_to,
            );
            assert_eq!(dl_ceiling, Duration::from_secs(330), "action={action}");
        }
    }

    #[test]
    fn only_an_explicit_off_value_drops_timing() {
        for off in ["0", "false", "OFF", " no "] {
            assert!(super::timing_disabled(Some(off)), "{off}");
        }
        for on in ["1", "true", "", "yes"] {
            assert!(!super::timing_disabled(Some(on)), "{on}");
        }
        assert!(!super::timing_disabled(None));
    }

    /// A daemon on a fake clock: each line arrives `after` the previous one
    /// (or the start), and a read that would wait longer than its timeout
    /// times out, advancing the clock by exactly that timeout. No thread, no
    /// sleep, no wall clock: the outcome depends only on the script.
    struct ScriptedDaemon {
        clock: std::rc::Rc<std::cell::Cell<std::time::Duration>>,
        lines: std::collections::VecDeque<(std::time::Duration, &'static str)>,
        /// The timeout of every read, in order.
        reads: Vec<std::time::Duration>,
    }

    impl super::ReplySource for ScriptedDaemon {
        fn read_line_within(&mut self, timeout: std::time::Duration) -> super::ReplyRead {
            self.reads.push(timeout);
            match self.lines.front_mut() {
                Some((after, line)) if *after <= timeout => {
                    self.clock.set(self.clock.get() + *after);
                    let line = line.to_string();
                    self.lines.pop_front();
                    super::ReplyRead::Line(line)
                }
                Some((after, _)) => {
                    *after -= timeout;
                    self.clock.set(self.clock.get() + timeout);
                    super::ReplyRead::TimedOut
                }
                None => {
                    self.clock.set(self.clock.get() + timeout);
                    super::ReplyRead::TimedOut
                }
            }
        }
    }

    const REPLY: &str = "{\"success\":true,\"data\":{\"done\":true}}\n";

    /// Run [`super::await_reply`] against `lines` with a 120ms stall budget
    /// and `overall_ms` ceiling: the result, the fake time it ended at, and
    /// the timeout of each read.
    fn scripted_exchange(
        lines: Vec<(u64, &'static str)>,
        overall_ms: u64,
    ) -> (
        Result<super::Response, String>,
        std::time::Duration,
        Vec<std::time::Duration>,
    ) {
        use std::time::Duration;
        let clock = std::rc::Rc::new(std::cell::Cell::new(Duration::ZERO));
        let mut daemon = ScriptedDaemon {
            clock: clock.clone(),
            lines: lines
                .into_iter()
                .map(|(ms, l)| (Duration::from_millis(ms), l))
                .collect(),
            reads: Vec::new(),
        };
        let result = super::await_reply(
            &mut daemon,
            || clock.get(),
            "keepalive-test",
            Duration::from_millis(120),
            Duration::from_millis(overall_ms),
            true,
        );
        (result, clock.get(), daemon.reads)
    }

    fn ms(n: u64) -> std::time::Duration {
        std::time::Duration::from_millis(n)
    }

    #[test]
    fn keepalives_allow_a_reply_after_the_stall_budget() {
        // Twelve keepalives 20ms apart, then the reply: 260ms in all, more
        // than twice the 120ms stall budget, and no gap reaches it.
        let mut lines = vec![(20, "\n"); 12];
        lines.push((20, REPLY));
        let (result, at, reads) = scripted_exchange(lines, 1000);
        let reply = result.unwrap_or_else(|e| panic!("{e}"));
        assert!(reply.success);
        assert_eq!(reply.data.unwrap()["done"], true);
        assert_eq!(at, ms(260));
        // Each keepalive renewed the full stall budget.
        assert!(reads.iter().all(|r| *r == ms(120)), "{reads:?}");
    }

    #[test]
    fn a_keepalive_does_not_lift_the_stall_budget() {
        // One keepalive, then silence: unresponsive one stall budget after
        // it, long before the ceiling.
        let (result, at, _) = scripted_exchange(vec![(20, "\n")], 1000);
        let error = result.err().unwrap();
        assert!(super::is_session_unresponsive_error(&error), "{error}");
        assert_eq!(at, ms(140));
    }

    #[test]
    fn a_reply_cut_off_midway_is_an_unknown_outcome() {
        let (result, _, _) = scripted_exchange(vec![(0, "{\"success\":true,\"da")], 1000);
        let error = result.err().unwrap();
        assert!(error.starts_with(super::OUTCOME_UNKNOWN), "{error}");
        assert!(!super::is_transient_error(&error), "{error}");
    }

    #[test]
    fn silence_keeps_the_session_unresponsive_error() {
        let (result, at, _) = scripted_exchange(Vec::new(), 1000);
        let error = result.err().unwrap();
        assert!(super::is_session_unresponsive_error(&error), "{error}");
        assert_eq!(at, ms(120));
    }

    #[test]
    fn keepalives_cannot_extend_the_overall_ceiling() {
        // Keepalives every 20ms forever, reply never: refused as busy exactly
        // at the 180ms ceiling, the last read cut to what was left of it.
        let (result, at, reads) = scripted_exchange(vec![(20, "\n"); 100], 180);
        let error = result.err().unwrap();
        assert!(error.contains("still busy"), "{error}");
        assert!(!super::is_session_unresponsive_error(&error));
        assert!(!super::is_transient_error(&error));
        assert_eq!(at, ms(180));
        assert!(reads.iter().all(|r| *r <= ms(120)), "{reads:?}");
    }

    #[test]
    fn a_reply_cut_off_by_the_ceiling_without_keepalives_is_unresponsive() {
        // No keepalive was ever heard: a daemon silent until the ceiling is
        // a stale connection, not a busy one.
        let (result, at, _) = scripted_exchange(vec![(500, REPLY)], 100);
        let error = result.err().unwrap();
        assert!(super::is_session_unresponsive_error(&error), "{error}");
        assert_eq!(at, ms(100));
    }

    #[cfg(unix)]
    #[test]
    fn older_daemon_can_reply_without_keepalives() {
        use std::io::{BufRead, BufReader, Write};
        use std::time::Duration;
        let (client, mut daemon) = std::os::unix::net::UnixStream::pair().unwrap();
        daemon.write_all(b"{\"success\":true}\n").unwrap();
        let reply = super::exchange_command(
            super::Connection::Unix(client),
            &json!({"action": "url"}),
            "keepalive-test",
            Duration::from_millis(120),
            Duration::from_secs(1),
            true,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(reply.success);
        // The command went out asking for keepalives.
        let mut line = String::new();
        BufReader::new(daemon).read_line(&mut line).unwrap();
        let cmd: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(cmd["_keepalive"], true);
    }

    #[cfg(unix)]
    #[test]
    fn a_caller_that_must_not_stop_the_daemon_only_gets_an_error_on_close() {
        use std::io::BufRead;
        use std::time::Duration;
        let (client, daemon) = std::os::unix::net::UnixStream::pair().unwrap();
        // The daemon reads the command and hangs up without a reply.
        let hangup = std::thread::spawn(move || {
            let mut line = String::new();
            std::io::BufReader::new(&daemon)
                .read_line(&mut line)
                .unwrap();
        });
        let error = super::exchange_command(
            super::Connection::Unix(client),
            &json!({"action": "screenshot"}),
            "panel-no-stop-test",
            Duration::from_millis(120),
            Duration::from_secs(1),
            false,
        )
        .err()
        .unwrap_or_default();
        hangup.join().unwrap();
        // Not the stopping path, which would report the daemon stopped.
        assert!(
            error.contains("closed the connection without replying"),
            "{error}"
        );
    }

    #[test]
    fn a_kept_reason_round_trips_and_an_empty_map_removes_the_file() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().expect("tempdir");
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            dir.path().to_str().expect("utf-8"),
        );
        let session = "kept-round-trip";

        assert!(super::read_kept_tabs(session).is_empty(), "starts empty");
        assert_eq!(
            super::set_kept_tab(session, "TARGET-A", "handoff").expect("set"),
            None,
            "first write replaces nothing"
        );
        assert_eq!(
            super::read_kept_tabs(session)
                .get("TARGET-A")
                .map(String::as_str),
            Some("handoff")
        );
        // Re-keeping the same tab reports what it replaced, so a caller can say
        // "was handoff, now deliverable" instead of silently overwriting.
        assert_eq!(
            super::set_kept_tab(session, "TARGET-A", "deliverable").expect("re-set"),
            Some("handoff".to_string())
        );

        assert_eq!(
            super::clear_kept_tab(session, "TARGET-A").expect("clear"),
            Some("deliverable".to_string())
        );
        // Emptying removes the file rather than leaving `{}` behind: "no kept
        // tabs" must have one representation, not two.
        assert!(
            !dir.path()
                .join(format!("{session}.kept-tabs.json"))
                .exists(),
            "an empty map must remove the file"
        );
        assert_eq!(
            super::clear_kept_tab(session, "TARGET-A").expect("clear again"),
            None,
            "clearing an absent tab is not an error"
        );
    }

    #[test]
    fn a_malformed_kept_tabs_file_reads_as_empty_not_as_an_error() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().expect("tempdir");
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            dir.path().to_str().expect("utf-8"),
        );
        let session = "kept-malformed";
        std::fs::write(
            dir.path().join(format!("{session}.kept-tabs.json")),
            b"{ not json",
        )
        .expect("write garbage");

        // This store is labels, never rights: a lost reason costs a label, and
        // must never be able to fail a command or imply a tab is closable.
        assert!(
            super::read_kept_tabs(session).is_empty(),
            "a malformed file reads as 'no reason recorded'"
        );
    }

    #[test]
    fn the_client_read_budget_always_outlasts_the_daemon_budget() {
        // Three layers police the same command: extension (8s + 2ms/byte, cap
        // 120s), daemon (30s + 4ms/byte, cap 180s), and this socket read. Each
        // must outlast the one below, or the outer one cuts first and the
        // inner, more specific error never reaches the caller. Scaling the
        // lower two while leaving this one flat is exactly how a 100 KB insert
        // died at ~55s and looked like a dead session.
        for len in [0usize, 1_000, 34_000, 100_000, 150_000, 10_000_000] {
            let cmd = json!({
                "action": "keyboard", "subaction": "insertText", "text": "a".repeat(len)
            });
            let daemon = daemon_cdp_budget(&cmd);
            let client = client_read_budget(&cmd);
            // `daemon_cdp_budget` restates what the CDP client actually
            // enforces, because this side only ever sees the CLI-shaped
            // command. A restatement that is not checked is a copy waiting to
            // drift, so pin the two together on every size: if someone retunes
            // `command_timeout` alone, this fails instead of silently
            // reopening the gap the branch just closed.
            let enforced = crate::native::cdp::client::command_timeout(
                "Input.insertText",
                Some(&json!({ "text": "a".repeat(len) })),
            );
            assert_eq!(
                daemon, enforced,
                "connection.rs mirror drifted from the enforced CDP budget at {len} bytes"
            );
            assert!(
                client > daemon,
                "client {client:?} must outlast daemon {daemon:?} for {len} bytes"
            );
            // And the daemon must outlast the extension's own scaled budget.
            let extension = std::cmp::min(8_000 + (len as u64) * 2, 300_000);
            assert!(
                daemon.as_millis() as u64 > extension,
                "daemon {daemon:?} must outlast extension {extension}ms for {len} bytes"
            );
        }
    }

    /// The preferred port must stay out of the Windows ephemeral range.
    ///
    /// #327: it was derived into 49152-65534, the range Windows hands to every
    /// other program's outbound sockets, so an unrelated process was routinely
    /// already listening on it.
    #[cfg(windows)]
    #[test]
    fn the_preferred_port_avoids_the_windows_ephemeral_range() {
        for session in ["default", "my-session", "work", "", "cu-final2", "cu-pin"] {
            let port = super::get_port_for_session(session);
            assert!(
                port < 49152,
                "{session:?} -> {port} is in the ephemeral range"
            );
            assert!(
                (21000..32000).contains(&port),
                "{session:?} -> {port} is outside the reserved range"
            );
        }
    }

    /// Windows could never self-heal a missing endpoint: the recovery is keyed
    /// on "os error 2", which a Unix socket reports and a TCP connect never
    /// does, so the branch that clears stale state and starts a fresh daemon
    /// was unreachable there (#327). The Windows "no announced port" error is
    /// worded to reach it — if someone rewords it, this fails rather than
    /// silently restoring the hang.
    #[test]
    fn a_missing_windows_endpoint_reaches_the_stale_state_recovery() {
        let windows_no_port =
            "Failed to connect: no daemon endpoint for session 'cu-pin' (os error 2)";
        assert!(super::is_missing_endpoint_error(windows_no_port));

        // The Unix wording that has always reached it, for contrast.
        assert!(super::is_missing_endpoint_error(
            "Failed to connect: No such file or directory (os error 2)"
        ));
        // A connection that was refused is a different situation and must NOT
        // be mistaken for a missing endpoint.
        assert!(!super::is_missing_endpoint_error(
            "Failed to connect: Connection refused (os error 61)"
        ));
    }

    #[test]
    fn only_payload_sized_commands_widen_the_read_budget() {
        // An ordinary command keeps the flat 45s, so a genuinely hung session
        // still fails as fast as it used to.
        let plain = json!({ "action": "eval", "expression": "1" });
        assert_eq!(
            client_read_budget(&plain),
            std::time::Duration::from_secs(45)
        );
        let empty_insert = json!({ "action": "keyboard", "subaction": "insertText", "text": "" });
        assert_eq!(
            client_read_budget(&empty_insert),
            std::time::Duration::from_secs(45)
        );
        // An explicit per-command timeout still wins (script's op-list budget).
        let scripted = json!({ "action": "script", "timeout_ms": 90_000u64 });
        assert_eq!(
            client_read_budget(&scripted),
            std::time::Duration::from_secs(105)
        );
    }

    use super::*;
    use crate::test_utils::EnvGuard;

    // === Cross-Platform File Lock Tests (Fix for the Windows no-op stub) ===
    //
    // `acquire_file_lock` takes its path as a plain argument rather than
    // reading it from the environment, so these run with no env var
    // mutation — safe under this test binary's parallel execution and the
    // shared `ENV_MUTEX` other tests here rely on.

    #[cfg(unix)]
    #[test]
    fn lifecycle_lock_release_does_not_wait_for_a_forked_child() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inherited.lock");
        let held = acquire_file_lock(&path, "fixture").unwrap();
        let contender = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mut gate = [0; 2];
        assert_eq!(unsafe { libc::pipe(gate.as_mut_ptr()) }, 0);
        let child = unsafe { libc::fork() };
        if child == 0 {
            // Only async-signal-safe operations in the forked child. It retains
            // the inherited lock fd until the parent has tried to reacquire.
            unsafe {
                libc::close(gate[1]);
                let mut byte = 0u8;
                libc::read(gate[0], (&mut byte as *mut u8).cast(), 1);
                libc::_exit(0);
            }
        }
        assert!(child > 0, "fork failed");
        unsafe {
            libc::close(gate[0]);
        }
        drop(held);
        let reacquired = contender.try_lock();
        // Always release/reap the child before asserting the result.
        unsafe {
            libc::write(gate[1], b"x".as_ptr().cast(), 1);
            libc::close(gate[1]);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
        assert!(
            reacquired.is_ok(),
            "local guard release retained an inherited lock"
        );
    }

    #[test]
    fn test_acquire_file_lock_creates_file_and_returns_open_handle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.lock");

        let file = acquire_file_lock(&path, "test").expect("should acquire lock");
        assert!(path.exists());
        drop(file);
    }

    #[test]
    fn test_acquire_file_lock_creates_missing_parent_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("dir").join("test.lock");

        let file = acquire_file_lock(&path, "test").expect("should acquire lock");
        assert!(path.exists());
        drop(file);
    }

    #[test]
    fn test_acquire_file_lock_excludes_concurrent_holder_on_this_platform() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.lock");

        let held = acquire_file_lock(&path, "test").expect("first lock should succeed");

        // A second, independent handle on the SAME path must NOT be able to
        // take the exclusive lock while the first is held. This is exactly
        // the Windows regression Fix 1 closes: the old `#[cfg(not(unix))]`
        // branch returned an empty struct locking nothing, so two concurrent
        // `chrome-use` invocations on Windows both believed the lock was
        // free and raced on daemon startup.
        let contender = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .expect("should open contender handle");
        assert!(
            contender.try_lock().is_err(),
            "second handle must not acquire the lock while the first holds it"
        );

        drop(held);

        // Dropping the first handle closes its fd/handle, which must release
        // the lock — the RAII-drop semantics `SessionLifecycleLock` and
        // `RelayRecoveryLock` depend on.
        contender
            .try_lock()
            .expect("lock must be free once the first holder is dropped");
    }

    #[test]
    fn idle_cleanup_needs_direct_unique_creation_and_exact_endpoint() {
        let (_guard, _dir) = socket_dir_for_test();
        let endpoint = "ws://test-only";
        let mut record = registry(endpoint, None, &["a", "b", "c", "d"]);
        record.chrome_tab_ids = BTreeMap::from([("a".into(), 1), ("b".into(), 2), ("c".into(), 3)]);
        record.inherited_target_ids.insert("b".into());
        fs::write(
            get_created_targets_path("ended"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        write_created_targets("other", endpoint, &ids(&["c"])).unwrap();
        assert!(idle_record("ended", "ws://other").is_none());
        let idle = idle_record("ended", endpoint).unwrap();
        assert_eq!(idle.targets.len(), 4);
        assert_eq!(idle.eligible, BTreeMap::from([("a".into(), 1)]));
        fs::write(get_kept_tabs_path("ended"), "unreadable").unwrap();
        assert!(idle_record("ended", endpoint).is_none());
    }

    #[test]
    fn created_target_registry_survives_daemon_restart_cleanup() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().expect("tempdir");
        _guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            dir.path().to_str().expect("utf-8 tempdir"),
        );
        _guard.remove("XDG_RUNTIME_DIR");
        let expected =
            std::collections::HashSet::from(["created-a".to_string(), "created-b".to_string()]);

        write_created_targets("restartable", "ws://relay/browser", &expected)
            .expect("persist created targets");
        cleanup_stale_files("restartable");

        assert_eq!(
            read_created_targets("restartable", "ws://relay/browser"),
            expected
        );
        assert!(read_created_targets("restartable", "ws://other/browser").is_empty());

        let replacement = HashSet::from(["created-c".to_string()]);
        write_created_targets("restartable", "ws://relay/browser", &replacement)
            .expect("replace created targets");
        assert_eq!(
            read_created_targets("restartable", "ws://relay/browser"),
            replacement
        );
    }

    fn registry(endpoint: &str, browser: Option<&str>, ids: &[&str]) -> CreatedTargetRegistry {
        CreatedTargetRegistry {
            endpoint_sha256: endpoint_sha256(endpoint),
            browser_sha256: browser.map(str::to_string),
            target_ids: ids.iter().map(|id| id.to_string()).collect(),
            chrome_tab_ids: BTreeMap::new(),
            inherited_target_ids: BTreeSet::new(),
        }
    }

    fn ids(values: &[&str]) -> HashSet<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn no_claims() -> Result<HashSet<String>, String> {
        Ok(HashSet::new())
    }

    #[test]
    fn created_targets_follow_the_relay_profile_not_the_relay_address() {
        let recorded = registry("ws://relay/old-guid", Some("profile-a"), &["t1", "t2"]);

        assert_eq!(
            owned_registry_targets(&recorded, "ws://relay/old-guid", None, || {
                panic!("an endpoint match needs no cross-session check")
            }),
            Ok(RegistryOwnership::SameEndpoint(ids(&["t1", "t2"])))
        );
        // #461: the relay host restarted, so the address is new but the
        // profile, and Chrome's target ids, are not.
        assert_eq!(
            owned_registry_targets(
                &recorded,
                "ws://relay/new-guid",
                Some("profile-a"),
                no_claims
            ),
            Ok(RegistryOwnership::Reassociated(ids(&["t1", "t2"])))
        );
        // A different profile, or a browser with no relay identity, gets nothing.
        assert_eq!(
            owned_registry_targets(
                &recorded,
                "ws://relay/new-guid",
                Some("profile-b"),
                no_claims
            ),
            Ok(RegistryOwnership::Unrelated)
        );
        assert_eq!(
            owned_registry_targets(&recorded, "ws://127.0.0.1:9222/x", None, no_claims),
            Ok(RegistryOwnership::Unrelated)
        );
    }

    #[test]
    fn a_record_from_before_the_profile_key_matches_by_endpoint_only() {
        let old = registry("ws://relay/old-guid", None, &["t1"]);
        assert_eq!(
            owned_registry_targets(&old, "ws://relay/old-guid", Some("profile-a"), no_claims),
            Ok(RegistryOwnership::SameEndpoint(ids(&["t1"])))
        );
        assert_eq!(
            owned_registry_targets(&old, "ws://relay/new-guid", Some("profile-a"), no_claims),
            Ok(RegistryOwnership::Unrelated)
        );
    }

    #[test]
    fn re_association_never_takes_a_tab_another_session_records() {
        let recorded = registry("ws://relay/old-guid", Some("profile-a"), &["t1", "t2"]);
        assert_eq!(
            owned_registry_targets(&recorded, "ws://relay/new-guid", Some("profile-a"), || {
                Ok(ids(&["t2"]))
            }),
            Ok(RegistryOwnership::Reassociated(ids(&["t1"])))
        );
        // Claims that cannot be read are not "no claims".
        assert!(owned_registry_targets(
            &recorded,
            "ws://relay/new-guid",
            Some("profile-a"),
            || { Err("unreadable".to_string()) }
        )
        .is_err());
    }

    /// A socket dir for one test, set as `AGENT_BROWSER_SOCKET_DIR`.
    fn socket_dir_for_test() -> (EnvGuard<'static>, tempfile::TempDir) {
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().expect("tempdir");
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            dir.path().to_str().expect("utf-8 tempdir"),
        );
        guard.remove("XDG_RUNTIME_DIR");
        (guard, dir)
    }

    #[test]
    fn created_targets_survive_a_relay_host_restart_on_disk() {
        let (_guard, _dir) = socket_dir_for_test();
        let profile = Some("profile-a");

        // A record written by a release before #461: endpoint only.
        fs::write(
            get_created_targets_path("mine"),
            serde_json::json!({
                "endpoint_sha256": endpoint_sha256("ws://relay/first"),
                "target_ids": ["t1", "t2", "t3"],
            })
            .to_string(),
        )
        .expect("write legacy record");
        // It cannot be re-associated: nothing says which browser it was on.
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/elsewhere", profile),
            Ok(HashSet::new())
        );
        // Read on its own endpoint, it is migrated to carry the profile key...
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/first", profile),
            Ok(ids(&["t1", "t2", "t3"]))
        );

        // ...so it survives the next restart. Meanwhile another session has
        // recorded t3; that claim wins over a re-association.
        write_created_targets_in("theirs", "ws://relay/first", profile, &ids(&["t3"]))
            .expect("other session record");
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/second", profile),
            Ok(ids(&["t1", "t2"]))
        );
        // The record now lives on the new endpoint without the disputed tab,
        // so even an endpoint-only reader agrees.
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/second", None),
            Ok(ids(&["t1", "t2"]))
        );
        assert!(!created_target_ids("mine").contains("t3"));
        assert_eq!(created_target_ids("theirs"), ids(&["t3"]));

        // A different profile's relay never inherits them.
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/third", Some("profile-b")),
            Ok(HashSet::new())
        );
        assert_eq!(created_target_ids("mine"), ids(&["t1", "t2"]));
    }

    #[test]
    fn a_fully_disputed_record_loses_its_rights_for_good() {
        let (_guard, _dir) = socket_dir_for_test();
        let profile = Some("profile-a");
        write_created_targets_in("mine", "ws://relay/first", profile, &ids(&["t"]))
            .expect("my record");
        write_created_targets_in("theirs", "ws://relay/first", profile, &ids(&["t"]))
            .expect("their record");

        // After a restart their claim takes the only id: nothing for me, and
        // my old record is gone rather than kept for later.
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/second", profile),
            Ok(HashSet::new())
        );
        assert!(!get_created_targets_path("mine").exists());

        // Their record goes away while tab t is still open. Another restart
        // must not hand t back to me.
        forget_created_targets("theirs").expect("drop their record");
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/third", profile),
            Ok(HashSet::new())
        );
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/first", profile),
            Ok(HashSet::new())
        );
    }

    fn tabs(pairs: &[(&str, i64)]) -> HashMap<String, i64> {
        pairs.iter().map(|(t, id)| (t.to_string(), *id)).collect()
    }

    /// #899: a record written before Chrome tab ids were kept still reads,
    /// grants exactly what it did and names no tab ids; a record with no ids
    /// is written in that same format, so an older CLI reads it unchanged.
    #[test]
    fn a_record_without_tab_ids_reads_as_before_and_is_written_as_before() {
        let (_guard, _dir) = socket_dir_for_test();
        let legacy = serde_json::json!({
            "endpoint_sha256": endpoint_sha256("ws://relay/first"),
            "browser_sha256": "profile-a",
            "target_ids": ["t1", "t2"],
        })
        .to_string();
        fs::write(get_created_targets_path("mine"), &legacy).expect("write legacy record");
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/first", Some("profile-a")),
            Ok(ids(&["t1", "t2"]))
        );
        assert!(
            created_target_chrome_tabs_in("mine", "ws://relay/first", Some("profile-a")).is_empty()
        );
        assert_eq!(created_target_ids("mine"), ids(&["t1", "t2"]));
        assert!(has_created_targets("mine"));
        assert_eq!(created_target_count("mine"), 2);

        write_created_targets_in("mine", "ws://relay/first", Some("profile-a"), &ids(&["t1"]))
            .expect("rewrite");
        let written = fs::read_to_string(get_created_targets_path("mine")).unwrap();
        assert!(!written.contains("chrome_tab_ids"), "{written}");
        let value: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "endpoint_sha256": endpoint_sha256("ws://relay/first"),
                "browser_sha256": "profile-a",
                "target_ids": ["t1"],
            })
        );
    }

    /// A session's adoptions come back to the same session on the same
    /// browser only, and an empty set leaves no record behind.
    #[test]
    fn adopted_targets_return_only_to_their_session_and_browser() {
        let (_guard, _dir) = socket_dir_for_test();
        write_adopted_targets("mine", "ws://relay/first", &ids(&["u1"]), &ids(&["u1"]))
            .expect("write");
        assert_eq!(
            read_adopted_targets("mine", "ws://relay/first"),
            ids(&["u1"])
        );
        assert!(read_adopted_targets("other", "ws://relay/first").is_empty());
        assert!(read_adopted_targets_in("mine", "ws://relay/second", Some("profile-a")).is_empty());

        let keyed = serde_json::json!({
            "endpoint_sha256": endpoint_sha256("ws://relay/first"),
            "browser_sha256": "profile-a",
            "target_ids": ["u1"],
        });
        fs::write(get_adopted_targets_path("mine"), keyed.to_string()).expect("keyed");
        // The relay host restarted on another port: same profile, same tabs.
        assert_eq!(
            read_adopted_targets_in("mine", "ws://relay/second", Some("profile-a")),
            ids(&["u1"])
        );
        assert!(read_adopted_targets_in("mine", "ws://relay/second", Some("profile-b")).is_empty());

        write_adopted_targets("mine", "ws://relay/first", &ids(&[]), &ids(&[])).expect("clear");
        assert!(!get_adopted_targets_path("mine").exists());
    }

    /// #899: the tab ids are written next to the target ids, survive a
    /// rewrite by a writer that does not know them, follow the record across
    /// a relay restart, leave with their target, and are never handed to
    /// another browser.
    #[test]
    fn chrome_tab_ids_persist_with_their_targets() {
        let (_guard, _dir) = socket_dir_for_test();
        let profile = Some("profile-a");
        write_created_targets_with_tabs_in(
            "mine",
            "ws://relay/first",
            profile,
            &ids(&["t1", "t2"]),
            // An id for a target the record does not hold is not kept.
            &tabs(&[("t1", 11), ("t2", 12), ("stray", 99)]),
        )
        .expect("record with ids");
        let written = fs::read_to_string(get_created_targets_path("mine")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(value["target_ids"], serde_json::json!(["t1", "t2"]));
        assert_eq!(
            value["chrome_tab_ids"],
            serde_json::json!({"t1": 11, "t2": 12})
        );
        assert_eq!(
            created_target_chrome_tabs_in("mine", "ws://relay/first", profile),
            tabs(&[("t1", 11), ("t2", 12)])
        );

        // A writer that knows no tab ids keeps them; a newer id replaces one.
        write_created_targets_in("mine", "ws://relay/first", profile, &ids(&["t1", "t2"]))
            .expect("plain rewrite");
        write_created_targets_with_tabs_in(
            "mine",
            "ws://relay/first",
            profile,
            &ids(&["t1", "t2"]),
            &tabs(&[("t2", 22)]),
        )
        .expect("moved tab");
        assert_eq!(
            created_target_chrome_tabs_in("mine", "ws://relay/first", profile),
            tabs(&[("t1", 11), ("t2", 22)])
        );

        // Another browser gets none of them.
        assert!(created_target_chrome_tabs_in("mine", "ws://relay/other", None).is_empty());
        assert!(
            created_target_chrome_tabs_in("mine", "ws://relay/other", Some("profile-b")).is_empty()
        );

        // The relay host restarted: the record is re-keyed, ids and all.
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/second", profile),
            Ok(ids(&["t1", "t2"]))
        );
        assert_eq!(
            created_target_chrome_tabs_in("mine", "ws://relay/second", profile),
            tabs(&[("t1", 11), ("t2", 22)])
        );

        // A target that leaves the record takes its id with it.
        write_created_targets_in("mine", "ws://relay/second", profile, &ids(&["t2"]))
            .expect("drop t1");
        assert_eq!(
            created_target_chrome_tabs_in("mine", "ws://relay/second", profile),
            tabs(&[("t2", 22)])
        );

        // A record of another browser does not pass its ids on to a new one.
        write_created_targets_in("mine", "ws://relay/x", Some("profile-b"), &ids(&["t2"]))
            .expect("record on another profile");
        assert!(
            created_target_chrome_tabs_in("mine", "ws://relay/x", Some("profile-b")).is_empty()
        );
    }

    /// #899: a session's record handed to another session brings its tab ids.
    #[test]
    fn merged_records_keep_their_tab_ids() {
        let (_guard, _dir) = socket_dir_for_test();
        let profile = Some("profile-a");
        write_created_targets_with_tabs_in(
            "from",
            "ws://relay/first",
            profile,
            &ids(&["t1"]),
            &tabs(&[("t1", 11)]),
        )
        .expect("from");
        write_created_targets_with_tabs_in(
            "to",
            "ws://relay/first",
            profile,
            &ids(&["t2"]),
            &tabs(&[("t2", 12)]),
        )
        .expect("to");
        merge_created_targets("from", "to").expect("merge");
        assert!(!get_created_targets_path("from").exists());
        assert_eq!(created_target_ids("to"), ids(&["t1", "t2"]));
        assert_eq!(
            created_target_chrome_tabs_in("to", "ws://relay/first", profile),
            tabs(&[("t1", 11), ("t2", 12)])
        );
    }

    /// #993: a tab the taking session adopted by name never becomes its own to
    /// close; one it only picked up from the project's group still does. A
    /// record from before the two were told apart counts all as named.
    #[test]
    fn taking_over_a_record_leaves_tabs_adopted_by_name_adopted() {
        let (_guard, _dir) = socket_dir_for_test();
        let endpoint = "ws://relay/first";
        let ended = || {
            write_created_targets_with_tabs_in(
                "ended",
                endpoint,
                None,
                &ids(&["named", "picked"]),
                &tabs(&[("named", 11), ("picked", 12)]),
            )
            .expect("ended")
        };
        ended();
        write_adopted_targets("b", endpoint, &ids(&["named", "picked"]), &ids(&["named"]))
            .expect("adopted");
        merge_created_targets("ended", "b").expect("merge into nothing");
        assert_eq!(created_target_ids("b"), ids(&["picked"]));
        assert!(!get_created_targets_path("ended").exists());

        ended();
        write_created_targets_in("b", endpoint, None, &ids(&["own"])).expect("own");
        merge_created_targets("ended", "b").expect("merge");
        assert_eq!(created_target_ids("b"), ids(&["own", "picked"]));
        assert_eq!(
            created_target_chrome_tabs_in("b", endpoint, None),
            tabs(&[("picked", 12)])
        );

        ended();
        let legacy = serde_json::json!({
            "endpoint_sha256": endpoint_sha256(endpoint),
            "target_ids": ["named", "picked"],
        });
        fs::write(get_adopted_targets_path("c"), legacy.to_string()).expect("legacy");
        merge_created_targets("ended", "c").expect("merge into nothing");
        assert!(!get_created_targets_path("c").exists());
        assert!(!get_created_targets_path("ended").exists());
    }

    /// #937: the targets a session takes over are marked inherited, whether
    /// they join its record or become it, and the mark survives a rewrite
    /// only for targets the record still holds.
    #[test]
    fn taken_over_targets_are_marked_inherited() {
        let (_guard, _dir) = socket_dir_for_test();
        let profile = Some("profile-a");
        let endpoint = "ws://relay/first";
        write_created_targets_in("ended", endpoint, profile, &ids(&["t1"])).expect("ended");
        merge_created_targets("ended", "first").expect("merge into nothing");
        let inherited = |s: &str| match read_created_target_registry(s) {
            Some(r) => r.inherited_target_ids.into_iter().collect::<HashSet<_>>(),
            None => HashSet::new(),
        };
        assert_eq!(inherited("first"), ids(&["t1"]));

        write_created_targets_in("ended2", endpoint, profile, &ids(&["t2", "t3"])).expect("ended2");
        write_created_targets_in("mine", endpoint, profile, &ids(&["t9"])).expect("mine");
        merge_created_targets("ended2", "mine").expect("merge");
        assert_eq!(created_target_ids("mine"), ids(&["t2", "t3", "t9"]));
        assert_eq!(inherited("mine"), ids(&["t2", "t3"]));

        // A rewrite keeps the mark for targets still held, and only those.
        write_created_targets_in("mine", endpoint, profile, &ids(&["t3", "t9", "t10"]))
            .expect("rewrite");
        assert_eq!(inherited("mine"), ids(&["t3"]));
        // A session's own record never written by a merge has none.
        write_created_targets_in("own", endpoint, profile, &ids(&["t4"])).expect("own");
        let raw = fs::read_to_string(get_created_targets_path("own")).unwrap();
        assert!(!raw.contains("inherited_target_ids"), "{raw}");
    }

    #[test]
    fn unreadable_claims_of_other_sessions_grant_nothing_and_keep_the_record() {
        let (_guard, dir) = socket_dir_for_test();
        let profile = Some("profile-a");
        write_created_targets_in("mine", "ws://relay/first", profile, &ids(&["t1", "t2"]))
            .expect("my record");
        let before = fs::read_to_string(get_created_targets_path("mine")).unwrap();

        // Another session's record is corrupt.
        fs::write(dir.path().join("corrupt.created-targets.json"), "{not json").unwrap();
        let error = read_created_targets_in("mine", "ws://relay/second", profile)
            .expect_err("a corrupt claim is unknown, not empty");
        assert!(error.contains("corrupt"), "{error}");
        assert_eq!(
            fs::read_to_string(get_created_targets_path("mine")).unwrap(),
            before,
            "an unknown result must not rewrite the record"
        );
        fs::remove_file(dir.path().join("corrupt.created-targets.json")).unwrap();

        // Another session's record cannot be read (a directory in its place).
        fs::create_dir(dir.path().join("unreadable.created-targets.json")).unwrap();
        assert!(read_created_targets_in("mine", "ws://relay/second", profile).is_err());
        assert_eq!(
            fs::read_to_string(get_created_targets_path("mine")).unwrap(),
            before
        );
        fs::remove_dir(dir.path().join("unreadable.created-targets.json")).unwrap();

        // With every claim readable again, re-association works.
        assert_eq!(
            read_created_targets_in("mine", "ws://relay/second", profile),
            Ok(ids(&["t1", "t2"]))
        );
    }

    #[test]
    fn the_claims_scan_fails_when_the_directory_cannot_be_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing");
        assert!(targets_claimed_by_other_sessions_in(&missing, "mine").is_err());
        // A file where the directory should be.
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        assert!(targets_claimed_by_other_sessions_in(&file, "mine").is_err());
        // An empty, readable directory really has no claims.
        assert_eq!(
            targets_claimed_by_other_sessions_in(dir.path(), "mine"),
            Ok(HashSet::new())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_re_key_grants_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let (_guard, dir) = socket_dir_for_test();
        let profile = Some("profile-a");
        write_created_targets_in("partial", "ws://relay/first", profile, &ids(&["t1", "t2"]))
            .expect("partial record");
        write_created_targets_in("all", "ws://relay/first", profile, &ids(&["t2"]))
            .expect("fully disputed record");
        write_created_targets_in("theirs", "ws://relay/first", profile, &ids(&["t2"]))
            .expect("their record");
        let partial_before = fs::read_to_string(get_created_targets_path("partial")).unwrap();
        let all_before = fs::read_to_string(get_created_targets_path("all")).unwrap();

        // A read-only socket dir: the record can be read but not rewritten
        // (temp file for a partial set, removal for an empty one).
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.path().join("probe");
        if fs::write(&probe, "").is_ok() {
            // Running as root: permissions are not enforced, nothing to test.
            let _ = fs::remove_file(probe);
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        // "partial" would re-associate to [t1]; "all" to nothing.
        let partial = read_created_targets_in("partial", "ws://relay/second", profile);
        let all = read_created_targets_in("all", "ws://relay/second", profile);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();

        assert!(partial.is_err(), "{partial:?}");
        assert!(all.is_err(), "{all:?}");
        assert_eq!(
            fs::read_to_string(get_created_targets_path("partial")).unwrap(),
            partial_before
        );
        assert_eq!(
            fs::read_to_string(get_created_targets_path("all")).unwrap(),
            all_before
        );
    }

    #[test]
    fn test_get_socket_dir_explicit_override() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "/custom/socket/path");
        _guard.remove("XDG_RUNTIME_DIR");

        assert_eq!(get_socket_dir(), PathBuf::from("/custom/socket/path"));
    }

    #[test]
    fn test_get_socket_dir_ignores_empty_socket_dir() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "");
        _guard.remove("XDG_RUNTIME_DIR");

        assert!(get_socket_dir().to_string_lossy().ends_with(".chrome-use"));
    }

    #[test]
    fn test_get_socket_dir_xdg_runtime() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.remove("AGENT_BROWSER_SOCKET_DIR");
        _guard.set("XDG_RUNTIME_DIR", "/run/user/1000");

        assert_eq!(get_socket_dir(), PathBuf::from("/run/user/1000/chrome-use"));
    }

    #[test]
    fn test_get_socket_dir_ignores_empty_xdg_runtime() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "");
        _guard.set("XDG_RUNTIME_DIR", "");

        assert!(get_socket_dir().to_string_lossy().ends_with(".chrome-use"));
    }

    #[test]
    fn test_get_socket_dir_home_fallback() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.remove("AGENT_BROWSER_SOCKET_DIR");
        _guard.remove("XDG_RUNTIME_DIR");

        let result = get_socket_dir();
        assert!(result.to_string_lossy().ends_with(".chrome-use"));
        assert!(
            result.to_string_lossy().contains("home") || result.to_string_lossy().contains("Users")
        );
    }

    // === Transient Error Detection Tests ===

    #[test]
    fn test_is_transient_error_eagain_macos() {
        assert!(is_transient_error(
            "Failed to read: Resource temporarily unavailable (os error 35)"
        ));
    }

    #[test]
    fn test_is_transient_error_eagain_linux() {
        assert!(is_transient_error(
            "Failed to read: Resource temporarily unavailable (os error 11)"
        ));
    }

    #[test]
    fn test_is_transient_error_would_block() {
        assert!(is_transient_error("operation WouldBlock"));
    }

    #[test]
    fn test_is_transient_error_resource_unavailable() {
        assert!(is_transient_error("Resource temporarily unavailable"));
    }

    #[test]
    fn test_is_transient_error_eof() {
        assert!(is_transient_error(
            "Invalid response: EOF while parsing a value at line 1 column 0"
        ));
    }

    #[test]
    fn test_is_transient_error_empty_json() {
        assert!(is_transient_error(
            "Invalid response: expected value at line 1 column 0"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_reset() {
        assert!(is_transient_error("Connection reset by peer"));
    }

    #[test]
    fn test_is_transient_error_broken_pipe() {
        assert!(is_transient_error("Broken pipe"));
    }

    #[test]
    fn test_is_transient_error_connection_reset_macos() {
        assert!(is_transient_error(
            "Failed to send: Connection reset by peer (os error 54)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_reset_linux() {
        assert!(is_transient_error(
            "Failed to send: Connection reset by peer (os error 104)"
        ));
    }

    #[test]
    fn test_is_transient_error_socket_not_found() {
        assert!(is_transient_error(
            "Failed to connect: No such file or directory (os error 2)"
        ));
        assert!(super::is_missing_endpoint_error(
            "Failed to connect: No such file or directory (os error 2)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_refused_macos() {
        assert!(is_transient_error(
            "Failed to connect: Connection refused (os error 61)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_refused_linux() {
        assert!(is_transient_error(
            "Failed to connect: Connection refused (os error 111)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_refused_windows() {
        assert!(is_transient_error(
            "Failed to connect: No connection could be made because the target machine actively refused it. (os error 10061)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_reset_windows() {
        assert!(is_transient_error(
            "Failed to send: An existing connection was forcibly closed by the remote host. (os error 10054)"
        ));
    }

    #[test]
    fn test_is_transient_error_non_transient() {
        // These should NOT be considered transient
        assert!(!is_transient_error("Unknown command: foo"));
        assert!(!is_transient_error("Invalid JSON syntax"));
        assert!(!is_transient_error("Permission denied"));
        assert!(!is_transient_error("Daemon not found"));
        assert!(!is_transient_error(
            "daemon disconnected unexpectedly for session 'test'. The unreachable daemon was stopped and its stale state was cleared. Rerun the command to start a fresh daemon."
        ));
    }

    /// Exact values, so a change to the derivation is a deliberate act rather
    /// than a surprise. They moved with the range in #327 — the old ones sat in
    /// 49152-65534, the Windows ephemeral range.
    #[test]
    #[cfg(windows)]
    fn test_get_port_for_session() {
        assert_eq!(get_port_for_session("default"), 28905);
        assert_eq!(get_port_for_session("my-session"), 21243);
        assert_eq!(get_port_for_session("work"), 24441);
        assert_eq!(get_port_for_session(""), 21000);
    }

    // === Daemon Version Mismatch Detection Tests ===

    #[test]
    fn test_daemon_version_matches_same_version() {
        let dir = std::env::temp_dir().join("ab-test-version-match");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, env!("CARGO_PKG_VERSION"));

        assert!(daemon_version_matches("test-session"));

        let _ = fs::remove_file(&version_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_version_matches_different_version() {
        let dir = std::env::temp_dir().join("ab-test-version-mismatch");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, "0.0.0-old");

        assert!(!daemon_version_matches("test-session"));

        let _ = fs::remove_file(&version_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_version_matches_no_file() {
        let dir = std::env::temp_dir().join("ab-test-version-nofile");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        // No version file: treated as mismatch so stale pre-version-tracking
        // daemons (including Node.js era) are always restarted.
        assert!(!daemon_version_matches("test-session"));

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_restart_all_daemons_empty_dir() {
        let dir = std::env::temp_dir().join("ab-test-restart-empty");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        // No daemons registered → nothing to stop, and it must not blow up.
        assert!(restart_all_daemons().is_empty());

        let _ = fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_restart_all_daemons_kills_live_session() {
        let dir = std::env::temp_dir().join("ab-test-restart-live");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        // Spawn a real, killable child and register it as a session daemon.
        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let _ = fs::write(dir.join("rktest.pid"), pid.to_string());
        let _ = fs::write(get_socket_path("rktest"), b"");

        let stopped = restart_all_daemons();
        assert!(
            stopped.contains(&"rktest".to_string()),
            "stopped: {:?}",
            stopped
        );

        // Reap the killed child first — until the parent waits, it lingers as a
        // zombie that still answers `kill(pid, 0)`, so is_pid_alive would lie.
        let _ = child.wait();
        assert!(!is_pid_alive(pid));

        // Sidecars are cleaned up.
        assert!(!dir.join("rktest.pid").exists());
        assert!(!get_socket_path("rktest").exists());

        let _ = fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_missing_socket_reclaims_live_registered_daemon() {
        let dir = std::env::temp_dir().join(format!(
            "ab-test-missing-socket-reclaim-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let session = "missing-socket";
        let _ = fs::write(get_pid_path(session), pid.to_string());
        let _ = fs::write(get_version_path(session), env!("CARGO_PKG_VERSION"));

        assert!(!get_socket_path(session).exists());
        assert!(!wait_for_registered_daemon_or_reclaim(
            session,
            Duration::ZERO
        ));

        let _ = child.wait();
        assert!(!is_pid_alive(pid));
        assert!(!get_pid_path(session).exists());
        assert!(!get_version_path(session).exists());

        let _ = fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_session_lifecycle_lock_serializes_same_session() {
        let dir = std::env::temp_dir().join(format!(
            "ab-test-session-lifecycle-lock-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let first = lock_session_lifecycle("serialized").expect("acquire first lock");
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = thread::spawn(move || {
            let _second =
                lock_session_lifecycle("serialized").expect("acquire second lock after release");
            tx.send(()).expect("report second lock acquisition");
        });

        assert!(
            rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "second process path must wait while the first lock is held"
        );
        drop(first);
        rx.recv_timeout(Duration::from_secs(2))
            .expect("second lock should acquire after release");
        waiter.join().expect("lock waiter thread");

        let _ = fs::remove_file(dir.join("serialized.lifecycle.lock"));
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_cleanup_stale_files_removes_version() {
        let dir = std::env::temp_dir().join("ab-test-cleanup-version");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, "0.1.0");
        assert!(version_path.exists());

        cleanup_stale_files("test-session");
        assert!(!version_path.exists());

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_cleanup_stale_files_removes_profile() {
        let dir = std::env::temp_dir().join("ab-test-cleanup-profile");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let profile_path = dir.join("test-session.profile");
        let _ = fs::write(&profile_path, "ws://127.0.0.1:41337/profile-1");
        assert!(profile_path.exists());

        cleanup_stale_files("test-session");
        assert!(!profile_path.exists());

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_session_unresponsive_error_classification_is_narrow() {
        assert!(is_session_unresponsive_error(
            "session unresponsive: no response within 45s — the browser connection is likely stale"
        ));
        assert!(!is_session_unresponsive_error(
            "CDP command timed out: Runtime.evaluate"
        ));
        assert!(!is_session_unresponsive_error(
            "Failed to read: connection reset by peer"
        ));
    }

    /// The 103-byte cap is usually spent by the directory, not by a name the
    /// user chose — `doctor` generates its own. The message has to show both
    /// halves, or it sends people to rename something that is not the problem.
    #[cfg(unix)]
    #[test]
    fn a_too_long_socket_path_reports_where_the_bytes_went() {
        let dir = PathBuf::from(format!("/{}", "d".repeat(120)));
        let err = socket_path_length_error(&dir, "s").expect("120-byte dir cannot fit");
        assert!(err.contains("the unix limit is 103"), "{err}");
        assert!(
            err.contains(&dir.display().to_string()),
            "must name the dir: {err}"
        );
        assert!(err.contains("AGENT_BROWSER_SOCKET_DIR"), "{err}");

        // A short directory leaves room; nothing to report.
        assert_eq!(
            socket_path_length_error(&PathBuf::from("/tmp/cu"), "s"),
            None
        );
        // …and the name can still be what overflows it.
        assert!(socket_path_length_error(&PathBuf::from("/tmp/cu"), &"x".repeat(120)).is_some());
    }

    #[test]
    fn a_stuck_session_moves_to_one_successor_name() {
        assert_eq!(successor_session("qa"), "qa-2");
        assert_eq!(successor_session("qa-2"), "qa-3");
        assert_eq!(successor_session("pr-search"), "pr-search-2");
    }

    // --- #472: bound to the profile, not to the relay host's address ---

    const OLD: &str = "ws://127.0.0.1:50001/old-guid";
    const NEW: &str = "ws://127.0.0.1:50002/new-guid";

    fn p(id: &str) -> Result<Option<String>, String> {
        Ok(Some(id.to_string()))
    }

    fn refused(d: BindingDecision) -> String {
        match d {
            BindingDecision::Refuse(msg) => msg,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn same_profile_on_a_new_endpoint_is_a_rebind_not_a_switch() {
        let d = decide_binding("s", p(OLD), p("p1"), NEW, || p("p1"));
        assert_eq!(
            d,
            BindingDecision::Bind {
                endpoint: NEW.into(),
                profile: Some("p1".into())
            }
        );
    }

    #[test]
    fn another_profile_is_still_a_switch_and_refused() {
        let msg = refused(decide_binding("s", p(OLD), p("p1"), NEW, || p("p2")));
        assert!(msg.contains("Cannot switch"), "{msg}");
        assert!(msg.contains("p1") && msg.contains("p2"), "{msg}");
        // Not a relay profile at all (a raw CDP endpoint): refused too.
        refused(decide_binding("s", p(OLD), p("p1"), "9222", || Ok(None)));
    }

    #[test]
    fn a_pin_constrains_even_without_an_endpoint_record() {
        // The endpoint record is gone (a recovery, a crashed daemon) but the
        // pin says p1: a request for p2 is a switch, p1 is a bind.
        let msg = refused(decide_binding("s", Ok(None), p("p1"), NEW, || p("p2")));
        assert!(msg.contains("p1") && msg.contains("p2"), "{msg}");
        refused(decide_binding("s", Ok(None), p("p1"), NEW, || Ok(None)));
        assert_eq!(
            decide_binding("s", Ok(None), p("p1"), NEW, || p("p1")),
            BindingDecision::Bind {
                endpoint: NEW.into(),
                profile: Some("p1".into())
            }
        );
    }

    #[test]
    fn an_unknown_owner_or_binding_refuses() {
        // The requested endpoint's owner is ambiguous: refuse, never rebind.
        let msg = refused(decide_binding("s", p(OLD), p("p1"), NEW, || {
            Err("two relay endpoint records name it".into())
        }));
        assert!(msg.contains("can't be determined"), "{msg}");
        // Not bound yet and the owner is ambiguous: not bound at all.
        let msg = refused(decide_binding("s", Ok(None), Ok(None), NEW, || {
            Err("duplicate".into())
        }));
        assert!(msg.contains("Cannot bind"), "{msg}");
        // Either record unknown: refuse, even for the same endpoint.
        for (bound, pin) in [
            (Err("unreadable endpoint".to_string()), p("p1")),
            (p(OLD), Err("unreadable pin".to_string())),
        ] {
            let msg = refused(decide_binding("s", bound, pin, OLD, || {
                panic!("must not look the endpoint up")
            }));
            assert!(msg.contains("unreadable"), "{msg}");
        }
        // A session bound before profile identity existed keeps the old rule.
        let msg = refused(decide_binding("s", p(OLD), Ok(None), NEW, || p("p1")));
        assert!(
            msg.contains("is already bound to profile/endpoint"),
            "{msg}"
        );
    }

    #[test]
    fn the_same_endpoint_needs_no_lookup() {
        let d = decide_binding("s", p(OLD), p("p1"), &format!("{OLD}/"), || {
            panic!("must not look the endpoint up")
        });
        assert_eq!(d, BindingDecision::Keep);
        let d = decide_binding("s", Err("x".into()), Err("y".into()), "  ", || {
            panic!("must not look the endpoint up")
        });
        assert_eq!(d, BindingDecision::Keep);
    }

    #[test]
    fn a_relay_profile_record_is_read_strictly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.relay-profile");
        assert_eq!(read_relay_profile_file(&path, "s").unwrap(), None);
        fs::write(&path, "p1\n").unwrap();
        assert_eq!(
            read_relay_profile_file(&path, "s").unwrap(),
            Some("p1".to_string())
        );
        fs::write(&path, "  \n").unwrap();
        assert!(read_relay_profile_file(&path, "s").is_err());
        // A directory in its place can't be read as a record.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(read_relay_profile_file(&path, "s").is_err());
    }

    /// A tempdir holding a session's two binding records.
    struct Records {
        _dir: tempfile::TempDir,
        endpoint: PathBuf,
        pin: PathBuf,
    }

    impl Records {
        fn new(endpoint: Option<&str>, pin: Option<&str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let r = Records {
                endpoint: dir.path().join("s.profile"),
                pin: dir.path().join("s.relay-profile"),
                _dir: dir,
            };
            if let Some(e) = endpoint {
                fs::write(&r.endpoint, e).unwrap();
            }
            if let Some(p) = pin {
                fs::write(&r.pin, p).unwrap();
            }
            r
        }
        fn read(&self) -> (Option<String>, Option<String>) {
            (
                fs::read_to_string(&self.endpoint).ok(),
                fs::read_to_string(&self.pin).ok(),
            )
        }
        /// Put a non-empty directory where `path` is, so writing or removing
        /// it fails.
        fn block(path: &std::path::Path) {
            let _ = fs::remove_file(path);
            fs::create_dir(path).unwrap();
            fs::write(path.join("x"), "x").unwrap();
        }
    }

    fn some(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    #[test]
    fn a_running_session_with_a_pin_is_constrained_whatever_its_endpoint_record() {
        // Endpoint record missing, empty or unreadable; pin says p1. A request
        // for p2 is refused and nothing is written.
        for setup in ["missing", "empty", "unreadable"] {
            let r = Records::new(None, Some("p1"));
            match setup {
                "empty" => fs::write(&r.endpoint, "").unwrap(),
                "unreadable" => Records::block(&r.endpoint),
                _ => {}
            }
            let before = r.read();
            let err = reconcile_running_binding("s", &r.endpoint, &r.pin, Some(NEW), |_| p("p2"))
                .unwrap_err();
            assert!(!err.is_empty(), "{setup}");
            assert_eq!(r.read(), before, "{setup}: nothing may be overwritten");
        }
        // Missing endpoint record, same profile: bound on the new endpoint.
        let r = Records::new(None, Some("p1"));
        reconcile_running_binding("s", &r.endpoint, &r.pin, Some(NEW), |_| p("p1")).unwrap();
        assert_eq!(r.read(), (some(NEW), some("p1")));
    }

    #[test]
    fn a_running_session_with_an_unknown_pin_refuses_and_keeps_it() {
        for setup in ["empty", "unreadable"] {
            let r = Records::new(Some(OLD), None);
            match setup {
                "empty" => fs::write(&r.pin, " ").unwrap(),
                _ => Records::block(&r.pin),
            }
            for req in [OLD, NEW] {
                let err =
                    reconcile_running_binding("s", &r.endpoint, &r.pin, Some(req), |_| p("p1"))
                        .unwrap_err();
                assert!(
                    err.contains("unknown") || err.contains("cannot be read"),
                    "{err}"
                );
            }
            assert_eq!(fs::read_to_string(&r.endpoint).unwrap(), OLD);
        }
        // Nothing requested: nothing checked, nothing written.
        let r = Records::new(Some(OLD), Some("p1"));
        reconcile_running_binding("s", &r.endpoint, &r.pin, None, |_| panic!("no lookup")).unwrap();
        assert_eq!(r.read(), (some(OLD), some("p1")));
    }

    /// Make a directory read-only for the test (and writable again after).
    /// `None` when running as root, where permissions are not enforced.
    #[cfg(unix)]
    fn read_only(dir: &std::path::Path) -> Option<impl Drop> {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return None;
        }
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        Some(Restore(dir.to_path_buf()))
    }

    #[cfg(unix)]
    #[test]
    fn a_running_rebind_that_cannot_be_recorded_fails_and_keeps_the_old_binding() {
        // The real ensure branch: same profile on a new endpoint, but the
        // socket dir can't be written. The command fails; the pair is intact.
        let r = Records::new(Some(OLD), Some("p1"));
        let Some(_guard) = read_only(r.endpoint.parent().unwrap()) else {
            return;
        };
        let err = reconcile_running_binding("s", &r.endpoint, &r.pin, Some(NEW), |_| p("p1"))
            .unwrap_err();
        assert!(
            err.contains("Could not record session 's' binding"),
            "{err}"
        );
        assert!(err.contains("previous binding is unchanged"), "{err}");
        assert_eq!(r.read(), (some(OLD), some("p1")));
    }

    #[cfg(unix)]
    #[test]
    fn a_binding_commit_is_all_or_nothing() {
        // The pin write fails (its directory is gone): the endpoint, which
        // would have been written next, is not touched.
        let r = Records::new(Some(OLD), None);
        let missing = r.pin.with_file_name("missing").join("s.relay-profile");
        let err = commit_binding_at(&r.endpoint, &missing, Some(NEW), Some("p1")).unwrap_err();
        assert!(
            err.contains("profile pin") && err.contains("cannot be written"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&r.endpoint).unwrap(), OLD);
        // Clearing the pin fails (read-only dir): the endpoint, kept in
        // another dir here, is not replaced either.
        let pins = tempfile::tempdir().unwrap();
        let pin = pins.path().join("s.relay-profile");
        fs::write(&pin, "p1").unwrap();
        let r = Records::new(Some(OLD), None);
        if let Some(_guard) = read_only(pins.path()) {
            let err = commit_binding_at(&r.endpoint, &pin, Some(NEW), None).unwrap_err();
            assert!(err.contains("cannot be written"), "{err}");
            assert_eq!(fs::read_to_string(&r.endpoint).unwrap(), OLD);
            assert_eq!(fs::read_to_string(&pin).unwrap(), "p1");
        }
        // Rebind: the endpoint write fails after the pin changed; the old pin
        // is restored.
        let r = Records::new(Some(OLD), Some("p1"));
        Records::block(&r.endpoint);
        let err = commit_binding_at(&r.endpoint, &r.pin, Some(NEW), Some("p2")).unwrap_err();
        assert!(err.contains("previous binding is unchanged"), "{err}");
        assert_eq!(fs::read_to_string(&r.pin).unwrap(), "p1");
        // Clear (pin-only binding after a recovery) where the old pin did not
        // exist: the new pin is removed again.
        let r = Records::new(None, None);
        Records::block(&r.endpoint);
        commit_binding_at(&r.endpoint, &r.pin, Some(NEW), Some("p1")).unwrap_err();
        assert!(!r.pin.exists());
        // And the happy paths, including a pin-only record and a full clear.
        let r = Records::new(Some(OLD), Some("p1"));
        commit_binding_at(&r.endpoint, &r.pin, None, Some("p1")).unwrap();
        assert_eq!(r.read(), (None, some("p1")));
        commit_binding_at(&r.endpoint, &r.pin, Some(NEW), None).unwrap();
        assert_eq!(r.read(), (some(NEW), None));
        commit_binding_at(&r.endpoint, &r.pin, None, None).unwrap();
        assert_eq!(r.read(), (None, None));
    }

    #[test]
    fn a_new_daemon_inherits_the_pin_of_a_failed_recovery() {
        // Pin-only record left behind: nothing requested keeps it for the
        // daemon; another profile is refused; the same profile binds.
        let r = Records::new(None, Some("p1"));
        assert_eq!(
            spawn_binding("s", &r.pin, None, |_| panic!("no lookup")).unwrap(),
            (None, some("p1"))
        );
        let err = spawn_binding("s", &r.pin, Some(NEW), |_| p("p2")).unwrap_err();
        assert!(err.contains("Cannot switch"), "{err}");
        assert_eq!(
            spawn_binding("s", &r.pin, Some(NEW), |_| p("p1")).unwrap(),
            (some(NEW), some("p1"))
        );
        // An unknown pin refuses before anything starts.
        fs::write(&r.pin, "").unwrap();
        assert!(spawn_binding("s", &r.pin, None, |_| p("p1")).is_err());
        // No pin: a first bind, with the owner looked up strictly.
        let r = Records::new(None, None);
        assert_eq!(
            spawn_binding("s", &r.pin, Some(NEW), |_| p("p2")).unwrap(),
            (some(NEW), some("p2"))
        );
        assert!(spawn_binding("s", &r.pin, Some(NEW), |_| Err("dup".into())).is_err());
        // A launch-mode profile path is recorded with no pin.
        assert_eq!(
            spawn_binding("s", &r.pin, Some("/tmp/prof"), |_| Ok(None)).unwrap(),
            (some("/tmp/prof"), None)
        );
    }

    /// A real process standing in for a session's daemon: an orphaned
    /// `sleep` (so init reaps it once killed), registered in `dir` the way a
    /// daemon registers itself, with the session's binding records next to it.
    #[cfg(unix)]
    fn fake_daemon(dir: &std::path::Path, session: &str) -> u32 {
        let out = Command::new("sh")
            .args(["-c", "sleep 60 >/dev/null 2>&1 & echo $!"])
            .output()
            .expect("spawn sleep");
        let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        fs::write(dir.join(format!("{session}.pid")), pid.to_string()).unwrap();
        fs::write(dir.join(format!("{session}.sock")), "").unwrap();
        fs::write(dir.join(format!("{session}.version")), "x").unwrap();
        fs::write(dir.join(format!("{session}.profile")), OLD).unwrap();
        fs::write(dir.join(format!("{session}.relay-profile")), "p1").unwrap();
        fs::write(
            dir.join(format!("{session}.browser-profile")),
            r#"{"id":"p1"}"#,
        )
        .unwrap();
        pid
    }

    #[cfg(unix)]
    fn gone(pid: u32) -> bool {
        for _ in 0..50 {
            if unsafe { libc::kill(pid as i32, 0) } != 0 {
                return true;
            }
            thread::sleep(Duration::from_millis(100));
        }
        false
    }

    #[cfg(unix)]
    fn binding_snapshot(
        dir: &std::path::Path,
        session: &str,
    ) -> Vec<(String, Vec<u8>, std::time::SystemTime)> {
        ["profile", "relay-profile", "browser-profile"]
            .iter()
            .map(|ext| {
                let path = dir.join(format!("{session}.{ext}"));
                let meta = fs::metadata(&path).expect("binding record must still exist");
                (
                    ext.to_string(),
                    fs::read(&path).unwrap(),
                    meta.modified().unwrap(),
                )
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_recovery_stop_kills_the_daemon_and_leaves_the_binding_untouched() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        let session = "rec-a";
        let pid = fake_daemon(dir.path(), session);
        let before = binding_snapshot(dir.path(), session);

        stop_daemon_for_recovery(session).unwrap();

        assert!(gone(pid), "the daemon process must be stopped");
        for ext in ["pid", "version"] {
            assert!(
                !dir.path().join(format!("{session}.{ext}")).exists(),
                "{ext} is runtime state and goes"
            );
        }
        // Not deleted and rewritten: the very same bytes and mtimes.
        assert_eq!(binding_snapshot(dir.path(), session), before);
        assert_eq!(session_relay_profile(session).unwrap(), some("p1"));
    }

    #[cfg(unix)]
    #[test]
    fn a_recovery_stop_keeps_the_pin_even_where_a_rewrite_would_fail() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        let session = "rec-b";
        let pid = fake_daemon(dir.path(), session);
        // A directory occupies both staging paths: any delete-then-rewrite of
        // the binding would fail here and lose it.
        for ext in ["profile", "relay-profile"] {
            let staging = staging_path(&dir.path().join(format!("{session}.{ext}")));
            fs::create_dir(&staging).unwrap();
            fs::write(staging.join("x"), "x").unwrap();
            assert!(put_or_remove(
                &staging.with_file_name(format!("{session}.{ext}")),
                Some(&b"y"[..])
            )
            .is_err());
        }
        let before = binding_snapshot(dir.path(), session);

        stop_daemon_for_recovery(session).unwrap();

        assert!(gone(pid));
        assert_eq!(binding_snapshot(dir.path(), session), before);
        assert_eq!(session_relay_profile(session).unwrap(), some("p1"));
    }

    #[cfg(unix)]
    #[test]
    fn only_an_explicit_stop_clears_the_pin() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        let session = "rec-c";
        let pid = fake_daemon(dir.path(), session);
        kill_stale_daemon(session);
        assert!(gone(pid));
        for ext in ["profile", "relay-profile", "browser-profile"] {
            assert!(
                !dir.path().join(format!("{session}.{ext}")).exists(),
                "{ext}"
            );
        }
        assert_eq!(session_relay_profile(session).unwrap(), None);
    }

    /// The TOCTOU the binding gate closes: the exiting daemon has seen itself
    /// registered and is paused right there when a recovery deregisters and
    /// stops it. When the daemon's exit carries on, it must not clear the pin.
    #[cfg(unix)]
    #[test]
    fn an_exiting_daemon_paused_after_seeing_itself_registered_keeps_the_pin_through_a_recovery() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        let session = "race-a";
        let pid = fake_daemon(dir.path(), session);
        let before = binding_snapshot(dir.path(), session);

        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
        let s = session.to_string();
        let daemon_exit = thread::spawn(move || {
            clear_binding_at_exit_with(&s, pid, || {
                paused_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            })
        });
        // The daemon has read its registration (it is registered) and paused.
        paused_rx.recv().unwrap();
        stop_daemon_for_recovery(session).unwrap();
        assert!(gone(pid), "recovery stopped the daemon process");
        assert!(!dir.path().join(format!("{session}.pid")).exists());
        // The daemon's exit continues past its stale observation.
        resume_tx.send(()).unwrap();
        assert!(
            !daemon_exit.join().unwrap(),
            "a deregistered daemon must not clear the binding"
        );
        assert_eq!(binding_snapshot(dir.path(), session), before);
        assert_eq!(session_relay_profile(session).unwrap(), some("p1"));
    }

    /// The other interleaving: the daemon carries on while a recovery holds
    /// the gate (before it has deregistered anything). The daemon never waits
    /// on the gate and clears nothing; with the gate free and still
    /// registered, a normal exit does clear.
    #[cfg(unix)]
    #[test]
    fn an_exiting_daemon_never_waits_on_a_held_gate_and_clears_nothing() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        let session = "race-b";
        let pid = fake_daemon(dir.path(), session);
        let before = binding_snapshot(dir.path(), session);

        let gate = acquire_file_lock(&binding_gate_path(session), "test").unwrap();
        let s = session.to_string();
        let started = std::time::Instant::now();
        let cleared = thread::spawn(move || clear_binding_at_daemon_exit(&s, pid))
            .join()
            .unwrap();
        assert!(!cleared, "a held gate means: clear nothing");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the daemon must not block"
        );
        assert_eq!(binding_snapshot(dir.path(), session), before);
        drop(gate);

        // Gate free, still registered: this is an ordinary end of session.
        assert!(clear_binding_at_daemon_exit(session, pid));
        assert_eq!(session_relay_profile(session).unwrap(), None);
        stop_pid(pid, false);
        assert!(gone(pid));
    }

    /// A deregistration that fails is not a deregistration: the recovery
    /// refuses, the daemon is left running and the binding is unchanged.
    #[cfg(unix)]
    #[test]
    fn a_failed_deregistration_stops_nothing_and_keeps_the_binding() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        let session = "race-c";
        let pid = fake_daemon(dir.path(), session);
        fs::write(binding_gate_path(session), "").unwrap();
        let before = binding_snapshot(dir.path(), session);
        {
            let Some(_ro) = read_only(dir.path()) else {
                stop_pid(pid, false);
                return;
            };
            let err = stop_daemon_for_recovery(session).unwrap_err();
            assert!(err.contains("Cannot deregister"), "{err}");
            assert_eq!(
                unsafe { libc::kill(pid as i32, 0) },
                0,
                "daemon left running"
            );
            assert!(dir.path().join(format!("{session}.pid")).exists());
        }
        assert_eq!(binding_snapshot(dir.path(), session), before);
        stop_pid(pid, false);
        assert!(gone(pid));
    }

    #[test]
    fn only_a_positive_in_range_pid_may_be_signalled() {
        assert_eq!(parse_daemon_pid("4242\n"), Some(4242));
        for bad in ["", "  ", "garbage", "0", "-1", "12x", "4294967296"] {
            assert_eq!(parse_daemon_pid(bad), None, "{bad:?}");
        }
        #[cfg(unix)]
        {
            for overflow in ["2147483648", "4294967295"] {
                // Would wrap to a negative pid_t: a process group, or -1 = all.
                assert_eq!(parse_daemon_pid(overflow), None, "{overflow}");
            }
        }
    }

    /// A registration that is there but names no stoppable process: the
    /// recovery refuses, signals nothing and cleans nothing. (No process is
    /// involved; these values are never passed to `kill`.)
    #[cfg(unix)]
    #[test]
    fn a_registration_without_a_valid_pid_stops_and_cleans_nothing() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        for (i, bad) in ["", "garbage", "0", "-1", "2147483648", "4294967295"]
            .iter()
            .enumerate()
        {
            let session = format!("badpid-{i}");
            let d = dir.path();
            fs::write(d.join(format!("{session}.pid")), bad).unwrap();
            fs::write(d.join(format!("{session}.sock")), "").unwrap();
            fs::write(d.join(format!("{session}.version")), "x").unwrap();
            fs::write(d.join(format!("{session}.profile")), OLD).unwrap();
            fs::write(d.join(format!("{session}.relay-profile")), "p1").unwrap();
            fs::write(d.join(format!("{session}.browser-profile")), "{}").unwrap();
            let binding = binding_snapshot(d, &session);

            let err = stop_daemon_for_recovery(&session).unwrap_err();
            assert!(err.contains("holds no valid pid"), "{bad:?}: {err}");
            assert_eq!(
                fs::read_to_string(d.join(format!("{session}.pid"))).unwrap(),
                *bad,
                "{bad:?}: the registration is kept"
            );
            for ext in ["sock", "version"] {
                assert!(
                    d.join(format!("{session}.{ext}")).exists(),
                    "{bad:?}: runtime file {ext} is kept"
                );
            }
            assert_eq!(binding_snapshot(d, &session), binding, "{bad:?}");
        }
    }
    #[test]
    fn native_focus_receipt_survives_the_cli_response_boundary() {
        let wire = serde_json::json!({
            "success":true, "data":{"clicked":"#continue"},
            "nativeFocus":{"input":{"keyDownAdmitted":1,"keyUpAdmitted":1,"delivery":"unverified"},
                "restore":{"restore":{"restored":true}},"originalOperationReplayed":false}
        });
        let response: super::Response = serde_json::from_value(wire.clone()).unwrap();
        let emitted = serde_json::to_value(response).unwrap();
        assert_eq!(emitted["nativeFocus"], wire["nativeFocus"]);
        let legacy: super::Response =
            serde_json::from_value(serde_json::json!({"success":true,"data":null,"error":null}))
                .unwrap();
        assert!(serde_json::to_value(legacy)
            .unwrap()
            .get("nativeFocus")
            .is_none());
    }
}

#[cfg(all(
    test,
    windows,
    target_arch = "x86_64",
    feature = "windows-build-identity-prototype",
    feature = "windows-tcp-owner-prototype"
))]
mod private_focus_reply_tests {
    use super::*;
    use std::net::{Shutdown, TcpListener};

    fn source(bytes: &[u8]) -> (FocusReplySource, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        server.write_all(bytes).unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        let mut cmd = serde_json::json!({"action":"click", "allowFocusRecovery":true});
        let client_state =
            crate::native::focus_recovery::control::attach_offer(&mut cmd, true, [42; 32])
                .unwrap()
                .unwrap();
        (
            FocusReplySource {
                reader: BufReader::new(Connection::Tcp(client)),
                client: client_state,
            },
            server,
        )
    }

    fn reply(bytes: &[u8]) -> Result<Response, String> {
        let (mut source, _server) = source(bytes);
        let started = std::time::Instant::now();
        await_reply(
            &mut source,
            || started.elapsed(),
            "focus-reply-fixture",
            Duration::from_millis(500),
            Duration::from_secs(2),
            true,
        )
    }

    #[test]
    fn an_offered_root_disconnect_preserves_session_registration() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let root = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.path().to_str().unwrap());
        let registration = get_pid_path("focus-reply-fixture");
        fs::write(&registration, "fixture-not-a-pid").unwrap();
        let error = reply(b"").err().expect("EOF cannot be success");
        assert!(error.starts_with(OUTCOME_UNKNOWN), "{error}");
        assert_eq!(
            fs::read_to_string(registration).unwrap(),
            "fixture-not-a-pid",
            "private callback connection failure must not run stale-daemon cleanup"
        );
    }

    #[test]
    fn ordinary_legacy_json_and_nested_page_data_remain_opaque() {
        let response =
            reply(b"{\"success\":true,\"data\":{\"_chrome_use_focus_control\":{\"page\":true}}}")
                .unwrap();
        assert!(response.success);
        assert_eq!(
            response.data.unwrap()["_chrome_use_focus_control"]["page"],
            true
        );
    }
    #[test]
    fn a_truncated_final_result_cannot_invite_an_automatic_replay() {
        let error = reply(b"{").err().unwrap();
        assert!(error.starts_with(OUTCOME_UNKNOWN), "{error}");
    }

    #[test]
    fn malformed_and_unterminated_control_never_receive_authorization() {
        let wrong_nonce = serde_json::json!({"_chrome_use_focus_control":{
            "kind":"Request", "version":1, "nonce":"ab".repeat(32), "serial":1,
            "hint":{"local_port":12,"host_port":34,"generation":7}
        }})
        .to_string()
            + "\n";
        let error = reply(wrong_nonce.as_bytes()).err().unwrap();
        assert!(
            error.starts_with(OUTCOME_UNKNOWN) && error.contains("Protocol"),
            "{error}"
        );
        let complete_json_without_delimiter = serde_json::json!({"_chrome_use_focus_control":{
            "kind":"Request", "version":1, "nonce":"2a".repeat(32), "serial":1,
            "hint":{"local_port":12,"host_port":34,"generation":7}
        }})
        .to_string();
        let error = reply(complete_json_without_delimiter.as_bytes())
            .err()
            .unwrap();
        assert!(error.contains("incomplete private focus frame"), "{error}");
    }

    #[test]
    fn canonical_control_is_bounded_before_any_authorizer_runs() {
        let bytes = format!(
            "{{\"_chrome_use_focus_control\":{{{}\"kind\":\"Request\"}}}}\n",
            " ".repeat(4096)
        );
        let error = reply(bytes.as_bytes()).err().unwrap();
        assert!(
            error.starts_with(OUTCOME_UNKNOWN) && error.contains("exceeds 4 KiB"),
            "{error}"
        );
    }
}

#[cfg(test)]
mod session_gc_tests {
    use super::*;

    fn write_file_with_mtime(path: &Path, body: &str, mtime: SystemTime) {
        let mut file = fs::File::create(path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        let times = fs::FileTimes::new().set_modified(mtime);
        file.set_times(times).unwrap();
    }

    #[test]
    fn session_gc_ttl_parses_default_zero_and_custom() {
        assert_eq!(session_gc_ttl_from(None), Some(DEFAULT_SESSION_GC_TTL));
        assert_eq!(session_gc_ttl_from(Some("")), Some(DEFAULT_SESSION_GC_TTL));
        assert_eq!(session_gc_ttl_from(Some("0")), None);
        assert_eq!(
            session_gc_ttl_from(Some("3600")),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(
            session_gc_ttl_from(Some("invalid")),
            Some(DEFAULT_SESSION_GC_TTL)
        );
    }

    #[test]
    fn gc_prunes_stale_ended_session_sidecars_and_keeps_global_files() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let old = now - Duration::from_secs(25 * 3600);
        let ttl = Duration::from_secs(24 * 3600);

        // Stale ended session (including dotted name and every #1018 suffix).
        for suffix in [
            ".lifecycle.lock",
            ".clients.lock",
            ".binding.lock",
            ".last-commands.json",
            ".origin.json",
            ".daemon-version",
            ".activity",
            ".ended",
            ".stream-token",
            ".stream-token.tmp.99999999",
            ".relay-profile",
            ".reaped",
            ".browser-profile",
            ".group",
            ".moved-to",
            ".log",
            ".last-commands.json.99999999.tmp",
        ] {
            write_file_with_mtime(&dir.path().join(format!("job.1{suffix}")), "stale", old);
        }

        // Global files and directories in ~/.chrome-use must NEVER be deleted.
        for global in [
            "config.json",
            "site-usage.json",
            "relay-profile-dirs.json",
            "auto-upgrade-last.json",
            "relay-recovery.lock",
            "nm-host.log",
            "connect-mode.log",
            "gui-setup.log",
            "friction.jsonl",
            "timing.jsonl",
            "dashboard.pid",
            "unrelated.log",
        ] {
            write_file_with_mtime(&dir.path().join(global), "keep", old);
        }
        let groups_dir = dir.path().join("groups");
        fs::create_dir(&groups_dir).unwrap();
        write_file_with_mtime(&groups_dir.join("abc123.json"), "keep", old);

        let report = gc_stale_sessions_in(dir.path(), now, ttl, None);
        assert_eq!(report.sessions_pruned, 1);
        assert_eq!(report.files_removed, if cfg!(unix) { 14 } else { 11 });

        assert!(!dir.path().join("job.1.ended").exists());
        #[cfg(unix)]
        assert!(!dir.path().join("job.1.lifecycle.lock").exists());
        assert!(!dir.path().join("job.1.stream-token").exists());
        assert!(!dir.path().join("job.1.log").exists());
        assert!(!dir
            .path()
            .join("job.1.last-commands.json.99999999.tmp")
            .exists());

        for global in [
            "config.json",
            "site-usage.json",
            "relay-profile-dirs.json",
            "auto-upgrade-last.json",
            "relay-recovery.lock",
            "nm-host.log",
            "connect-mode.log",
            "gui-setup.log",
            "friction.jsonl",
            "timing.jsonl",
            "dashboard.pid",
            "unrelated.log",
        ] {
            assert!(
                dir.path().join(global).exists(),
                "global file {global} must not be deleted"
            );
        }
        assert!(groups_dir.join("abc123.json").exists());
    }

    #[test]
    fn gc_protects_live_pid_ownership_recent_excluded_and_locked_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let old = now - Duration::from_secs(48 * 3600);
        let recent = now - Duration::from_secs(60);
        let ttl = Duration::from_secs(24 * 3600);

        // 1. Live daemon PID (current process is alive) — must keep even if old.
        write_file_with_mtime(
            &dir.path().join("live-sess.pid"),
            &std::process::id().to_string(),
            old,
        );
        write_file_with_mtime(&dir.path().join("live-sess.origin.json"), "{}", old);

        // 2. Dead daemon with persisted tab ownership — must keep.
        write_file_with_mtime(
            &dir.path().join("owned-sess.created-targets.json"),
            "{}",
            old,
        );
        write_file_with_mtime(&dir.path().join("owned-sess.origin.json"), "{}", old);
        write_file_with_mtime(&dir.path().join("owned-sess.activity"), "1", old);

        // 3. Human handoff active — must keep.
        write_file_with_mtime(&dir.path().join("handoff-sess.owner"), "user", old);
        write_file_with_mtime(&dir.path().join("handoff-sess.ended"), "ended", old);

        // 4. Recent sidecar within TTL — must keep whole session.
        write_file_with_mtime(&dir.path().join("recent-sess.origin.json"), "{}", old);
        write_file_with_mtime(&dir.path().join("recent-sess.ended"), "ended", recent);

        // 5. Excluded session — must keep.
        write_file_with_mtime(&dir.path().join("self-sess.ended"), "ended", old);

        // 6. Active client holding shared lock on .clients.lock — must keep.
        let lock_path = dir.path().join("busy-sess.clients.lock");
        write_file_with_mtime(&lock_path, "", old);
        write_file_with_mtime(&dir.path().join("busy-sess.ended"), "ended", old);
        let held = fs::OpenOptions::new().write(true).open(&lock_path).unwrap();
        held.lock_shared().unwrap();
        let _held_guard = FileLockGuard { file: held };

        // 7. Truly stale ended session — must be pruned.
        write_file_with_mtime(&dir.path().join("stale-sess.ended"), "ended", old);
        write_file_with_mtime(&dir.path().join("stale-sess.daemon-version"), "1.7.9", old);

        let report = gc_stale_sessions_in(dir.path(), now, ttl, Some("self-sess"));
        drop(_held_guard);

        assert_eq!(report.sessions_pruned, 1);
        assert_eq!(report.files_removed, 2);
        assert!(!dir.path().join("stale-sess.ended").exists());
        assert!(!dir.path().join("stale-sess.daemon-version").exists());

        assert!(dir.path().join("live-sess.origin.json").exists());
        assert!(dir.path().join("owned-sess.origin.json").exists());
        assert!(dir.path().join("handoff-sess.ended").exists());
        assert!(dir.path().join("recent-sess.origin.json").exists());
        assert!(dir.path().join("self-sess.ended").exists());
        assert!(dir.path().join("busy-sess.ended").exists());
    }

    /// Idle timeout closes a launched browser and leaves these. Dropping them
    /// would send the session's next command to the user's Chrome.
    #[test]
    fn gc_keeps_an_unclosed_launched_session_and_what_the_user_chose() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let old = now - Duration::from_secs(48 * 3600);
        for name in [
            "own.launched",
            "own.reaped",
            "pinned.relay-profile",
            "pinned.activity",
            "named.title",
            "named.ended",
            "back.group",
            "back.reaped",
            "back.moved-to",
        ] {
            write_file_with_mtime(&dir.path().join(name), "x", old);
        }
        gc_stale_sessions_in(dir.path(), now, Duration::from_secs(24 * 3600), None);
        let exists = |name: &str| dir.path().join(name).exists();
        for kept in [
            "own.launched",
            "own.reaped",
            "pinned.relay-profile",
            "named.title",
            "back.group",
            "back.reaped",
            "back.moved-to",
        ] {
            assert!(exists(kept), "{kept}");
        }
        let month = now + Duration::from_secs(31 * 24 * 3600);
        gc_stale_sessions_in(dir.path(), month, Duration::from_secs(24 * 3600), None);
        assert!(!exists("back.group") && !exists("back.reaped"));
        assert!(exists("own.launched") && exists("own.reaped"));
        assert!(!exists("pinned.activity") && !exists("named.ended"));
    }

    #[test]
    fn maybe_gc_throttles_runs_via_stamp_file() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = SystemTime::now();
        let old = t0 - Duration::from_secs(48 * 3600);
        let ttl = Duration::from_secs(24 * 3600);
        let interval = Duration::from_secs(3600);

        write_file_with_mtime(&dir.path().join("s1.ended"), "ended", old);
        let first = maybe_gc_stale_sessions_in(dir.path(), t0, ttl, interval, None).unwrap();
        assert_eq!(first.sessions_pruned, 1);
        assert!(!dir.path().join("s1.ended").exists());

        // Within interval: skipped even if another stale file appears.
        write_file_with_mtime(&dir.path().join("s2.ended"), "ended", old);
        let skipped = maybe_gc_stale_sessions_in(
            dir.path(),
            t0 + Duration::from_secs(600),
            ttl,
            interval,
            None,
        );
        assert!(skipped.is_none());
        assert!(dir.path().join("s2.ended").exists());

        // Past interval: runs again and prunes s2.
        let second = maybe_gc_stale_sessions_in(
            dir.path(),
            t0 + Duration::from_secs(3601),
            ttl,
            interval,
            None,
        )
        .unwrap();
        assert_eq!(second.sessions_pruned, 1);
        assert!(!dir.path().join("s2.ended").exists());
    }

    #[test]
    fn rotate_log_if_oversized_rotates_regular_files_and_skips_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("test.log");
        fs::write(&log, "0123456789").unwrap();
        assert!(!rotate_log_if_oversized(&log, 20));
        assert!(log.exists());
        assert!(!dir.path().join("test.log.1").exists());

        assert!(rotate_log_if_oversized(&log, 10));
        assert!(!log.exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("test.log.1")).unwrap(),
            "0123456789"
        );

        // Overwriting an existing .1 succeeds across Unix and Windows.
        fs::write(&log, "abcdefghij").unwrap();
        assert!(rotate_log_if_oversized(&log, 10));
        assert_eq!(
            fs::read_to_string(dir.path().join("test.log.1")).unwrap(),
            "abcdefghij"
        );

        #[cfg(unix)]
        {
            let target = dir.path().join("target.txt");
            fs::write(&target, "0123456789").unwrap();
            let link = dir.path().join("sym.log");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(!rotate_log_if_oversized(&link, 5));
            assert!(target.exists());
            assert!(!dir.path().join("sym.log.1").exists());
        }
    }
}
