use serde_json::Value;
use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::signal;
use tokio::sync::{mpsc, Notify, RwLock};

use super::actions::DaemonState;
use super::cdp::client::CdpClient;
use super::local_auth::session_token_path;
use super::state;
use super::stream::StreamServer;

/// Idle recycling owns a launched browser process, but an external Chrome tab
/// is durable user-visible state and must survive the daemon connection.
///
/// A **handed-off** session is the same kind of durable state (issue #216).
/// `session handoff` exists for exactly the flow that got burned there — the
/// agent fills a form, a human types the secrets by hand — and reaping the
/// window they are typing into is the one thing that must never happen while
/// they are. Idle means "the agent stopped asking", which during a handoff is
/// the normal state, not an abandoned one.
fn should_close_browser_on_idle(is_external_connection: bool, handed_off: bool) -> bool {
    !is_external_connection && !handed_off
}

/// Marker a reaping daemon leaves for its successor.
///
/// The daemon exits after reaping, so the next command runs in a process with
/// no memory of the browser that was closed — and silently launches a fresh
/// one. Without this file that replacement is invisible: the reply describes
/// `about:blank` as though the page had simply navigated (#216).
fn reaped_marker_path(session: &str) -> std::path::PathBuf {
    crate::connection::get_socket_dir().join(format!("{session}.reaped"))
}

/// Record that this session's launched browser was closed by the idle timeout.
///
/// Best-effort: this runs from a daemon on its way out, with nobody left to
/// report to. But losing the marker means the next command relaunches in
/// silence -- the exact failure of issue #216 -- so make the write as likely
/// to land as possible: the socket dir may not exist yet on a machine where no
/// daemon has ever written a socket.
pub fn mark_browser_reaped(session: &str, idle_ms: u64) {
    mark_session_closed(
        session,
        &format!("the idle timeout closed it after {idle_ms}ms with no commands"),
    );
}

/// Record that something other than this session's own agent closed its
/// browser or tabs, so the session's next command says so instead of
/// answering from a fresh `about:blank` as if it were the page.
///
/// Concurrent agents share one Chrome. When one of them runs `close --all`,
/// `session prune` or `session stop <another session>`, every other session
/// loses its tab mid-task, and its next command silently opened a new blank
/// tab: the agent saw `tab list` shrink to one `about:blank` tab, assumed the
/// page had reset, and filled the form again — submitting the order twice.
pub fn mark_session_closed(session: &str, reason: &str) {
    let path = reaped_marker_path(session);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::write(&path, reason) {
        if env::var("AGENT_BROWSER_DEBUG").is_ok() {
            eprintln!(
                "[daemon] failed to record the reaped-browser marker at {}: {e}",
                path.display()
            );
        }
    }
}

/// Read the marker without removing it, if a previous daemon or external close
/// left one (used by `tab list` on an ended session so the first reply still
/// names the external close, while a later reconnect still reports replacement).
pub fn peek_reaped_marker(session: &str) -> Option<String> {
    let path = reaped_marker_path(session);
    let reason = fs::read_to_string(&path).ok()?;
    let reason = reason.trim();
    if reason.is_empty() {
        return None;
    }
    Some(reason.to_string())
}

/// Read and clear the marker, if the previous daemon left one.
pub fn take_reaped_marker(session: &str) -> Option<String> {
    let path = reaped_marker_path(session);
    let reason = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let reason = reason.trim();
    if reason.is_empty() {
        return None;
    }
    Some(reason.to_string())
}

pub async fn run_daemon(session: &str) {
    // Record this daemon's session so tabs it opens on the shared real Chrome
    // (via the ab-connect extension) land in a per-session Chrome tab group.
    let _ = super::browser::DAEMON_SESSION.set(session.to_string());
    // A failed `adopt` left this session with no current tab (#507): an
    // earlier daemon of the session may have recorded it.
    super::browser::load_no_current_tab();

    // Bootstrap / refresh the site-adapter pack in the background (first-run +
    // periodic TTL). This populates ~/.chrome-use/sites/.index.json so navigation
    // can auto-suggest `site` commands for the page you land on, with zero added
    // latency to any command. Best-effort; offline is a no-op.
    if crate::site::needs_refresh() {
        tokio::spawn(async {
            let _ = crate::site::update().await;
        });
    }

    let socket_dir = get_daemon_socket_dir();
    if !socket_dir.exists() {
        let _ = fs::create_dir_all(&socket_dir);
    }

    // The parent drops its startup stderr pipe once the daemon is ready.
    // Rust's Windows stderr uses GetStdHandle, independently of CRT fd 2.
    // Retain the replacement handle for the entire daemon lifetime.
    #[cfg(windows)]
    let _stderr_destination = {
        let debug = env::var("AGENT_BROWSER_DEBUG").is_ok();
        let destination = if debug {
            fs::File::create(socket_dir.join(format!("{}.log", session)))
                .or_else(|_| fs::OpenOptions::new().write(true).open("NUL"))
        } else {
            fs::OpenOptions::new().write(true).open("NUL")
        };
        match destination.and_then(super::windows_stdio::redirect_stderr) {
            Ok(file) => {
                if debug {
                    let _ = writeln!(
                        std::io::stderr(),
                        "[daemon] Debug logging started for session: {}",
                        session
                    );
                }
                file
            }
            Err(error) => {
                // Still attached to the startup pipe: refuse readiness rather
                // than leave a daemon that can panic on its next diagnostic.
                let _ = writeln!(
                    std::io::stderr(),
                    "Cannot redirect daemon stderr: {}",
                    error
                );
                return;
            }
        }
    };

    #[cfg(unix)]
    if env::var("AGENT_BROWSER_DEBUG").is_ok() {
        let log_path = socket_dir.join(format!("{}.log", session));
        if let Ok(file) = fs::File::create(&log_path) {
            use std::os::unix::io::IntoRawFd;
            let fd = file.into_raw_fd();
            unsafe {
                libc::dup2(fd, 2);
                libc::close(fd);
            }
            let _ = writeln!(
                std::io::stderr(),
                "[daemon] Debug logging started for session: {}",
                session
            );
        }
    } else {
        // Redirect stderr to /dev/null to prevent daemon crash when the
        // parent CLI drops the piped stderr handle after startup.  Cloud
        // providers (AgentCore, Browserbase, etc.) may write to stderr
        // during connection setup; a broken pipe would kill the daemon.
        #[cfg(unix)]
        {
            use std::os::unix::io::IntoRawFd;
            if let Ok(devnull) = fs::File::create("/dev/null") {
                let fd = devnull.into_raw_fd();
                unsafe {
                    libc::dup2(fd, 2);
                    libc::close(fd);
                }
            }
        }
    }

    // Sweep temp Chrome profiles leaked by hard-killed daemons (Drop doesn't
    // run on kill -9). Only removes dirs no live process references.
    super::cdp::chrome::cleanup_orphaned_chrome_profiles();

    let pid_path = socket_dir.join(format!("{}.pid", session));
    let _ = fs::write(&pid_path, process::id().to_string());

    // Periodically garbage-collect stale sidecar files left behind by ended
    // sessions (#1018). Throttled to once per hour and executed on a blocking
    // thread so daemon startup never waits on directory walks.
    if crate::connection::session_gc_due() {
        let gc_session = session.to_string();
        tokio::task::spawn_blocking(move || {
            crate::connection::maybe_gc_stale_sessions(Some(&gc_session));
        });
    }

    // Kept after exit: the only link from this session's tabs to its agent.
    let _ = fs::write(
        socket_dir.join(format!("{}.origin.json", session)),
        crate::flags::session_origin().to_string(),
    );

    let version_path = socket_dir.join(format!("{}.version", session));
    let _ = fs::write(&version_path, crate::upgrade_handoff::build_version());
    // Tell a future CLI of another version that this daemon can hand its tab
    // over instead of closing it (see `upgrade_handoff`).
    crate::upgrade_handoff::advertise_capability(session);
    // Whether this daemon replaces one of another version that already exited
    // on its own (idle timeout), leaving the session's tab open (#448).
    crate::upgrade_handoff::note_daemon_start(session);

    // On Unix the daemon listens on a Unix domain socket; on Windows it uses
    // TCP, so there is no .sock file — only a .port file written by the server.
    let socket_path = socket_dir.join(format!("{}.sock", session));

    #[cfg(unix)]
    if socket_path.exists() {
        let _ = fs::remove_file(&socket_path);
    }

    #[cfg(windows)]
    {
        let _ = fs::remove_file(socket_dir.join(format!("{}.port", session)));
    }

    let stream_path = socket_dir.join(format!("{}.stream", session));
    let _ = fs::remove_file(&stream_path);
    let stream_token_path = session_token_path(&socket_dir, session);
    let _ = fs::remove_file(&stream_token_path);
    let _ = fs::remove_file(socket_dir.join(format!("{}.engine", session)));
    let _ = fs::remove_file(socket_dir.join(format!("{}.provider", session)));
    let _ = fs::remove_file(socket_dir.join(format!("{}.extensions", session)));

    if let Ok(days_str) = env::var("AGENT_BROWSER_STATE_EXPIRE_DAYS") {
        if let Ok(days) = days_str.parse::<u64>() {
            if days > 0 {
                let _ = state::state_clean(days);
            }
        }
    }

    let mut stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>> = None;
    let mut stream_server_instance: Option<Arc<StreamServer>> = None;
    let preferred_port = env::var("AGENT_BROWSER_STREAM_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    match StreamServer::start_without_client(preferred_port, session.to_string(), true).await {
        Ok((stream_server, client_slot)) => {
            stream_client = Some(client_slot.clone());
            if let Err(e) = stream_server.publish(&socket_dir) {
                let _ = writeln!(std::io::stderr(), "Failed to write .stream file: {}", e);
            }
            stream_server_instance = Some(Arc::new(stream_server));
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "Stream server failed to start: {}", e);
        }
    }

    // Auto-shutdown the daemon after this many ms of inactivity (no commands
    // received). Locally launched browsers close; external browser tabs survive
    // so their in-page state is preserved. Explicit session stop can reconnect
    // and reclaim their persisted deletion rights. Each command resets the timer.
    //
    // Defaults to 10 minutes. Set AGENT_BROWSER_IDLE_TIMEOUT_MS to override, or 0
    // to disable (keep the daemon alive forever). Adopted tabs are never closed.
    const DEFAULT_IDLE_TIMEOUT_MS: u64 = 600_000;
    let idle_timeout_ms = match env::var("AGENT_BROWSER_IDLE_TIMEOUT_MS") {
        Ok(s) => s.trim().parse::<u64>().ok().filter(|&ms| ms > 0),
        Err(_) => Some(DEFAULT_IDLE_TIMEOUT_MS),
    };

    let result = run_socket_server(
        &socket_path,
        session,
        stream_client,
        stream_server_instance,
        idle_timeout_ms,
    )
    .await;

    // The binding records (#472) are only this daemon's to delete while it is
    // still the session's registered daemon, decided under the binding gate
    // a relay recovery holds while it deregisters and stops us (see
    // `connection::clear_binding_at_daemon_exit`). Done first, while our pid
    // file is still ours to be checked against.
    crate::connection::clear_binding_at_daemon_exit(session, process::id());

    #[cfg(unix)]
    {
        let _ = fs::remove_file(&socket_path);
    }
    #[cfg(windows)]
    {
        let _ = fs::remove_file(socket_dir.join(format!("{}.port", session)));
    }
    // A successor that is already registered has written its own token.
    if fs::read_to_string(&pid_path).is_ok_and(|pid| pid.trim() == process::id().to_string()) {
        let _ = fs::remove_file(&stream_token_path);
    }
    let _ = fs::remove_file(&pid_path);
    let _ = fs::remove_file(&version_path);
    let _ = fs::remove_file(crate::upgrade_handoff::caps_path_in(&socket_dir, session));
    let _ = fs::remove_file(&stream_path);
    let _ = fs::remove_file(socket_dir.join(format!("{}.engine", session)));
    let _ = fs::remove_file(socket_dir.join(format!("{}.provider", session)));
    let _ = fs::remove_file(socket_dir.join(format!("{}.extensions", session)));

    if let Err(e) = result {
        let _ = writeln!(std::io::stderr(), "Daemon error: {}", e);
        process::exit(1);
    }
}

/// What an idle daemon does before it exits: a launched browser is closed,
/// an external one keeps its tabs for guarded cleanup and its group is
/// dissolved when no other session of the project is live. Returns whether
/// the daemon may exit: `false` while the user holds the session.
///
/// `arrived` is set by the accept loop when a command arrives meanwhile. The
/// daemon then stays, so the group is left alone. Closing a browser resets the
/// state whether or not one has arrived yet: it still can, right after this
/// returns, and it must run like a fresh daemon's first one. That one reads the
/// reaped marker and warns, and knows nothing of the old browser: no dialog, no
/// headers, no snapshot to compare with.
pub(super) async fn idle_cleanup(
    state: &std::sync::Arc<tokio::sync::Mutex<DaemonState>>,
    idle_timeout_ms: Option<u64>,
    arrived: &std::sync::atomic::AtomicBool,
) -> bool {
    let arrived = || arrived.load(std::sync::atomic::Ordering::Relaxed);
    let mut s = state.lock().await;
    let session_id = s.session_id.clone();
    let handed_off = crate::ownership::owner_of(&session_id) == crate::ownership::Owner::User;
    // The user holds the session (`session handoff`): they are working on
    // the page, and `handoff --wait` only watches the socket without sending
    // commands. Exiting here ended every wait longer than the idle timeout
    // with "the session's daemon is not answering". Wait another period
    // instead.
    if handed_off {
        return false;
    }
    let mut closed = false;
    if let Some(ref mut mgr) = s.browser {
        // A default idle timeout should reap a browser process that we
        // launched, but it must not delete the working tabs in the user's
        // real Chrome. Dropping the external CDP connection is sufficient;
        // persisted ownership lets the next daemon adopt the same tab with
        // its in-page state intact (#210).
        if should_close_browser_on_idle(mgr.is_cdp_connection(), handed_off) {
            let _ = mgr.close().await;
            mark_browser_reaped(&session_id, idle_timeout_ms.unwrap_or_default());
            closed = true;
        }
        // Unix only: the Windows daemon leaves its group as it is.
        if cfg!(unix)
            && !arrived()
            && mgr.is_cdp_connection()
            && !crate::group_lifecycle::group_has_other_live_session(&session_id)
        {
            // Nobody works in the project's group any more: take its tabs
            // out of it, so Chrome keeps no saved group when the window
            // closes (#692). They stay for the next session of the project,
            // or until the sweep closes them.
            let _ = tokio::time::timeout(Duration::from_secs(5), mgr.ungroup_own_group()).await;
        }
    }
    if closed {
        // Dropping it would leave it listening, with nothing left to stop it.
        if let Some(inspect) = s.inspect_server.take() {
            inspect.shutdown();
        }
        let (client, server) = (s.stream_client.take(), s.stream_server.take());
        *s = DaemonState::new_with_stream(client, server);
        s.update_stream_client().await;
    }
    true
}

/// Serves what is in the accept queue and returns whether a command came in.
/// A connection gets a moment to send its first line (`unread`: one accepted
/// earlier has not). New ones are accepted all the while: the CLI probes with
/// a bare connection before it opens the one that carries its command. Probes
/// alone cannot stretch the wait: past `MAX_WAIT` they no longer extend it.
async fn command_waiting<S>(
    reset_rx: &mut mpsc::Receiver<()>,
    accept: &impl AsyncFn() -> std::io::Result<S>,
    serve: &impl Fn(S),
    unread: bool,
) -> bool {
    const READ_GRACE: Duration = Duration::from_millis(300);
    const MAX_WAIT: Duration = Duration::from_secs(2);
    let now = tokio::time::Instant::now;
    let latest = now() + MAX_WAIT;
    let mut until = if unread { now() + READ_GRACE } else { now() };
    loop {
        tokio::select! {
            biased;
            Some(()) = reset_rx.recv() => return true,
            accepted = accept() => match accepted {
                Ok(stream) => {
                    serve(stream);
                    if now() < latest {
                        until = now() + READ_GRACE;
                    }
                }
                // Accepting fails at once every time: only wait for the
                // connections already here.
                Err(_) => {
                    let read = tokio::time::timeout_at(until, reset_rx.recv()).await;
                    return matches!(read, Ok(Some(())));
                }
            },
            _ = tokio::time::sleep_until(until) => return false,
        }
    }
}

/// The idle period is over: clean up, and return whether the daemon may exit.
///
/// A command that arrives while the daemon idles out must be served, not
/// dropped (#895). The cleanup can take ten seconds; a client that connected
/// during it sat unread in the accept queue, was cut off when the daemon
/// exited, and was told its command "may have run". So the listener is polled
/// before, during and after the cleanup, and a command read from any of those
/// connections keeps the daemon alive for another idle period. A bare connect
/// is not a command: liveness checks (`daemon_ready`, this daemon's own look
/// at its group) connect and send nothing. `handle_connection` signals
/// `reset_rx` once it has read a command line, before it waits for the session
/// lock, and that signal decides.
///
/// A command still running is no idle daemon (see `COMMANDS_IN_FLIGHT`); its
/// reply restarts the period. Queued resets are drained too: if a command just
/// finished, the caller's unbiased `select!` can wake before `reset_rx`.
async fn idle_out<S>(
    state: &std::sync::Arc<tokio::sync::Mutex<DaemonState>>,
    idle_timeout_ms: Option<u64>,
    reset_rx: &mut mpsc::Receiver<()>,
    accept: impl AsyncFn() -> std::io::Result<S>,
    serve: impl Fn(S),
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    if idle_deferred(reset_rx) {
        return false;
    }
    let arrived = std::sync::atomic::AtomicBool::new(false);
    if command_waiting(reset_rx, &accept, &serve, false).await {
        return false;
    }
    let mut unread = false;
    let cleanup = idle_cleanup(state, idle_timeout_ms, &arrived);
    tokio::pin!(cleanup);
    let may_exit = loop {
        tokio::select! {
            biased;
            done = &mut cleanup => break done,
            Some(()) = reset_rx.recv() => arrived.store(true, Relaxed),
            accepted = accept() => {
                if let Ok(stream) = accepted {
                    unread = true;
                    serve(stream);
                }
            }
        }
    };
    // One last look: a client may have connected while the cleanup's final
    // step was finishing, and one accepted just before may not have been read
    // yet.
    if !arrived.load(Relaxed) && command_waiting(reset_rx, &accept, &serve, unread).await {
        return false;
    }
    // The cleanup may have finished in the same poll that a command from an
    // older connection was read in: its reset is unread.
    may_exit && !arrived.load(Relaxed) && !idle_deferred(reset_rx)
}

#[cfg(unix)]
async fn run_socket_server(
    socket_path: &PathBuf,
    session: &str,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    idle_timeout_ms: Option<u64>,
) -> Result<(), String> {
    use tokio::net::UnixListener;

    let listener =
        UnixListener::bind(socket_path).map_err(|e| format!("Failed to bind socket: {}", e))?;

    let stream_file: Option<PathBuf> = if stream_server.is_some() {
        let dir = socket_path.parent().unwrap_or(std::path::Path::new("."));
        Some(dir.join(format!("{}.stream", session)))
    } else {
        None
    };

    let state: std::sync::Arc<tokio::sync::Mutex<DaemonState>> = std::sync::Arc::new(
        tokio::sync::Mutex::new(DaemonState::new_with_stream(stream_client, stream_server)),
    );

    let (reset_tx, mut reset_rx) = mpsc::channel::<()>(64);
    let reset_tx = idle_timeout_ms.map(|_| Arc::new(reset_tx));

    // Notifier used by handle_connection to signal the daemon loop to exit
    // after a "close" command, instead of calling process::exit() which skips
    // destructors and can leave Chrome processes orphaned (issue #1113).
    let close_notify = Arc::new(Notify::new());

    let mut drain_interval = tokio::time::interval(Duration::from_millis(100));
    drain_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);

    let serve = |stream| {
        let state = state.clone();
        let reset_tx = reset_tx.clone();
        let sf = stream_file.clone();
        let cn = close_notify.clone();
        tokio::spawn(async move {
            handle_connection(stream, state, reset_tx, sf, cn).await;
        });
    };

    loop {
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _)) => serve(stream),
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            _ = drain_interval.tick() => {
                // Never wait for the session lock here: this loop also accepts
                // connections, and a command can hold the lock for a minute.
                // Waiting parked accept(), so a second client for a busy
                // session was not even read until the command ended, got no
                // keepalives and stopped the daemon at its 45s stall budget.
                // The drain could not run during the command anyway.
                let Ok(mut s) = state.try_lock() else {
                    continue;
                };
                if let Some(ref mut mgr) = s.browser {
                    if mgr.has_process_exited() {
                        let _ = mgr.close().await;
                        s.browser = None;
                        s.screencasting = false;
                        s.update_stream_client().await;
                    } else {
                        s.drain_cdp_events_background().await;
                    }
                }
            }
            _ = async {
                match idle_sleep_pin {
                    Some(ref mut s) => s.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_timeout_ms.is_some() => {
                let accept = async || listener.accept().await.map(|(stream, _)| stream);
                if !idle_out(&state, idle_timeout_ms, &mut reset_rx, accept, &serve).await {
                    idle_sleep_pin = idle_timeout_ms
                        .map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
                    continue;
                }
                break;
            }
            _ = reset_rx.recv(), if idle_timeout_ms.is_some() => {
                idle_sleep_pin = idle_timeout_ms
                    .map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
                continue;
            }
            _ = close_notify.notified() => {
                // "close" command was handled; browser already closed by
                // handle_close(). Break to run cleanup and exit gracefully
                // so destructors fire.
                break;
            }
            _ = shutdown_signal() => {
                let mut s = state.lock().await;
                if let Some(ref mut mgr) = s.browser {
                    let _ = mgr.close().await;
                }
                break;
            }
        }
    }

    Ok(())
}

#[cfg(windows)]
async fn run_socket_server(
    socket_path: &std::path::Path,
    session: &str,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    idle_timeout_ms: Option<u64>,
) -> Result<(), String> {
    use tokio::net::TcpListener;

    let preferred_port = get_port_for_session(session);
    // Try the hash-derived port first; if it is blocked (e.g. Windows Hyper-V
    // excluded port range), fall back to an OS-assigned ephemeral port.
    let listener = match TcpListener::bind(format!("127.0.0.1:{}", preferred_port)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("Failed to bind TCP: {}", e))?,
    };
    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("Failed to get local address: {}", e))?
        .port();

    let socket_dir = socket_path.parent().unwrap_or(std::path::Path::new("."));
    let port_path = socket_dir.join(format!("{}.port", session));
    let _ = fs::write(&port_path, actual_port.to_string());

    let stream_file: Option<PathBuf> = if stream_server.is_some() {
        Some(socket_dir.join(format!("{}.stream", session)))
    } else {
        None
    };

    let state: std::sync::Arc<tokio::sync::Mutex<DaemonState>> = std::sync::Arc::new(
        tokio::sync::Mutex::new(DaemonState::new_with_stream(stream_client, stream_server)),
    );

    let (reset_tx, mut reset_rx) = mpsc::channel::<()>(64);
    let reset_tx = idle_timeout_ms.map(|_| Arc::new(reset_tx));

    let close_notify = Arc::new(Notify::new());

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);

    let serve = |stream| {
        let state = state.clone();
        let reset_tx = reset_tx.clone();
        let sf = stream_file.clone();
        let cn = close_notify.clone();
        tokio::spawn(async move {
            handle_connection(stream, state, reset_tx, sf, cn).await;
        });
    };

    loop {
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _)) => serve(stream),
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            _ = async {
                match idle_sleep_pin {
                    Some(ref mut s) => s.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_timeout_ms.is_some() => {
                let accept = async || listener.accept().await.map(|(stream, _)| stream);
                if !idle_out(&state, idle_timeout_ms, &mut reset_rx, accept, &serve).await {
                    idle_sleep_pin = idle_timeout_ms
                        .map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
                    continue;
                }
                let _ = fs::remove_file(&port_path);
                break;
            }
            _ = reset_rx.recv(), if idle_timeout_ms.is_some() => {
                idle_sleep_pin = idle_timeout_ms
                    .map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
                continue;
            }
            _ = close_notify.notified() => {
                let _ = fs::remove_file(&port_path);
                break;
            }
            _ = shutdown_signal() => {
                let mut s = state.lock().await;
                if let Some(ref mut mgr) = s.browser {
                    let _ = mgr.close().await;
                }
                let _ = fs::remove_file(&port_path);
                break;
            }
        }
    }

    Ok(())
}

const KEEPALIVE_PERIOD: Duration = Duration::from_secs(10);
const REPLY_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

async fn write_reply<W>(writer: &mut W, payload: &[u8], timeout: Duration) -> bool
where
    W: tokio::io::AsyncWrite + Unpin,
{
    matches!(
        tokio::time::timeout(timeout, writer.write_all(payload)).await,
        Ok(Ok(()))
    )
}

// A second command for a busy session waits here for the session lock, which
// the running command holds until it finishes. Without keepalives during that
// wait the queued client still hit its 45s stall budget and stopped the busy
// daemon. A client that has left by the time the lock frees up gets nothing
// run on its behalf: a queued command must not fire after its caller gave up.
// One that stops reading for a whole `period` counts as left.
async fn lock_for_client<'a, T, W>(
    state: &'a tokio::sync::Mutex<T>,
    writer: &mut W,
    keepalive: bool,
    period: Duration,
) -> Option<tokio::sync::MutexGuard<'a, T>>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    if !keepalive {
        return Some(state.lock().await);
    }
    // An idle session answers without any extra bytes.
    if let Ok(guard) = state.try_lock() {
        return Some(guard);
    }
    let lock = state.lock();
    tokio::pin!(lock);
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let guard = loop {
        tokio::select! {
            guard = &mut lock => break guard,
            _ = ticks.tick() => {
                if !write_reply(writer, b"\n", period).await {
                    return None;
                }
            }
        }
    };
    // After any wait, confirm the client is still there: it may have left
    // before the first keepalive or between two of them.
    if !write_reply(writer, b"\n", period).await {
        return None;
    }
    Some(guard)
}

// A command can succeed at 51s yet lose its client at 45s while making
// sequential CDP calls. Only clients that opt in can consume blank keepalives.
async fn with_keepalive<W, F>(
    writer: &mut W,
    enabled: bool,
    period: std::time::Duration,
    command: F,
) -> F::Output
where
    W: tokio::io::AsyncWrite + Unpin,
    F: std::future::Future,
{
    if !enabled {
        return command.await;
    }
    let heartbeats = async {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if writer.write_all(b"\n").await.is_err() {
                break;
            }
        }
    };
    tokio::pin!(command);
    tokio::select! {
        result = &mut command => result,
        _ = heartbeats => {
            // Losing the client must not cancel a command halfway through its
            // side effects. A blocked heartbeat write must not hold it up either.
            command.await
        }
    }
}

/// Whether a reply should carry the `timing` object: yes unless the command
/// says `_timing: false`.
fn wants_timing(cmd: &Value) -> bool {
    cmd.get("_timing").and_then(Value::as_bool) != Some(false)
}

async fn handle_connection<S>(
    stream: S,
    state: std::sync::Arc<tokio::sync::Mutex<DaemonState>>,
    idle_reset_tx: Option<Arc<mpsc::Sender<()>>>,
    stream_file_cleanup: Option<PathBuf>,
    close_notify: Arc<Notify>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();

    loop {
        line.clear();
        match buf_reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                if looks_like_http(trimmed) {
                    break;
                }

                let cmd: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let err =
                            crate::error_envelope::error_value(&format!("Invalid JSON: {}", e));
                        let mut resp = serde_json::to_string(&err).unwrap_or_default();
                        resp.push('\n');
                        let _ = writer.write_all(resp.as_bytes()).await;
                        continue;
                    }
                };

                #[cfg(all(
                    windows,
                    target_arch = "x86_64",
                    feature = "windows-build-identity-prototype",
                    feature = "windows-tcp-owner-prototype"
                ))]
                let (cmd, focus_control) = {
                    use super::focus_recovery::control;
                    if control::reject_reserved_command(&cmd).is_err() {
                        break;
                    }
                    let mut cmd = cmd;
                    let negotiation = control::accept_offer(&mut cmd);
                    (cmd, negotiation)
                };

                if let Some(ref tx) = idle_reset_tx {
                    let _ = tx.try_send(());
                }
                let _in_flight = InFlight::start(&idle_reset_tx);
                if let Some(session) = super::browser::DAEMON_SESSION.get() {
                    crate::group_lifecycle::touch_activity(session);
                }

                let is_close;
                let keepalive = cmd.get("_keepalive").and_then(Value::as_bool) == Some(true);
                let (response, transport_usable, close_after_final) = {
                    let Some(mut s) =
                        lock_for_client(&state, &mut writer, keepalive, KEEPALIVE_PERIOD).await
                    else {
                        // The client left while its command was queued.
                        break;
                    };
                    if s.shutting_down {
                        drop(s);
                        let mut error = crate::error_envelope::error_value(
                            "The session has closed. This command did not run.",
                        );
                        error["id"] = cmd["id"].clone();
                        let reply = format!("{error}\n");
                        let _ =
                            write_reply(&mut writer, reply.as_bytes(), REPLY_WRITE_TIMEOUT).await;
                        break;
                    }
                    // Each top-level command states its own ChooseBrowser
                    // choice; a command without `_cbSkip` (any non-CLI
                    // client) is checked. Never inherit the previous
                    // command's skip. Nested script steps inherit this value
                    // through `execute_command`, which runs below this point.
                    s.cb_skip = crate::native::actions::cb_skip_of(&cmd);
                    let operation = super::timing::timed(
                        super::panel_action::execute_command_stamped(&cmd, &mut s),
                    );
                    #[cfg(all(
                        windows,
                        target_arch = "x86_64",
                        feature = "windows-build-identity-prototype",
                        feature = "windows-tcp-owner-prototype"
                    ))]
                    let ((mut response, timing), usable, close) =
                        if let Some((broker, service)) = focus_control {
                            use super::focus_recovery::control;
                            let outcome = control::drive(
                                &mut buf_reader,
                                &mut writer,
                                service,
                                keepalive,
                                KEEPALIVE_PERIOD,
                                control::scope(broker, operation),
                            )
                            .await;
                            (
                                outcome.value,
                                outcome.transport_usable,
                                outcome.close_after_final,
                            )
                        } else {
                            (
                                with_keepalive(&mut writer, keepalive, KEEPALIVE_PERIOD, operation)
                                    .await,
                                true,
                                false,
                            )
                        };
                    #[cfg(not(all(
                        windows,
                        target_arch = "x86_64",
                        feature = "windows-build-identity-prototype",
                        feature = "windows-tcp-owner-prototype"
                    )))]
                    let ((mut response, timing), usable, close) = (
                        with_keepalive(&mut writer, keepalive, KEEPALIVE_PERIOD, operation).await,
                        true,
                        false,
                    );
                    let ok = response.get("success").and_then(|v| v.as_bool()) == Some(true);
                    let action = cmd.get("action").and_then(|v| v.as_str()).unwrap_or("");
                    super::timing::log_command(&s.session_id, action, ok, &timing);
                    // The reply carries `timing` unless the caller asked for a
                    // compact one (`--no-timing`, AGENT_BROWSER_TIMING=0); the
                    // timing.jsonl line above is written either way.
                    if wants_timing(&cmd) {
                        if let Some(obj) = response.as_object_mut() {
                            obj.insert("timing".to_string(), timing);
                        }
                    }
                    // Commit shutdown before releasing the session lock. A
                    // queued command can acquire it while the reply is in flight.
                    is_close = crate::connection::ends_session(&cmd, ok, response.get("data"));
                    s.shutting_down = is_close;
                    (response, usable, close)
                };
                // Never append JSON to a partial private frame. A completed
                // close still needs to shut down even on a broken transport.
                let replied = if transport_usable {
                    let mut resp = serde_json::to_string(&response).unwrap_or_default();
                    resp.push('\n');
                    write_reply(&mut writer, resp.as_bytes(), REPLY_WRITE_TIMEOUT).await
                } else {
                    false
                };

                // Also when the reply did not get through: the session is
                // closed, and with the idle timeout off nothing else would
                // ever stop this daemon.
                if is_close {
                    if let Some(ref path) = stream_file_cleanup {
                        let _ = fs::remove_file(path);
                    }
                    // Unlink the socket before the shutdown delay so a new CLI
                    // call sees no daemon and spawns one, instead of connecting
                    // to this one while it exits.
                    #[cfg(unix)]
                    {
                        let session_id = state.lock().await.session_id.clone();
                        let _ = fs::remove_file(
                            crate::connection::get_socket_dir()
                                .join(format!("{}.sock", session_id)),
                        );
                    }
                    // Signal the daemon loop to exit gracefully instead of
                    // calling process::exit(), which skips destructors and
                    // can leave Chrome processes orphaned (issue #1113).
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                    close_notify.notify_one();
                    return;
                }
                if !replied {
                    break;
                }
                if close_after_final {
                    // One root reply only: never consume a duplicate/late ACK
                    // as a fresh generic command on this socket.
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// Commands read but not yet answered. The idle timer restarts when a command
/// is read, so one that runs longer than the idle timeout (a slow first
/// connect) let the daemon idle out and exit between releasing the session
/// lock and writing the reply: the client was told its command "may have
/// run". The idle branch waits another period while any command is in flight.
static COMMANDS_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether the idle timer should defer cleanup/exit: either a command is still
/// in flight or one just finished and queued a reset in `reset_rx` that an
/// unbiased `select!` did not pick before the timer arm.
///
/// Check the counter *before* draining `reset_rx`: `InFlight::drop` enqueues
/// the reset before decrementing the counter, so observing zero here guarantees
/// that any just-finished command's reset is already visible in `reset_rx`.
fn idle_deferred(reset_rx: &mut mpsc::Receiver<()>) -> bool {
    idle_deferred_with(&COMMANDS_IN_FLIGHT, reset_rx)
}

fn idle_deferred_with(
    counter: &std::sync::atomic::AtomicUsize,
    reset_rx: &mut mpsc::Receiver<()>,
) -> bool {
    let in_flight = counter.load(std::sync::atomic::Ordering::SeqCst) > 0;
    let mut pending_reset = false;
    while reset_rx.try_recv().is_ok() {
        pending_reset = true;
    }
    in_flight || pending_reset
}

/// Counts one command in `counter` until it is dropped, after its reply was
/// written; then the idle period starts over.
struct InFlight<'a> {
    counter: &'a std::sync::atomic::AtomicUsize,
    idle_reset_tx: Option<Arc<mpsc::Sender<()>>>,
}

impl InFlight<'static> {
    fn start(idle_reset_tx: &Option<Arc<mpsc::Sender<()>>>) -> Self {
        Self::start_with(&COMMANDS_IN_FLIGHT, idle_reset_tx)
    }
}

impl<'a> InFlight<'a> {
    fn start_with(
        counter: &'a std::sync::atomic::AtomicUsize,
        idle_reset_tx: &Option<Arc<mpsc::Sender<()>>>,
    ) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        InFlight {
            counter,
            idle_reset_tx: idle_reset_tx.clone(),
        }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(ref tx) = self.idle_reset_tx {
            let _ = tx.try_send(());
        }
        self.counter
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn looks_like_http(line: &str) -> bool {
    let prefixes = [
        "GET ", "POST ", "PUT ", "DELETE ", "PATCH ", "HEAD ", "OPTIONS ", "CONNECT ", "TRACE ",
    ];
    prefixes.iter().any(|p| line.starts_with(p))
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigint = match signal::unix::signal(signal::unix::SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to install SIGINT handler: {}", e);
                process::exit(1);
            }
        };
        let mut sigterm = match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Failed to install SIGTERM handler: {}",
                    e
                );
                process::exit(1);
            }
        };
        let mut sighup = match signal::unix::signal(signal::unix::SignalKind::hangup()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to install SIGHUP handler: {}", e);
                process::exit(1);
            }
        };

        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
            _ = sighup.recv() => {}
        }
    }

    #[cfg(windows)]
    {
        if let Err(e) = signal::ctrl_c().await {
            let _ = writeln!(std::io::stderr(), "Failed to install Ctrl+C handler: {}", e);
            process::exit(1);
        }
    }
}

fn get_daemon_socket_dir() -> PathBuf {
    if let Ok(dir) = env::var("AGENT_BROWSER_SOCKET_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }

    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("chrome-use");
        }
    }

    if let Some(home) = dirs::home_dir() {
        return home.join(".chrome-use");
    }

    std::env::temp_dir().join("chrome-use")
}

/// The port this daemon PREFERS to bind, derived from the session name.
///
/// Only a preference: a failed bind falls back to an OS-assigned port, and the
/// `.port` file the daemon writes is what clients actually use.
///
/// The range deliberately sits below 49152. It used to be 49152-65534, which
/// is the Windows ephemeral range — the ports the OS hands out to every other
/// program's outbound sockets — so on a busy machine the preferred port was
/// routinely already taken by something unrelated (#327). Keep this in step
/// with the client's copy in `connection.rs`; the test below pins both.
#[cfg(windows)]
fn get_port_for_session(session: &str) -> u16 {
    let mut hash: i32 = 0;
    for c in session.chars() {
        hash = ((hash << 5).wrapping_sub(hash)).wrapping_add(c as i32);
    }
    21000 + ((hash.unsigned_abs() % 11000) as u16)
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    /// Idle means "the agent stopped asking". During a handoff that is the
    /// normal state — a human is typing into the window — so reaping it there
    /// is the one thing the timer must never do (issue #216).
    #[test]
    fn a_handed_off_session_is_never_reaped() {
        // A launched browser is ours to recycle...
        assert!(should_close_browser_on_idle(false, false));
        // ...unless a human was handed the window.
        assert!(!should_close_browser_on_idle(false, true));
        // An external Chrome is never ours to close either way.
        assert!(!should_close_browser_on_idle(true, false));
        assert!(!should_close_browser_on_idle(true, true));
    }

    /// The reaping daemon exits, so the next command runs with no memory of the
    /// browser that was closed. The marker is what lets its reply say the page
    /// is gone instead of describing a fresh `about:blank` as the page.
    #[test]
    fn the_reaped_marker_survives_the_daemon_and_is_read_once() {
        // Other tests point the directory the marker lies in somewhere else.
        let _guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let session = format!("cu-test-reaped-{}", std::process::id());
        let _ = fs::remove_file(reaped_marker_path(&session));

        assert!(take_reaped_marker(&session).is_none());

        mark_browser_reaped(&session, 600_000);
        let reason = take_reaped_marker(&session).expect("a marker was written");
        assert!(reason.contains("idle timeout"), "{reason}");
        assert!(reason.contains("600000ms"), "{reason}");

        // Read once: the next command must not repeat a warning about a browser
        // it is already using.
        assert!(take_reaped_marker(&session).is_none());
    }

    /// Another session's `close --all` leaves the same marker, carrying who
    /// closed it, for the victim's next command to report.
    #[test]
    fn a_close_from_another_session_leaves_a_marker_naming_it() {
        let _guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let session = format!("cu-test-closed-by-{}", std::process::id());
        let _ = fs::remove_file(reaped_marker_path(&session));

        mark_session_closed(
            &session,
            "`chrome-use close --all` run from session `other` closed it",
        );
        let reason = take_reaped_marker(&session).expect("a marker was written");
        assert!(reason.contains("close --all"), "{reason}");
        assert!(reason.contains("`other`"), "{reason}");
        assert!(take_reaped_marker(&session).is_none());
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    #[test]
    fn replies_keep_timing_unless_the_command_asks_for_a_compact_one() {
        assert!(wants_timing(&serde_json::json!({"action": "click"})));
        assert!(wants_timing(
            &serde_json::json!({"action": "click", "_timing": true})
        ));
        assert!(!wants_timing(
            &serde_json::json!({"action": "click", "_timing": false})
        ));
    }

    async fn slow_reply_output(enabled: bool) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        let (mut writer, mut reader) = tokio::io::duplex(128);
        let reply = with_keepalive(
            &mut writer,
            enabled,
            std::time::Duration::from_millis(10),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(55)).await;
                b"{\"success\":true}\n"
            },
        )
        .await;
        writer.write_all(reply).await.unwrap();
        drop(writer);
        let mut output = Vec::new();
        reader.read_to_end(&mut output).await.unwrap();
        output
    }

    #[tokio::test]
    async fn opted_in_slow_command_sends_keepalives_before_reply() {
        let output = slow_reply_output(true).await;
        assert_eq!(output[0], b'\n');
        assert_eq!(
            String::from_utf8(output).unwrap().trim_start_matches('\n'),
            "{\"success\":true}\n"
        );
    }

    #[tokio::test]
    async fn command_without_keepalive_writes_only_the_reply() {
        assert_eq!(slow_reply_output(false).await, b"{\"success\":true}\n");
    }

    #[tokio::test]
    async fn failed_keepalive_write_does_not_cancel_command() {
        let (mut writer, reader) = tokio::io::duplex(1);
        drop(reader);
        let mut completed = 0;
        with_keepalive(
            &mut writer,
            true,
            std::time::Duration::from_millis(10),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(55)).await;
                completed += 1;
            },
        )
        .await;
        assert_eq!(completed, 1);
    }

    #[tokio::test]
    async fn blocked_keepalive_write_does_not_block_command() {
        let (mut writer, _reader) = tokio::io::duplex(1);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            with_keepalive(
                &mut writer,
                true,
                std::time::Duration::from_millis(10),
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(55)).await;
                    42
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(result, 42);
    }

    #[tokio::test]
    async fn queued_client_gets_keepalives_while_waiting_for_the_lock() {
        use tokio::io::AsyncReadExt;
        let state = std::sync::Arc::new(tokio::sync::Mutex::new(0u32));
        let held = state.clone().lock_owned().await;
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(55)).await;
            drop(held);
        });
        let (mut writer, mut reader) = tokio::io::duplex(128);
        let guard = lock_for_client(
            &state,
            &mut writer,
            true,
            std::time::Duration::from_millis(10),
        )
        .await;
        assert!(guard.is_some());
        drop(guard);
        release.await.unwrap();
        drop(writer);
        let mut output = Vec::new();
        reader.read_to_end(&mut output).await.unwrap();
        assert!(!output.is_empty());
        assert!(output.iter().all(|b| *b == b'\n'));
    }

    #[tokio::test]
    async fn queued_command_is_dropped_when_its_client_left() {
        let state = std::sync::Arc::new(tokio::sync::Mutex::new(0u32));
        let held = state.clone().lock_owned().await;
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(55)).await;
            drop(held);
        });
        let (mut writer, reader) = tokio::io::duplex(128);
        drop(reader);
        let guard = lock_for_client(
            &state,
            &mut writer,
            true,
            std::time::Duration::from_millis(10),
        )
        .await;
        assert!(guard.is_none());
        release.await.unwrap();
    }

    #[tokio::test]
    async fn queued_command_is_dropped_when_its_client_left_before_the_first_keepalive() {
        let state = std::sync::Arc::new(tokio::sync::Mutex::new(0u32));
        let held = state.clone().lock_owned().await;
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            drop(held);
        });
        let (mut writer, reader) = tokio::io::duplex(128);
        drop(reader);
        let guard = lock_for_client(
            &state,
            &mut writer,
            true,
            std::time::Duration::from_secs(10),
        )
        .await;
        assert!(guard.is_none());
        release.await.unwrap();
    }

    #[tokio::test]
    async fn an_idle_session_answers_without_extra_bytes() {
        let state = tokio::sync::Mutex::new(0u32);
        let mut output = Vec::new();
        assert!(lock_for_client(
            &state,
            &mut output,
            true,
            std::time::Duration::from_millis(10)
        )
        .await
        .is_some());
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn lock_wait_without_keepalive_writes_nothing() {
        let state = tokio::sync::Mutex::new(0u32);
        let mut output = Vec::new();
        assert!(lock_for_client(
            &state,
            &mut output,
            false,
            std::time::Duration::from_millis(10)
        )
        .await
        .is_some());
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn keepalive_first_tick_is_delayed() {
        let mut output = Vec::new();
        with_keepalive(
            &mut output,
            true,
            std::time::Duration::from_millis(100),
            async { tokio::time::sleep(std::time::Duration::from_millis(20)).await },
        )
        .await;
        assert!(output.is_empty());
    }

    #[test]
    fn idle_check_defers_while_command_in_flight_or_reset_pending() {
        let counter = std::sync::atomic::AtomicUsize::new(0);
        let (tx, mut rx) = mpsc::channel::<()>(8);
        let tx = Some(Arc::new(tx));

        assert!(!idle_deferred_with(&counter, &mut rx));

        let in_flight = InFlight::start_with(&counter, &tx);
        assert!(
            idle_deferred_with(&counter, &mut rx),
            "idle check must defer while a command is in flight"
        );

        drop(in_flight);
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            idle_deferred_with(&counter, &mut rx),
            "idle check must drain and honor the reset queued by InFlight::drop"
        );
        assert!(
            !idle_deferred_with(&counter, &mut rx),
            "once pending resets are drained, the next idle expiry may proceed"
        );

        // Multiple queued resets are all drained in one check.
        let raw_tx = tx.as_ref().unwrap();
        let _ = raw_tx.try_send(());
        let _ = raw_tx.try_send(());
        assert!(idle_deferred_with(&counter, &mut rx));
        assert!(!idle_deferred_with(&counter, &mut rx));
    }

    #[tokio::test]
    async fn stalled_reply_write_times_out_and_releases_in_flight() {
        let counter = std::sync::atomic::AtomicUsize::new(0);
        let (tx, mut rx) = mpsc::channel::<()>(4);
        let tx = Some(Arc::new(tx));

        // Healthy client receives the full reply.
        let (mut ok_writer, mut ok_reader) = tokio::io::duplex(64);
        let write_ok = write_reply(
            &mut ok_writer,
            b"{\"success\":true}\n",
            Duration::from_millis(50),
        )
        .await;
        assert!(write_ok);
        drop(ok_writer);
        let mut received = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut ok_reader, &mut received)
            .await
            .unwrap();
        assert_eq!(received, "{\"success\":true}\n");

        // Stalled client (1-byte buffer, never read) times out so `_in_flight` drops.
        let (mut stalled_writer, _stalled_reader) = tokio::io::duplex(1);
        {
            let _in_flight = InFlight::start_with(&counter, &tx);
            let wrote = write_reply(
                &mut stalled_writer,
                b"{\"success\":true}\n",
                Duration::from_millis(50),
            )
            .await;
            assert!(!wrote, "stalled reply write must time out");
        }
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "dropping _in_flight after timeout must release the in-flight count"
        );
        assert!(idle_deferred_with(&counter, &mut rx));
        assert!(!idle_deferred_with(&counter, &mut rx));
    }

    /// #895 on every platform: a client that connects while the idle daemon is
    /// cleaning up gets its reply, and the daemon stays.
    #[test]
    fn a_command_sent_during_the_idle_cleanup_is_answered() {
        on_daemon_stack(|| late_command_is_answered(false));
    }

    /// The CLI makes a bare connection to see whether the daemon lives, then a
    /// second one for its command. The cleanup may end between the two.
    #[test]
    fn a_command_sent_after_a_probe_during_the_idle_cleanup_is_answered() {
        on_daemon_stack(|| late_command_is_answered(true));
    }

    // The unoptimized connection future exceeds libtest's default stack on
    // Intel macOS. Match the stack used by the daemon runtime in main.rs.
    fn on_daemon_stack(test: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(test)
            .unwrap()
            .join()
            .unwrap();
    }

    fn late_command_is_answered(only_probe_during_cleanup: bool) {
        let env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        env.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let state = Arc::new(tokio::sync::Mutex::new(DaemonState::new()));
            let (reset_tx, mut reset_rx) = mpsc::channel::<()>(64);
            let reset_tx = Some(Arc::new(reset_tx));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            // The cleanup waits for the session lock, so it is still running
            // when the client below connects.
            let busy = state.clone().lock_owned().await;
            let client = async {
                let mut busy = Some(busy);
                tokio::time::sleep(Duration::from_millis(100)).await;
                if only_probe_during_cleanup {
                    drop(tokio::net::TcpStream::connect(addr).await.unwrap());
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    busy.take();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                stream
                    .write_all(b"{\"id\":\"late\",\"action\":\"close\"}\n")
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(busy);
                let mut reply = String::new();
                BufReader::new(stream).read_line(&mut reply).await.unwrap();
                reply
            };
            let serve = |stream| {
                let (state, reset_tx) = (state.clone(), reset_tx.clone());
                tokio::spawn(handle_connection(
                    stream,
                    state,
                    reset_tx,
                    None,
                    Arc::new(Notify::new()),
                ));
            };
            let accept = async || listener.accept().await.map(|(stream, _)| stream);
            let (may_exit, reply) = tokio::time::timeout(Duration::from_secs(20), async {
                tokio::join!(
                    idle_out(&state, Some(1), &mut reset_rx, accept, serve),
                    client
                )
            })
            .await
            .expect("the late command was never answered");
            assert!(!may_exit, "the daemon must stay for the command");
            assert!(reply.contains("\"late\""), "{reply}");
        });
    }

    /// A monitor that keeps connecting without a command must not keep an idle
    /// daemon alive.
    #[tokio::test]
    async fn repeated_probes_do_not_hold_up_the_idle_exit() {
        let (_reset_tx, mut reset_rx) = mpsc::channel::<()>(4);
        let accept = async || {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        };
        let came = tokio::time::timeout(
            Duration::from_secs(10),
            command_waiting(&mut reset_rx, &accept, &|()| {}, true),
        )
        .await
        .expect("probes kept the daemon waiting");
        assert!(!came);
    }

    /// A queued client that stops reading is given up on, so that its command
    /// neither counts as running for good nor holds the session lock.
    #[tokio::test]
    async fn a_queued_client_that_stops_reading_is_given_up_on() {
        let state = tokio::sync::Mutex::new(());
        let busy = state.lock().await;
        let (mut writer, _reader) = tokio::io::duplex(1);
        let guard = tokio::time::timeout(
            Duration::from_secs(5),
            lock_for_client(&state, &mut writer, true, Duration::from_millis(20)),
        )
        .await
        .expect("the keepalive write never ended");
        assert!(guard.is_none());
        drop(busy);
    }

    /// A `close` whose reply cannot be delivered still ends the daemon: the
    /// session is closed, and with the idle timeout off nothing else would.
    #[cfg(unix)]
    #[test]
    fn a_completed_close_stops_the_daemon_when_its_reply_is_lost() {
        on_daemon_stack(close_with_lost_reply);
    }

    #[cfg(unix)]
    fn close_with_lost_reply() {
        let env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        env.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let state = Arc::new(tokio::sync::Mutex::new(DaemonState::new()));
            let close_notify = Arc::new(Notify::new());
            let serve = |server| {
                tokio::spawn(handle_connection(
                    server,
                    state.clone(),
                    None,
                    None,
                    close_notify.clone(),
                ))
            };
            // Stall the first reply after close has committed, but before
            // its writer can signal the daemon to exit.
            let (mut client, server) = tokio::io::duplex(32);
            let closing = serve(server);
            client
                .write_all(b"{\"id\":\"1\",\"action\":\"close\"}\n")
                .await
                .unwrap();
            tokio::io::AsyncReadExt::read_exact(&mut client, &mut [0])
                .await
                .unwrap();

            // Another close is harmless to run in a test and would normally
            // succeed. It must never reach the dispatcher on this daemon.
            let (mut late, server) = tokio::io::duplex(1024);
            let queued = serve(server);
            late.write_all(b"{\"id\":\"2\",\"action\":\"close\"}\n")
                .await
                .unwrap();
            let mut reply = String::new();
            tokio::time::timeout(
                Duration::from_secs(2),
                BufReader::new(late).read_line(&mut reply),
            )
            .await
            .unwrap()
            .unwrap();
            let reply: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(reply["id"], "2");
            assert_eq!(reply["success"], false, "{reply}");
            assert!(reply["error"].as_str().unwrap().contains("did not run"));
            queued.await.unwrap();
            assert!(!closing.is_finished());
            drop(client);
            closing.await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), close_notify.notified())
                .await
                .expect("a completed close must stop the daemon");
        });
    }

    /// #472: a daemon deregistered by a relay recovery must not delete the
    /// session's binding records when it finally exits.
    #[test]
    fn only_the_registered_daemon_may_clear_the_binding_at_exit() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("s.pid");
        assert!(
            !crate::connection::registered_as(&pid_path, 4242),
            "deregistered (no pid file)"
        );
        fs::write(&pid_path, "999999").unwrap();
        assert!(
            !crate::connection::registered_as(&pid_path, 4242),
            "another daemon registered"
        );
        fs::write(&pid_path, "4242\n").unwrap();
        assert!(crate::connection::registered_as(&pid_path, 4242));
        fs::write(&pid_path, "garbage").unwrap();
        assert!(!crate::connection::registered_as(&pid_path, 4242));
    }

    #[test]
    fn idle_recycle_preserves_external_tabs_but_closes_launched_browser() {
        assert!(!should_close_browser_on_idle(true, false));
        assert!(should_close_browser_on_idle(false, false));
    }

    /// The daemon's preferred port must match the client's copy exactly, and
    /// must stay out of the Windows ephemeral range (#327): a preferred port
    /// the OS also hands to unrelated programs is taken often enough that the
    /// fallback path became the normal path.
    #[cfg(windows)]
    #[test]
    fn test_port_matches_client_algorithm() {
        for session in ["default", "my-session", "work", "", "cu-final2"] {
            assert_eq!(
                get_port_for_session(session),
                crate::connection::get_port_for_session(session),
                "daemon and client disagree on the preferred port for {session:?}"
            );
            let port = get_port_for_session(session);
            assert!(
                (21000..32000).contains(&port),
                "{session:?} -> {port} is outside the reserved range"
            );
            assert!(
                port < 49152,
                "{session:?} -> {port} is in the ephemeral range"
            );
        }
    }

    /// Guard against re-introducing `waitpid(-1)` in daemon code.
    ///
    /// Issue #1035: a SIGCHLD handler that called `waitpid(-1, WNOHANG)` was
    /// added in v0.22.3 to reap zombie Chrome processes. This races with
    /// Rust's `Child::try_wait()` / `Child::wait()` because `waitpid(-1)`
    /// reaps *any* child, stealing the exit status before Rust can collect
    /// it. The result is ECHILD errors in `BrowserManager::has_process_exited()`
    /// and `ChromeProcess::kill()`, which can leave the daemon in a broken
    /// state or cause hangs on certain Linux configurations.
    ///
    /// The fix uses the existing 500ms drain interval to call
    /// `has_process_exited()` (which delegates to `Child::try_wait()`)
    /// for targeted, race-free zombie detection.
    #[test]
    fn test_no_waitpid_minus_one_in_daemon() {
        let source = include_str!("daemon.rs");
        // Only check production code (everything before `#[cfg(test)]`)
        let production_code = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            !production_code.contains("waitpid(-1"),
            "daemon.rs production code must not call waitpid(-1, ...). \
             Use Child::try_wait() via has_process_exited() instead. \
             See issue #1035."
        );
    }

    /// Verify that `Child::try_wait()` correctly detects a crashed child
    /// without needing a global SIGCHLD handler or `waitpid(-1)`.
    /// This is what `has_process_exited()` uses in the fixed code.
    #[cfg(unix)]
    #[test]
    fn test_child_try_wait_detects_exit_without_sigchld_handler() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 42"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn child");

        // Poll to a deadline rather than assuming a fixed 200ms is enough. On a
        // loaded machine (a full parallel test run plus a build) it is not, and
        // this failed spuriously. The point of the test is that `try_wait`
        // reaps without a `waitpid(-1)` handler, not how fast the child exits.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut reaped = child.try_wait();
        while matches!(reaped, Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            reaped = child.try_wait();
        }

        match reaped {
            Ok(Some(status)) => {
                assert!(
                    !status.success(),
                    "child exited with code 42, should not be success"
                );
            }
            Ok(None) => panic!("try_wait() returned None but child should have exited"),
            Err(e) => panic!("try_wait() should succeed without waitpid(-1): {}", e),
        }
    }

    /// Regression test for #1101: idle timeout must fire even while the
    /// drain interval ticks every 500 ms.  The bug was that `sleep_future`
    /// was created **inside** the loop, so each drain tick dropped the
    /// in-progress sleep and replaced it with a fresh one – the timer
    /// could never reach its deadline.
    #[tokio::test]
    async fn test_idle_timeout_fires_despite_drain_interval() {
        use tokio::sync::mpsc;

        let idle_timeout_ms: u64 = 1000;
        let mut drain_interval = tokio::time::interval(Duration::from_millis(500));
        drain_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let (_reset_tx, mut reset_rx) = mpsc::channel::<()>(64);

        let start = tokio::time::Instant::now();

        let exited = tokio::time::timeout(Duration::from_secs(5), async {
            let mut idle_sleep_pin = Some(Box::pin(tokio::time::sleep(Duration::from_millis(
                idle_timeout_ms,
            ))));

            loop {
                tokio::select! {
                    _ = drain_interval.tick() => {}
                    _ = async {
                        match idle_sleep_pin {
                            Some(ref mut s) => s.as_mut().await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        break;
                    }
                    _ = reset_rx.recv() => {
                        idle_sleep_pin = Some(Box::pin(
                            tokio::time::sleep(Duration::from_millis(idle_timeout_ms)),
                        ));
                        continue;
                    }
                }
            }
        })
        .await;

        let elapsed = start.elapsed();

        assert!(
            exited.is_ok(),
            "idle timeout never fired – loop ran for >5 s (bug #1101)"
        );
        assert!(
            elapsed < Duration::from_millis(idle_timeout_ms + 500),
            "idle timeout took too long: {:?} (expected ~{} ms)",
            elapsed,
            idle_timeout_ms,
        );
    }

    /// Verify that `ChromeProcess::has_exited()` (which uses `Child::try_wait()`)
    /// correctly detects a killed child, the same way the drain interval does
    /// in the fixed daemon code. This ensures crash detection works without
    /// a SIGCHLD handler.
    #[cfg(unix)]
    #[test]
    fn test_has_exited_detects_killed_process() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn child");

        // Process should be running
        match child.try_wait() {
            Ok(None) => {} // expected
            other => panic!("expected Ok(None) for running process, got {:?}", other),
        }

        // Kill it (simulates Chrome crash)
        child.kill().expect("failed to kill child");
        std::thread::sleep(std::time::Duration::from_millis(100));

        // try_wait should detect the exit
        match child.try_wait() {
            Ok(Some(_)) => {} // expected: detected the crash
            other => panic!(
                "expected Ok(Some(_)) after kill, got {:?}. \
                 Crash detection via try_wait() must work for the drain \
                 interval fix (issue #1035) to function correctly.",
                other
            ),
        }
    }
}
