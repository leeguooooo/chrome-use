//! Reading files that belong to other apps without hanging.
//!
//! On macOS a file in another app's data (Chrome's user-data dir, ChooseBrowser's
//! rules in its group container) can be guarded by a privacy check. While the
//! console is locked, or while a consent prompt is waiting, the kernel makes
//! `open(2)` of such a file fail with `EINTR` after about five seconds, again
//! on every attempt. `std::fs` retries `EINTR` forever, so one such read froze every
//! chrome-use command for as long as the screen stayed locked (#944).
//!
//! These files are optional inputs, so a refusal is treated like "file
//! unavailable": one non-retrying open on a helper thread, a short deadline for
//! the caller, and a per-process memory that the location is blocked so the
//! next read fails at once instead of paying the deadline again. The memory
//! expires after [`BLOCK_TTL`] (the daemon lives across unlocks) and is
//! cleared by the first read that succeeds. While one helper thread is still
//! stuck in `open` for a location no second one is started there, and a
//! stuck one ends by itself when the kernel returns `EINTR`, so threads never pile
//! up in a long-running daemon.
//!
//! The first refusal in a process prints one note on stderr (never stdout, so
//! JSON output stays clean) saying why and what to do.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long a caller waits for one read before treating the file as blocked.
/// An unguarded open of a local file takes microseconds; a guarded one on a
/// locked Mac takes about five seconds and then fails.
pub const DEADLINE: Duration = Duration::from_millis(1500);

/// How long a location stays known-blocked after a refusal before it is tried
/// again.
pub const BLOCK_TTL: Duration = Duration::from_secs(30);

/// Why a foreign file could not be read.
#[derive(Debug)]
pub enum ForeignReadError {
    /// macOS refused the open (`EINTR`) or it did not finish within the
    /// deadline: the screen is locked or a privacy prompt is pending.
    Blocked,
    /// An ordinary failure (missing file, permission denied, invalid UTF-8).
    /// Never remembered.
    Io(io::Error),
}

impl ForeignReadError {
    pub fn is_blocked(&self) -> bool {
        matches!(self, ForeignReadError::Blocked)
    }
}

impl fmt::Display for ForeignReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ForeignReadError::Blocked => f.write_str(
                "macOS refused the read (the screen is locked or a privacy prompt is pending)",
            ),
            ForeignReadError::Io(e) => e.fmt(f),
        }
    }
}

/// Reads one file in a single attempt: no `EINTR` retry anywhere.
type Opener = dyn Fn(&Path) -> io::Result<Vec<u8>> + Send + Sync;

#[derive(Default)]
struct KeyState {
    /// Known-blocked until then.
    blocked_until: Option<Instant>,
    /// A helper thread outlived the deadline and has not returned yet.
    stuck: bool,
}

struct Reader {
    opener: Arc<Opener>,
    deadline: Duration,
    ttl: Duration,
    state: Arc<Mutex<HashMap<PathBuf, KeyState>>>,
    /// Print the one stderr note on the first refusal (the process reader only).
    note: bool,
    noted: AtomicBool,
}

impl Reader {
    fn new(opener: Arc<Opener>, deadline: Duration, ttl: Duration, note: bool) -> Self {
        Reader {
            opener,
            deadline,
            ttl,
            state: Arc::new(Mutex::new(HashMap::new())),
            note,
            noted: AtomicBool::new(false),
        }
    }

    fn lock(
        state: &Mutex<HashMap<PathBuf, KeyState>>,
    ) -> std::sync::MutexGuard<'_, HashMap<PathBuf, KeyState>> {
        state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn is_blocked(&self, path: &Path) -> bool {
        let key = block_key(path);
        let state = Self::lock(&self.state);
        state
            .get(&key)
            .is_some_and(|s| s.stuck || s.blocked_until.is_some_and(|until| Instant::now() < until))
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, ForeignReadError> {
        let key = block_key(path);
        if self.is_blocked(path) {
            return Err(ForeignReadError::Blocked);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let opener = Arc::clone(&self.opener);
        let state = Arc::clone(&self.state);
        let ttl = self.ttl;
        let thread_key = key.clone();
        let owned = path.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("foreign-read".into())
            .spawn(move || {
                let result = opener(&owned);
                let mut state = Self::lock(&state);
                let entry = state.entry(thread_key).or_default();
                entry.stuck = false;
                match &result {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        entry.blocked_until = Some(Instant::now() + ttl);
                    }
                    Ok(_) => entry.blocked_until = None,
                    Err(_) => {}
                }
                // Sent under the lock (the channel has room, so this never
                // blocks): a caller that timed out checks for it under the
                // same lock before marking the location stuck. The caller may
                // have given up; then the bytes (the file is already closed)
                // are simply dropped.
                let _ = tx.send(result);
            });
        if let Err(e) = spawned {
            return Err(ForeignReadError::Io(e));
        }
        match rx.recv_timeout(self.deadline) {
            Ok(result) => self.finish(path, result),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut state = Self::lock(&self.state);
                // The helper may have finished between the timeout and this
                // lock; then its result counts and nothing is stuck.
                if let Ok(result) = rx.try_recv() {
                    drop(state);
                    return self.finish(path, result);
                }
                let entry = state.entry(key).or_default();
                entry.stuck = true;
                entry.blocked_until = Some(Instant::now() + self.ttl);
                drop(state);
                self.refused(path);
                Err(ForeignReadError::Blocked)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ForeignReadError::Io(
                io::Error::other("foreign file reader thread ended without a result"),
            )),
        }
    }

    fn finish(
        &self,
        path: &Path,
        result: io::Result<Vec<u8>>,
    ) -> Result<Vec<u8>, ForeignReadError> {
        match result {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                self.refused(path);
                Err(ForeignReadError::Blocked)
            }
            Err(e) => Err(ForeignReadError::Io(e)),
        }
    }

    fn refused(&self, path: &Path) {
        if self.note && !self.noted.swap(true, Ordering::Relaxed) {
            // Never panic when stderr is gone (daemon, native host).
            use std::io::Write;
            let _ = writeln!(io::stderr(), "{}", blocked_note(path));
        }
    }
}

/// The one line printed the first time macOS refuses a read in this process.
pub fn blocked_note(path: &Path) -> String {
    format!(
        "note: macOS refused to read {} (the screen is locked, or a privacy prompt is waiting). \
         Unlock the Mac, or allow chrome-use access when asked, then rerun; until then \
         chrome-use continues without that file.",
        path.display()
    )
}

/// The location a refusal is remembered for. macOS guards other apps' data
/// per app, so every file under `~/Library/Application Support/<app>`,
/// `~/Library/Group Containers/<group>` or `~/Library/Containers/<app>` shares
/// one entry: a locked Mac costs the deadline once per app, not once per
/// profile file. Anything else (chrome-use's own temp profiles, Linux paths)
/// is keyed by its own directory, so it never inherits another app's block.
fn block_key(path: &Path) -> PathBuf {
    let parts: Vec<Component<'_>> = path.components().collect();
    for i in 0..parts.len() {
        if parts[i].as_os_str() != "Library" || i + 2 >= parts.len() {
            continue;
        }
        let area = parts[i + 1].as_os_str();
        if area == "Application Support" || area == "Group Containers" || area == "Containers" {
            return parts[..=i + 2].iter().collect();
        }
    }
    path.parent().unwrap_or(path).to_path_buf()
}

#[cfg(unix)]
fn open_once(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))?;
    // One open(2) with no EINTR loop: std's File::open retries EINTR forever.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // Owns the descriptor from here on and closes it on every return path.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // File::read is one read(2); an EINTR comes back as Interrupted and
        // is not retried (read_to_end would retry it).
        match file.read(&mut buf)? {
            0 => return Ok(out),
            n => out.extend_from_slice(&buf[..n]),
        }
    }
}

#[cfg(not(unix))]
fn open_once(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

fn process_reader() -> &'static Reader {
    static READER: OnceLock<Reader> = OnceLock::new();
    READER.get_or_init(|| Reader::new(Arc::new(open_once), DEADLINE, BLOCK_TTL, true))
}

/// Read a file owned by another app, giving up after [`DEADLINE`].
pub fn read(path: &Path) -> Result<Vec<u8>, ForeignReadError> {
    process_reader().read(path)
}

/// [`read`], as UTF-8 text.
pub fn read_to_string(path: &Path) -> Result<String, ForeignReadError> {
    let bytes = read(path)?;
    String::from_utf8(bytes)
        .map_err(|e| ForeignReadError::Io(io::Error::new(io::ErrorKind::InvalidData, e)))
}

/// Copy a file owned by another app to `dst` (which is ours). `std::fs::copy`
/// opens the source with the retrying open, so it would hang the same way.
pub fn copy(src: &Path, dst: &Path) -> Result<u64, ForeignReadError> {
    let bytes = read(src)?;
    write_private(dst, &bytes).map_err(ForeignReadError::Io)?;
    Ok(bytes.len() as u64)
}

/// Copies hold cookies and profile state: owner-only, like the sources.
fn write_private(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(dst)?.write_all(bytes)
}

/// Whether reads under `path`'s location are currently known to be refused.
pub fn is_blocked(path: &Path) -> bool {
    process_reader().is_blocked(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn counting(
        f: impl Fn(&Path) -> io::Result<Vec<u8>> + Send + Sync + 'static,
    ) -> (Arc<AtomicUsize>, Arc<Opener>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let opener: Arc<Opener> = Arc::new(move |p: &Path| {
            seen.fetch_add(1, Ordering::SeqCst);
            f(p)
        });
        (calls, opener)
    }

    fn eintr() -> io::Error {
        io::Error::from(io::ErrorKind::Interrupted)
    }

    const CHROME: &str = "/Users/u/Library/Application Support/Google/Chrome/Local State";

    #[test]
    fn eintr_is_one_attempt_then_blocked_and_remembered() {
        let (calls, opener) = counting(|_| Err(eintr()));
        let r = Reader::new(
            opener,
            Duration::from_secs(5),
            Duration::from_secs(60),
            false,
        );
        let err = r.read(Path::new(CHROME)).unwrap_err();
        assert!(err.is_blocked());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry loop on EINTR");
        // Same app, other file: fails fast without another open.
        let started = Instant::now();
        let other = "/Users/u/Library/Application Support/Google/Chrome/Default/Preferences";
        assert!(r.read(Path::new(other)).unwrap_err().is_blocked());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "blocked location is cached"
        );
        assert!(r.is_blocked(Path::new(other)));
    }

    #[test]
    fn deadline_is_honoured_and_stuck_open_is_not_repeated() {
        let (calls, opener) = counting(|_| {
            std::thread::sleep(Duration::from_millis(3000));
            Err(eintr())
        });
        let r = Reader::new(
            opener,
            Duration::from_millis(100),
            Duration::from_secs(60),
            false,
        );
        let started = Instant::now();
        assert!(r.read(Path::new(CHROME)).unwrap_err().is_blocked());
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(100), "{waited:?}");
        assert!(
            waited < Duration::from_millis(2000),
            "caller must not wait for the open: {waited:?}"
        );
        // While the first helper is still in open(2), a second read neither
        // waits nor starts another thread.
        let started = Instant::now();
        assert!(r.read(Path::new(CHROME)).unwrap_err().is_blocked());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn block_expires_after_ttl_and_success_clears_it() {
        let fail = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&fail);
        let (calls, opener) = counting(move |_| {
            if flag.load(Ordering::SeqCst) {
                Err(eintr())
            } else {
                Ok(b"{}".to_vec())
            }
        });
        let r = Reader::new(
            opener,
            Duration::from_secs(5),
            Duration::from_millis(50),
            false,
        );
        assert!(r.read(Path::new(CHROME)).unwrap_err().is_blocked());
        std::thread::sleep(Duration::from_millis(80));
        fail.store(false, Ordering::SeqCst);
        assert_eq!(r.read(Path::new(CHROME)).unwrap(), b"{}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!r.is_blocked(Path::new(CHROME)));
    }

    #[test]
    fn ordinary_errors_are_not_cached() {
        let (calls, opener) = counting(|_| Err(io::Error::from(io::ErrorKind::NotFound)));
        let r = Reader::new(
            opener,
            Duration::from_secs(5),
            Duration::from_secs(60),
            false,
        );
        for _ in 0..3 {
            let err = r.read(Path::new(CHROME)).unwrap_err();
            assert!(!err.is_blocked());
            assert!(
                matches!(err, ForeignReadError::Io(ref e) if e.kind() == io::ErrorKind::NotFound)
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(!r.is_blocked(Path::new(CHROME)));
    }

    #[test]
    fn block_is_per_app_not_global() {
        let (calls, opener) = counting(|p| {
            if p.to_string_lossy().contains("choosebrowser") {
                Err(eintr())
            } else {
                Ok(b"ok".to_vec())
            }
        });
        let r = Reader::new(
            opener,
            Duration::from_secs(5),
            Duration::from_secs(60),
            false,
        );
        let rules = "/Users/u/Library/Group Containers/6ZPXG4KVVS.com.choosebrowser/rules.json";
        assert!(r.read(Path::new(rules)).unwrap_err().is_blocked());
        assert_eq!(r.read(Path::new(CHROME)).unwrap(), b"ok");
        assert_eq!(
            r.read(Path::new("/tmp/chrome-use-profile-x/Local State"))
                .unwrap(),
            b"ok"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn block_keys() {
        assert_eq!(
            block_key(Path::new(CHROME)),
            PathBuf::from("/Users/u/Library/Application Support/Google")
        );
        assert_eq!(
            block_key(Path::new(
                "/Users/u/Library/Containers/com.choosebrowser.app/Data/Library/Application Support/ChooseBrowser/rules.json"
            )),
            PathBuf::from("/Users/u/Library/Containers/com.choosebrowser.app")
        );
        assert_eq!(
            block_key(Path::new("/tmp/x/Local State")),
            PathBuf::from("/tmp/x")
        );
    }

    /// A FIFO with no writer makes the real open(2) block, as a guarded file
    /// does on a locked Mac: the caller still returns at the deadline.
    #[cfg(unix)]
    #[test]
    fn real_opener_stuck_in_open_returns_at_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("Local State");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let r = Reader::new(
            Arc::new(open_once),
            Duration::from_millis(200),
            Duration::from_secs(60),
            false,
        );
        let started = Instant::now();
        assert!(r.read(&fifo).unwrap_err().is_blocked());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert!(r.is_blocked(&fifo));
        // Release the helper thread: a writer completes its open, and
        // closing the writer gives it EOF.
        drop(std::fs::OpenOptions::new().write(true).open(&fifo).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while r.is_blocked(&fifo) && Instant::now() < deadline {
            // Still within the TTL, but no longer stuck: the success cleared it.
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!r.is_blocked(&fifo), "a finished open clears the block");
    }

    #[cfg(unix)]
    #[test]
    fn copy_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Cookies");
        std::fs::write(&src, b"db").unwrap();
        let dst = dir.path().join("copy");
        let r = Reader::new(Arc::new(open_once), DEADLINE, BLOCK_TTL, false);
        let bytes = r.read(&src).unwrap();
        write_private(&dst, &bytes).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"db");
        let mode = std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn real_opener_reads_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Local State");
        let body = "x".repeat(200_000);
        std::fs::write(&path, &body).unwrap();
        assert_eq!(open_once(&path).unwrap(), body.as_bytes());
        assert_eq!(
            open_once(&dir.path().join("missing")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
