//! Reading files that belong to other apps without hanging.
//!
//! On macOS a file another app wrote (Chrome's user-data dir, ChooseBrowser's
//! rules in its group container) is guarded while the console is locked, or
//! while a consent prompt is waiting: the kernel makes `open(2)` of it fail
//! with `EINTR` after about five seconds, again on every attempt. `std::fs`
//! retries `EINTR` forever, so one such read froze every chrome-use command for as
//! long as the screen stayed locked (#944).
//!
//! These files are optional inputs, so a refusal is treated like "file
//! unavailable":
//!
//! - While the console is locked (`IOConsoleLocked`), a guarded file is not
//!   opened at all: the answer is known, so no time is spent on it. Guarded
//!   means inside another app's data (`~/Library/Application Support/<app>`,
//!   `Group Containers`, `Containers`); files other programs put there,
//!   such as `NativeMessagingHosts` manifests, stay readable and are read.
//! - Otherwise one non-retrying open runs on a helper thread with a short
//!   deadline for the caller, and a per-process memory that the location is
//!   blocked makes the next read fail at once. The memory expires after
//!   [`BLOCK_TTL`], is cleared by the first read that succeeds, and is dropped
//!   when the console unlocks. While one helper thread is still stuck in
//!   `open` for a location no second one is started there, and a stuck one ends
//!   by itself when the kernel returns `EINTR`, so threads never pile up in a
//!   long-running daemon.
//! - A few small files that only say who is who (Chrome's `Local State`,
//!   ChooseBrowser's `rules.json`) are copied to `~/.chrome-use/foreign-copies`
//!   whenever a live read succeeds, and [`read_to_string_or_saved`] serves that
//!   copy when the live read is refused. Only identity lookups use it: a copy
//!   never decides whether something is open, installed or enabled, and it is
//!   never served when the live read works.
//!
//! The first refusal in a process prints one note on stderr (never stdout, so
//! JSON output stays clean) saying why, what to do, and when a saved copy was
//! used, from when.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// How long a caller waits for one read before treating the file as blocked.
/// An unguarded open of a local file takes microseconds; a guarded one on a
/// locked Mac takes about five seconds and then fails.
pub const DEADLINE: Duration = Duration::from_millis(1500);

/// How long a location stays known-blocked after a refusal before it is tried
/// again.
pub const BLOCK_TTL: Duration = Duration::from_secs(30);

/// Files whose last good copy is kept: small, and they only name profiles
/// and rules. Preferences are left out on purpose: they decide extension
/// state, change constantly and exist once per profile.
const SAVED_NAMES: &[&str] = &["Local State", "rules.json"];

/// Larger files are not copied.
const SAVED_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Why a foreign file could not be read.
#[derive(Debug)]
pub enum ForeignReadError {
    /// macOS refused the open (`EINTR`), it did not finish within the
    /// deadline, or the console is locked and the file is guarded.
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

/// Whether the console is locked right now.
type LockProbe = dyn Fn() -> bool + Send + Sync;

/// Whether a path exists, without opening it (`lstat` is answered while
/// the console is locked).
type ExistsProbe = dyn Fn(&Path) -> bool + Send + Sync;

#[derive(Default)]
struct KeyState {
    /// Known-blocked until then.
    blocked_until: Option<Instant>,
    /// A helper thread outlived the deadline and has not returned yet.
    stuck: bool,
}

struct Reader {
    opener: Arc<Opener>,
    locked: Arc<LockProbe>,
    exists: Arc<ExistsProbe>,
    deadline: Duration,
    ttl: Duration,
    state: Arc<Mutex<HashMap<PathBuf, KeyState>>>,
    /// The console was locked at the last look; an unlock drops every block.
    was_locked: AtomicBool,
    /// Where last good copies live; `None` keeps none.
    saved_dir: Option<PathBuf>,
    /// Copies this process already brought up to date.
    saved_fresh: Mutex<HashMap<PathBuf, u64>>,
    /// Print the one stderr note on the first refusal (the process reader only).
    note: bool,
    noted: AtomicBool,
}

impl Reader {
    fn new(opener: Arc<Opener>, deadline: Duration, ttl: Duration, note: bool) -> Self {
        Reader {
            opener,
            locked: Arc::new(|| false),
            exists: Arc::new(|_| true),
            deadline,
            ttl,
            state: Arc::new(Mutex::new(HashMap::new())),
            was_locked: AtomicBool::new(false),
            saved_dir: None,
            saved_fresh: Mutex::new(HashMap::new()),
            note,
            noted: AtomicBool::new(false),
        }
    }

    fn with_lock_probe(mut self, locked: Arc<LockProbe>) -> Self {
        self.locked = locked;
        self
    }

    fn with_exists_probe(mut self, exists: Arc<ExistsProbe>) -> Self {
        self.exists = exists;
        self
    }

    fn with_saved_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.saved_dir = dir;
        self
    }

    fn lock(
        state: &Mutex<HashMap<PathBuf, KeyState>>,
    ) -> std::sync::MutexGuard<'_, HashMap<PathBuf, KeyState>> {
        state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the console is locked; on the way from locked to unlocked
    /// every remembered refusal is dropped, so the first read after an
    /// unlock goes to the file instead of waiting out the TTL.
    fn console_locked(&self) -> bool {
        let locked = (self.locked)();
        if !locked && self.was_locked.swap(false, Ordering::Relaxed) {
            for entry in Self::lock(&self.state).values_mut() {
                entry.blocked_until = None;
            }
        } else if locked {
            self.was_locked.store(true, Ordering::Relaxed);
        }
        locked
    }

    fn is_blocked(&self, path: &Path) -> bool {
        if guarded(path) && self.console_locked() && (self.exists)(path) {
            return true;
        }
        let key = block_key(path);
        let state = Self::lock(&self.state);
        state
            .get(&key)
            .is_some_and(|s| s.stuck || s.blocked_until.is_some_and(|until| Instant::now() < until))
    }

    /// The live file, or why not. Never a saved copy.
    fn read(&self, path: &Path) -> Result<Vec<u8>, ForeignReadError> {
        let result = self.read_live(path);
        match &result {
            Ok(bytes) => self.save_copy(path, bytes),
            Err(e) if e.is_blocked() => self.refused(path, None),
            Err(e) => self.forget_copy_if_gone(path, e),
        }
        result
    }

    /// [`Reader::read`], falling back to the last good copy when (and only
    /// when) macOS refused the live read.
    fn read_or_saved(&self, path: &Path) -> Result<Vec<u8>, ForeignReadError> {
        self.read_or_saved_at(path).map(|(bytes, _)| bytes)
    }

    /// [`Reader::read_or_saved`], with when the copy was saved if one was used.
    fn read_or_saved_at(
        &self,
        path: &Path,
    ) -> Result<(Vec<u8>, Option<SystemTime>), ForeignReadError> {
        let result = self.read_live(path);
        match result {
            Ok(bytes) => {
                self.save_copy(path, &bytes);
                Ok((bytes, None))
            }
            Err(e) if e.is_blocked() => match self.load_copy(path) {
                Some((bytes, saved_at)) => {
                    self.refused(path, Some(saved_at));
                    Ok((bytes, Some(saved_at)))
                }
                None => {
                    self.refused(path, None);
                    Err(e)
                }
            },
            Err(e) => {
                self.forget_copy_if_gone(path, &e);
                Err(e)
            }
        }
    }

    /// A file that is gone is gone: its copy must not answer for it later.
    fn forget_copy_if_gone(&self, path: &Path, error: &ForeignReadError) {
        if matches!(error, ForeignReadError::Io(e) if e.kind() == io::ErrorKind::NotFound) {
            if let Some(copy) = self.copy_path(path) {
                let _ = std::fs::remove_file(copy);
            }
        }
    }

    fn read_live(&self, path: &Path) -> Result<Vec<u8>, ForeignReadError> {
        let key = block_key(path);
        if guarded(path) && self.console_locked() && !(self.exists)(path) {
            // Missing is an answer even while locked: not a refusal, no note.
            return Err(ForeignReadError::Io(io::Error::from(
                io::ErrorKind::NotFound,
            )));
        }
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
            Ok(result) => finish(result),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut state = Self::lock(&self.state);
                // The helper may have finished between the timeout and this
                // lock; then its result counts and nothing is stuck.
                if let Ok(result) = rx.try_recv() {
                    drop(state);
                    return finish(result);
                }
                let entry = state.entry(key).or_default();
                entry.stuck = true;
                entry.blocked_until = Some(Instant::now() + self.ttl);
                Err(ForeignReadError::Blocked)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ForeignReadError::Io(
                io::Error::other("foreign file reader thread ended without a result"),
            )),
        }
    }

    fn copy_path(&self, path: &Path) -> Option<PathBuf> {
        let dir = self.saved_dir.as_ref()?;
        let name = path.file_name()?.to_str()?;
        if !SAVED_NAMES.contains(&name) || !guarded(path) {
            return None;
        }
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
        Some(dir.join(format!("{}.copy", hex::encode(&digest[..16]))))
    }

    /// Keep `bytes` as the last good copy of `path`. Written owner-only and
    /// atomically (temp file, then rename), and only when the content changed;
    /// an unchanged copy just has its time moved to now, so the note can say
    /// when the copy was last known to be current. Best effort: a failure
    /// only means no copy next time.
    fn save_copy(&self, path: &Path, bytes: &[u8]) {
        if bytes.len() > SAVED_MAX_BYTES {
            return;
        }
        let Some(copy) = self.copy_path(path) else {
            return;
        };
        let fingerprint = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            bytes.hash(&mut h);
            h.finish()
        };
        let mut fresh = self.saved_fresh.lock().unwrap_or_else(|p| p.into_inner());
        if fresh.get(&copy) == Some(&fingerprint) {
            return;
        }
        let unchanged = std::fs::read(&copy).is_ok_and(|old| old == bytes);
        let ok = if unchanged {
            std::fs::File::options()
                .write(true)
                .open(&copy)
                .and_then(|f| f.set_modified(SystemTime::now()))
                .is_ok()
        } else {
            write_atomically(&copy, bytes).is_ok()
        };
        if ok {
            fresh.insert(copy, fingerprint);
        }
    }

    fn load_copy(&self, path: &Path) -> Option<(Vec<u8>, SystemTime)> {
        let copy = self.copy_path(path)?;
        let saved_at = std::fs::metadata(&copy).and_then(|m| m.modified()).ok()?;
        let bytes = std::fs::read(&copy).ok()?;
        Some((bytes, saved_at))
    }

    fn refused(&self, path: &Path, saved_at: Option<SystemTime>) {
        if self.note && !self.noted.swap(true, Ordering::Relaxed) {
            // Never panic when stderr is gone (daemon, native host).
            use std::io::Write;
            let _ = writeln!(io::stderr(), "{}", blocked_note(path, saved_at));
        }
    }
}

fn finish(result: io::Result<Vec<u8>>) -> Result<Vec<u8>, ForeignReadError> {
    match result {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(ForeignReadError::Blocked),
        Err(e) => Err(ForeignReadError::Io(e)),
    }
}

/// The one line printed the first time macOS refuses a read in this process.
pub fn blocked_note(path: &Path, saved_at: Option<SystemTime>) -> String {
    let why = format!(
        "note: macOS refused to read {} (the screen is locked, or a privacy prompt is waiting).",
        path.display()
    );
    match saved_at {
        Some(at) => format!(
            "{why} Using the copy chrome-use saved at {}; unlock the Mac (or allow \
             chrome-use access when asked) to read the current file.",
            saved_time(at)
        ),
        None => format!(
            "{why} Unlock the Mac, or allow chrome-use access when asked, then rerun; until \
             then chrome-use continues without that file."
        ),
    }
}

/// Inside another app's data, where macOS refuses opens while the console
/// is locked. `NativeMessagingHosts` manifests sit in Chrome's directory but are
/// written by the programs that install them, and stay readable.
fn guarded(path: &Path) -> bool {
    if path
        .components()
        .any(|c| c.as_os_str() == "NativeMessagingHosts")
    {
        return false;
    }
    app_area(path).is_some()
}

/// `~/Library/{Application Support,Group Containers,Containers}/<app>` for a path
/// inside one.
fn app_area(path: &Path) -> Option<PathBuf> {
    let parts: Vec<Component<'_>> = path.components().collect();
    for i in 0..parts.len() {
        if parts[i].as_os_str() != "Library" || i + 2 >= parts.len() {
            continue;
        }
        let area = parts[i + 1].as_os_str();
        if area == "Application Support" || area == "Group Containers" || area == "Containers" {
            return Some(parts[..=i + 2].iter().collect());
        }
    }
    None
}

/// The location a refusal is remembered for. Every guarded file of one app
/// shares an entry: a refusal costs the deadline once per app, not once per
/// profile file. Anything else (chrome-use's own temp profiles, Linux paths,
/// `NativeMessagingHosts`) is keyed by its own directory, so it never inherits
/// another app's block.
fn block_key(path: &Path) -> PathBuf {
    if guarded(path) {
        if let Some(area) = app_area(path) {
            return area;
        }
    }
    path.parent().unwrap_or(path).to_path_buf()
}

#[cfg(target_os = "macos")]
mod console {
    //! `IOConsoleLocked` on the IORegistry root: true while the login window
    //! covers the session. Works from any process (GUI session, ssh, launchd
    //! agent). IOKit and CoreFoundation are loaded with `dlopen` the first time,
    //! as elsewhere in chrome-use. Any failure reads as "not locked", which
    //! falls back to the deadline path.
    use std::ffi::{c_char, c_void};
    use std::sync::OnceLock;

    type RootEntry = unsafe extern "C" fn(u32) -> u32;
    type CreateProperty =
        unsafe extern "C" fn(u32, *const c_void, *const c_void, u32) -> *const c_void;
    type ObjectRelease = unsafe extern "C" fn(u32) -> i32;
    type StringCreate = unsafe extern "C" fn(*const c_void, *const c_char, u32) -> *const c_void;
    type TypeOf = unsafe extern "C" fn(*const c_void) -> usize;
    type BooleanType = unsafe extern "C" fn() -> usize;
    type BooleanValue = unsafe extern "C" fn(*const c_void) -> u8;
    type Release = unsafe extern "C" fn(*const c_void);

    struct Api {
        root: RootEntry,
        create: CreateProperty,
        object_release: ObjectRelease,
        type_of: TypeOf,
        boolean_type: BooleanType,
        boolean_value: BooleanValue,
        release: Release,
        /// `CFSTR("IOConsoleLocked")`, kept for the process lifetime.
        key: usize,
    }

    const UTF8: u32 = 0x0800_0100;

    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| {
            // SAFETY: fixed system framework paths and public symbol names
            // with the C signatures declared above. The libraries stay
            // loaded for the process lifetime because the pointers do.
            unsafe {
                let flags = libc::RTLD_LAZY | libc::RTLD_LOCAL;
                let iokit = libc::dlopen(
                    c"/System/Library/Frameworks/IOKit.framework/IOKit".as_ptr(),
                    flags,
                );
                let cf = libc::dlopen(
                    c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation".as_ptr(),
                    flags,
                );
                if iokit.is_null() || cf.is_null() {
                    return None;
                }
                let sym = |lib: *mut c_void, name: &std::ffi::CStr| {
                    let p = libc::dlsym(lib, name.as_ptr());
                    (!p.is_null()).then_some(p)
                };
                let root = sym(iokit, c"IORegistryGetRootEntry")?;
                let create = sym(iokit, c"IORegistryEntryCreateCFProperty")?;
                let object_release = sym(iokit, c"IOObjectRelease")?;
                let string_create = sym(cf, c"CFStringCreateWithCString")?;
                let type_of = sym(cf, c"CFGetTypeID")?;
                let boolean_type = sym(cf, c"CFBooleanGetTypeID")?;
                let boolean_value = sym(cf, c"CFBooleanGetValue")?;
                let release = sym(cf, c"CFRelease")?;
                let string_create: StringCreate = std::mem::transmute(string_create);
                let key = string_create(std::ptr::null(), c"IOConsoleLocked".as_ptr(), UTF8);
                if key.is_null() {
                    return None;
                }
                Some(Api {
                    root: std::mem::transmute::<*mut c_void, RootEntry>(root),
                    create: std::mem::transmute::<*mut c_void, CreateProperty>(create),
                    object_release: std::mem::transmute::<*mut c_void, ObjectRelease>(
                        object_release,
                    ),
                    type_of: std::mem::transmute::<*mut c_void, TypeOf>(type_of),
                    boolean_type: std::mem::transmute::<*mut c_void, BooleanType>(boolean_type),
                    boolean_value: std::mem::transmute::<*mut c_void, BooleanValue>(boolean_value),
                    release: std::mem::transmute::<*mut c_void, Release>(release),
                    key: key as usize,
                })
            }
        })
        .as_ref()
    }

    pub(super) fn locked() -> bool {
        let Some(api) = api() else {
            return false;
        };
        // SAFETY: the pointers have the public signatures above; the root
        // entry and the copied property are released on every path.
        unsafe {
            // kIOMainPortDefault is 0.
            let root = (api.root)(0);
            if root == 0 {
                return false;
            }
            let value = (api.create)(root, api.key as *const c_void, std::ptr::null(), 0);
            (api.object_release)(root);
            if value.is_null() {
                return false;
            }
            let locked =
                (api.type_of)(value) == (api.boolean_type)() && (api.boolean_value)(value) != 0;
            (api.release)(value);
            locked
        }
    }
}

/// Whether the console is locked right now. Always false off macOS.
pub fn console_locked() -> bool {
    #[cfg(target_os = "macos")]
    {
        console::locked()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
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
    READER.get_or_init(|| {
        Reader::new(Arc::new(open_once), DEADLINE, BLOCK_TTL, true)
            .with_lock_probe(Arc::new(console_locked))
            .with_exists_probe(Arc::new(|p: &Path| std::fs::symlink_metadata(p).is_ok()))
            .with_saved_dir(Some(
                crate::connection::config_home().join("foreign-copies"),
            ))
    })
}

/// Read a file owned by another app, giving up after [`DEADLINE`]. Live only.
pub fn read(path: &Path) -> Result<Vec<u8>, ForeignReadError> {
    process_reader().read(path)
}

/// [`read`], as UTF-8 text.
pub fn read_to_string(path: &Path) -> Result<String, ForeignReadError> {
    utf8(read(path)?)
}

/// [`read_to_string`], or the last good copy when macOS refuses the live read
/// (locked screen). For identity lookups only (which profile is which, which
/// rule applies): never use it to decide whether something is open,
/// installed or enabled.
pub fn read_to_string_or_saved(path: &Path) -> Result<String, ForeignReadError> {
    utf8(process_reader().read_or_saved(path)?)
}

/// [`read_to_string_or_saved`], also saying when the copy was saved if the
/// text came from one (`None`: the live file).
pub fn read_to_string_or_saved_at(
    path: &Path,
) -> Result<(String, Option<SystemTime>), ForeignReadError> {
    let (bytes, saved_at) = process_reader().read_or_saved_at(path)?;
    Ok((utf8(bytes)?, saved_at))
}

/// `2026-12-09 23:17:01`, local time.
pub fn saved_time(at: SystemTime) -> String {
    let at: chrono::DateTime<chrono::Local> = at.into();
    at.format("%Y-%m-%d %H:%M:%S").to_string()
}

fn utf8(bytes: Vec<u8>) -> Result<String, ForeignReadError> {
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

/// Write owner-only to a temp file beside `dst`, then rename it over `dst`, so
/// a reader never sees half a copy. The directory is created owner-only.
pub(crate) fn write_atomically(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = dst
        .parent()
        .ok_or_else(|| io::Error::other("no parent directory"))?;
    if !dir.is_dir() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }
    let tmp = dst.with_extension(format!("tmp.{}", std::process::id()));
    let written = write_private(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, dst));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Whether reads under `path`'s location are refused right now: the console is
/// locked and the file is guarded, or a refusal is remembered.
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

    fn locked_flag() -> (Arc<AtomicBool>, Arc<LockProbe>) {
        let flag = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&flag);
        (flag, Arc::new(move || seen.load(Ordering::SeqCst)))
    }

    const HOSTS: &str =
        "/Users/u/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.x.json";

    #[test]
    fn locked_console_skips_guarded_files_without_opening() {
        let (calls, opener) = counting(|_| Ok(b"ok".to_vec()));
        let (flag, probe) = locked_flag();
        flag.store(true, Ordering::SeqCst);
        let r = Reader::new(
            opener,
            Duration::from_secs(5),
            Duration::from_secs(60),
            false,
        )
        .with_lock_probe(probe);
        let started = Instant::now();
        assert!(r.read(Path::new(CHROME)).unwrap_err().is_blocked());
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a guarded file is not opened while locked"
        );
        assert!(r.is_blocked(Path::new(CHROME)));
        // Files other programs put in Chrome's directory, and anything outside
        // another app's data, are still read.
        assert_eq!(r.read(Path::new(HOSTS)).unwrap(), b"ok");
        assert_eq!(r.read(Path::new("/tmp/x/Local State")).unwrap(), b"ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!r.is_blocked(Path::new(HOSTS)));
    }

    #[test]
    fn missing_file_while_locked_is_not_found_and_drops_its_copy() {
        let dir = tempfile::tempdir().unwrap();
        let present = Arc::new(AtomicBool::new(true));
        let p = Arc::clone(&present);
        let (calls, opener) = counting(|_| Ok(b"v1".to_vec()));
        let (flag, probe) = locked_flag();
        let r = Reader::new(opener, DEADLINE, BLOCK_TTL, false)
            .with_lock_probe(probe)
            .with_exists_probe(Arc::new(move |_: &Path| p.load(Ordering::SeqCst)))
            .with_saved_dir(Some(dir.path().to_path_buf()));
        assert_eq!(r.read_or_saved(Path::new(CHROME)).unwrap(), b"v1");
        let copy = r.copy_path(Path::new(CHROME)).unwrap();
        assert!(copy.exists());
        flag.store(true, Ordering::SeqCst);
        present.store(false, Ordering::SeqCst);
        let err = r.read_or_saved(Path::new(CHROME)).unwrap_err();
        assert!(
            matches!(err, ForeignReadError::Io(ref e) if e.kind() == io::ErrorKind::NotFound),
            "{err:?}"
        );
        assert!(!r.is_blocked(Path::new(CHROME)));
        assert!(
            !copy.exists(),
            "a copy never answers for a file that is gone"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!r.noted.load(Ordering::SeqCst));
    }

    #[test]
    fn unlock_drops_remembered_refusals() {
        let fail = Arc::new(AtomicBool::new(true));
        let f = Arc::clone(&fail);
        let (calls, opener) = counting(move |_| {
            if f.load(Ordering::SeqCst) {
                Err(eintr())
            } else {
                Ok(b"{}".to_vec())
            }
        });
        let (flag, probe) = locked_flag();
        let r = Reader::new(
            opener,
            Duration::from_secs(5),
            Duration::from_secs(600),
            false,
        )
        .with_lock_probe(probe);
        assert!(r.read(Path::new(CHROME)).unwrap_err().is_blocked());
        flag.store(true, Ordering::SeqCst);
        assert!(r.is_blocked(Path::new(CHROME)));
        flag.store(false, Ordering::SeqCst);
        fail.store(false, Ordering::SeqCst);
        // Well inside the 600 s TTL, yet the unlock lets the read through.
        assert_eq!(r.read(Path::new(CHROME)).unwrap(), b"{}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn saved_copy_is_served_only_when_refused() {
        let dir = tempfile::tempdir().unwrap();
        let body = Arc::new(Mutex::new(Ok::<&'static [u8], io::ErrorKind>(b"v1")));
        let b = Arc::clone(&body);
        let (calls, opener) = counting(move |_| match *b.lock().unwrap() {
            Ok(v) => Ok(v.to_vec()),
            Err(kind) => Err(io::Error::from(kind)),
        });
        let (flag, probe) = locked_flag();
        let r = Reader::new(
            opener,
            Duration::from_secs(5),
            Duration::from_secs(60),
            false,
        )
        .with_lock_probe(probe)
        .with_saved_dir(Some(dir.path().join("copies")));

        // A live read keeps a copy, owner-only.
        assert_eq!(r.read_or_saved(Path::new(CHROME)).unwrap(), b"v1");
        let copy = r.copy_path(Path::new(CHROME)).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"v1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // A newer live read replaces it.
        *body.lock().unwrap() = Ok(b"v2");
        assert_eq!(r.read_or_saved(Path::new(CHROME)).unwrap(), b"v2");
        assert_eq!(std::fs::read(&copy).unwrap(), b"v2");

        // Locked: the copy stands in, without opening the file; the live-only
        // read still says refused.
        flag.store(true, Ordering::SeqCst);
        let before = calls.load(Ordering::SeqCst);
        assert_eq!(r.read_or_saved(Path::new(CHROME)).unwrap(), b"v2");
        assert!(r.read(Path::new(CHROME)).unwrap_err().is_blocked());
        assert_eq!(calls.load(Ordering::SeqCst), before);

        // Unlocked and the file is gone: that is the answer, not the copy.
        flag.store(false, Ordering::SeqCst);
        *body.lock().unwrap() = Err(io::ErrorKind::NotFound);
        let err = r.read_or_saved(Path::new(CHROME)).unwrap_err();
        assert!(!err.is_blocked());

        // Unlocked and readable: always the live bytes, never the copy.
        *body.lock().unwrap() = Ok(b"v3");
        assert_eq!(r.read_or_saved(Path::new(CHROME)).unwrap(), b"v3");
    }

    #[test]
    fn only_small_identity_files_are_copied() {
        let dir = tempfile::tempdir().unwrap();
        let (_, opener) = counting(|_| Ok(b"x".to_vec()));
        let r = Reader::new(opener, DEADLINE, BLOCK_TTL, false)
            .with_saved_dir(Some(dir.path().to_path_buf()));
        let prefs = "/Users/u/Library/Application Support/Google/Chrome/Default/Preferences";
        assert!(r.copy_path(Path::new(prefs)).is_none());
        assert!(r.copy_path(Path::new("/tmp/x/Local State")).is_none());
        assert!(r.copy_path(Path::new(CHROME)).is_some());
        let rules = "/Users/u/Library/Group Containers/6ZPXG4KVVS.com.choosebrowser/rules.json";
        assert!(r.copy_path(Path::new(rules)).is_some());
        r.read(Path::new(prefs)).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn note_names_the_saved_copy_time() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let note = blocked_note(Path::new(CHROME), Some(at));
        assert!(note.contains("macOS refused to read"), "{note}");
        assert!(
            note.contains("Using the copy chrome-use saved at"),
            "{note}"
        );
        assert!(!blocked_note(Path::new(CHROME), None).contains("Using the copy"));
    }

    #[test]
    fn native_messaging_hosts_are_not_guarded() {
        assert!(!guarded(Path::new(HOSTS)));
        assert!(guarded(Path::new(CHROME)));
        assert_eq!(
            block_key(Path::new(HOSTS)),
            PathBuf::from(
                "/Users/u/Library/Application Support/Google/Chrome/NativeMessagingHosts"
            )
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn console_probe_answers_without_panicking() {
        let _ = console_locked();
    }
}
