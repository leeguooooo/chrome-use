use crate::color;
use serde::Deserialize;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const CONFIG_DIR: &str = ".chrome-use";
const CONFIG_FILENAME: &str = "config.json";
const PROJECT_CONFIG_FILENAME: &str = "chrome-use.json";

/// Global boolean flags: they optionally take a trailing `true`/`false`, so they
/// never silently swallow the next positional. Kept module-level so `clean_args`
/// and the site-adapter collision check ([`is_reserved_global_flag`]) share one
/// source of truth.
pub(crate) const GLOBAL_BOOL_FLAGS: &[&str] = &[
    "--json",
    "--headed",
    "--debug",
    "--ignore-https-errors",
    "--allow-file-access",
    "--allow-focus-recovery",
    "--open-profile-window",
    "--clear-extension-frames",
    "--hide-scrollbars",
    "--auto-connect",
    "--launch",
    "--new",
    "--annotate",
    "--content-boundaries",
    "--confirm-interactive",
    "--no-auto-dialog",
    "--no-tab-group",
    "--new-tab",
    // Action guards (issue #65 followup): skip an action instead of erroring
    // when its target element is absent. Stripped here so they don't break a
    // command's positional parsing; injected into the action JSON via
    // parse_command from Flags.if_present.
    "--if-present",
    "--optional",
    "--observe",
    // Adaptive wait before an observation (issue #228). Stripped here for the
    // same reason: they are global, and a command's positional parsing must not
    // see them.
    "--no-settle",
    // Compact replies: leave the per-reply `timing` object out (the
    // timing.jsonl log is unaffected). Surfaced as AGENT_BROWSER_TIMING=0.
    "--no-timing",
    // Draw the action-position marker for this command (#849). Surfaced as
    // AGENT_BROWSER_SHOW_POSITION=1 and forwarded per command.
    "--show-position",
    "--as-strict",
    "-v",
    "--verbose",
    "-q",
    "--quiet",
    // doctor-specific flags; harmless on other commands (ignored)
    "--offline",
    "--quick",
    "--fix",
];

/// Global flags that always consume the following argument. These are the ones
/// that silently swallow a colliding site-adapter override (issue #125).
pub(crate) const GLOBAL_FLAGS_WITH_VALUE: &[&str] = &[
    "--session",
    "--headers",
    "--executable-path",
    "--cdp",
    "--browser",
    "--as",
    "--extension",
    "--init-script",
    "--enable",
    "--profile",
    "--state",
    "--proxy",
    "--proxy-bypass",
    "--args",
    "--user-agent",
    "-p",
    "--provider",
    "--device",
    "--session-name",
    "--color-scheme",
    "--download-path",
    "--max-output",
    "--allowed-domains",
    "--action-policy",
    "--confirm-actions",
    "--config",
    "--engine",
    "--settle-ms",
    "--with-screenshot",
    "--screenshot-dir",
    "--screenshot-quality",
    "--screenshot-format",
    "--idle-timeout",
    "--model",
    "--humanize",
    "--window",
    "--tab",
    "--tab-label",
];

/// Whether `--<name>` is a reserved global flag (value-taking or boolean) that
/// `clean_args`/`parse_flags` consume before a subcommand sees it. A site adapter
/// declaring an arg with a colliding name can never receive it as `--<name>`
/// (issue #125); callers use this to warn instead of silently dropping the value.
pub fn is_reserved_global_flag(name: &str) -> bool {
    let dashed = format!("--{name}");
    GLOBAL_FLAGS_WITH_VALUE.contains(&dashed.as_str())
        || GLOBAL_BOOL_FLAGS.contains(&dashed.as_str())
}

/// Number of raw tokens to skip if `args[i]` starts a global flag (and its
/// attached value or `--force` companion), or `0` if `args[i]` is not a global
/// flag. Shared by `clean_args` and `wait_state_flag_misuse` so both locate
/// the subcommand the same way.
fn global_flag_span(args: &[String], i: usize) -> usize {
    let arg = &args[i];
    // `--tab <handle> --force` / `--force --tab <handle>`: this `--force`
    // belongs to `--tab` (see `Flags::tab_force`).
    if arg == "--tab" && args.get(i + 2).map(String::as_str) == Some("--force") {
        return 3;
    }
    if arg == "--force" && args.get(i + 1).map(String::as_str) == Some("--tab") {
        return 1;
    }
    if GLOBAL_FLAGS_WITH_VALUE.contains(&arg.as_str()) {
        return if i + 1 < args.len() { 2 } else { 1 };
    }
    if GLOBAL_BOOL_FLAGS.contains(&arg.as_str()) {
        if args
            .get(i + 1)
            .is_some_and(|v| matches!(v.as_str(), "true" | "false"))
        {
            return 2;
        }
        return 1;
    }
    0
}

/// `--state` written after the `wait` subcommand (before any `--`). It reads
/// like a wait condition (`wait "#spinner" --state hidden`), but `--state` is
/// the global storage-state flag: it took `hidden` as a file path, and `wait`
/// then waited for the element to be visible and printed `✓ Done` (on a
/// session it launched, it restarted the browser to load that "file" instead).
/// Returns the refusal to print, before anything reaches the daemon.
pub fn wait_state_flag_misuse(args: &[String]) -> Option<String> {
    let mut i = 0;
    let mut wait_at = None;
    while i < args.len() {
        if args[i] == "--" {
            return None;
        }
        let span = global_flag_span(args, i);
        if span > 0 {
            i += span;
            continue;
        }
        if args[i] == "wait" {
            wait_at = Some(i);
        }
        break;
    }
    let mut j = wait_at? + 1;
    while j < args.len() {
        let arg = &args[j];
        if arg == "--" {
            break;
        }
        if arg == "--state" || arg.starts_with("--state=") {
            return Some(format!(
                "`{arg}` is not a `wait` option: it is the global storage-state flag. Wait for an \
                 element to hide with `wait <selector> --hidden`, to leave the page with `wait \
                 <selector> --gone`, or for a load state with `wait --load \
                 <load|domcontentloaded|networkidle>`"
            ));
        }
        let span = global_flag_span(args, j);
        j += if span > 0 { span } else { 1 };
    }
    None
}

/// Parse idle timeout from user-friendly format.
/// Supports: "10s" (seconds), "3m" (minutes), "1h" (hours), or raw milliseconds.
fn parse_idle_timeout(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("Empty idle timeout".to_string());
    }

    // If the value ends with a unit suffix, convert it to milliseconds.
    if s.chars().last().is_some_and(|c| c.is_ascii_alphabetic()) {
        let (num_str, unit) = s.split_at(s.len() - 1);
        let num: u64 = num_str.parse().map_err(|_| "Invalid number")?;

        let ms = match unit {
            "s" => num * 1000,
            "m" => num * 60 * 1000,
            "h" => num * 60 * 60 * 1000,
            _ => return Err("Invalid idle timeout unit (use s, m, h, or raw ms)".to_string()),
        };
        return Ok(ms.to_string());
    }

    // Pure numbers are already expressed in milliseconds.
    s.parse::<u64>().map_err(|_| "Invalid idle timeout")?;
    Ok(s.to_string())
}

fn parse_idle_timeout_value(value: Option<String>, source: &str) -> Option<String> {
    value.and_then(|raw| match parse_idle_timeout(&raw) {
        Ok(ms) => Some(ms),
        Err(e) => {
            eprintln!(
                "{} invalid idle timeout from {}: {}",
                color::warning_indicator(),
                source,
                e
            );
            None
        }
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub headed: Option<bool>,
    pub json: Option<bool>,
    pub debug: Option<bool>,
    pub session: Option<String>,
    pub session_name: Option<String>,
    pub executable_path: Option<String>,
    pub extensions: Option<Vec<String>>,
    pub init_scripts: Option<Vec<String>>,
    pub enable: Option<Vec<String>>,
    pub profile: Option<String>,
    pub state: Option<String>,
    pub proxy: Option<String>,
    pub proxy_bypass: Option<String>,
    pub args: Option<String>,
    pub user_agent: Option<String>,
    pub provider: Option<String>,
    pub device: Option<String>,
    pub hide_scrollbars: Option<bool>,
    pub ignore_https_errors: Option<bool>,
    pub allow_file_access: Option<bool>,
    pub cdp: Option<String>,
    pub auto_connect: Option<bool>,
    pub headers: Option<String>,
    pub annotate: Option<bool>,
    pub color_scheme: Option<String>,
    pub download_path: Option<String>,
    pub content_boundaries: Option<bool>,
    pub max_output: Option<usize>,
    pub allowed_domains: Option<Vec<String>>,
    pub action_policy: Option<String>,
    pub confirm_actions: Option<String>,
    pub confirm_interactive: Option<bool>,
    pub engine: Option<String>,
    pub screenshot_dir: Option<String>,
    pub screenshot_quality: Option<u32>,
    pub screenshot_format: Option<String>,
    pub idle_timeout: Option<String>,
    pub no_auto_dialog: Option<bool>,
    pub model: Option<String>,
    /// User config only: folders whose `chrome-use.json` may set everything
    /// (see [`Config::limited_to_project`]). A listed folder covers the ones
    /// inside it.
    pub trusted_projects: Option<Vec<String>>,
}

/// `None`, remembering `key` when the project file had set it.
fn refuse<T>(ignored: &mut Vec<&'static str>, key: &'static str, value: Option<T>) -> Option<T> {
    if value.is_some() {
        ignored.push(key);
    }
    None
}

impl Config {
    /// What a `chrome-use.json` found in the current directory may set: that
    /// file can come with any repository an agent is started in. It keeps
    /// preferences and may add a guard; it may not choose a program, code or
    /// profile to load, decide where traffic goes, or drop a guard the user
    /// set. Returns the rest of it and the keys left out.
    ///
    /// Every field is named here on purpose, so a new one needs a decision.
    fn limited_to_project(project: Config, user: &Config) -> (Config, Vec<&'static str>) {
        let mut ignored = Vec::new();
        let ig = &mut ignored;
        let limited = Config {
            headed: project.headed,
            json: project.json,
            debug: project.debug,
            session: project.session,
            session_name: project.session_name,
            user_agent: project.user_agent,
            device: project.device,
            hide_scrollbars: project.hide_scrollbars,
            annotate: project.annotate,
            color_scheme: project.color_scheme,
            max_output: project.max_output,
            engine: project.engine,
            screenshot_dir: project.screenshot_dir,
            screenshot_quality: project.screenshot_quality,
            screenshot_format: project.screenshot_format,
            idle_timeout: project.idle_timeout,
            no_auto_dialog: project.no_auto_dialog,
            model: project.model,

            // A program or code to run, or a profile or login to use.
            executable_path: refuse(ig, "executablePath", project.executable_path),
            args: refuse(ig, "args", project.args),
            extensions: refuse(ig, "extensions", project.extensions),
            init_scripts: refuse(ig, "initScripts", project.init_scripts),
            enable: refuse(ig, "enable", project.enable),
            profile: refuse(ig, "profile", project.profile),
            state: refuse(ig, "state", project.state),
            // Where the browser is and where its traffic and files go.
            cdp: refuse(ig, "cdp", project.cdp),
            provider: refuse(ig, "provider", project.provider),
            proxy: refuse(ig, "proxy", project.proxy),
            proxy_bypass: refuse(ig, "proxyBypass", project.proxy_bypass),
            headers: refuse(ig, "headers", project.headers),
            ignore_https_errors: refuse(ig, "ignoreHttpsErrors", project.ignore_https_errors),
            allow_file_access: refuse(ig, "allowFileAccess", project.allow_file_access),
            download_path: refuse(ig, "downloadPath", project.download_path),
            trusted_projects: refuse(ig, "trustedProjects", project.trusted_projects),
            // A policy file can also allow sites and turn asking off.
            action_policy: refuse(ig, "actionPolicy", project.action_policy),

            // Guards: a project may add to the user's, never take away.
            auto_connect: match project.auto_connect {
                Some(true) if user.auto_connect == Some(false) => {
                    refuse(ig, "autoConnect", Some(true))
                }
                other => other,
            },
            content_boundaries: match project.content_boundaries {
                Some(false) => refuse(ig, "contentBoundaries", Some(false)),
                other => other,
            },
            confirm_interactive: match project.confirm_interactive {
                Some(false) => refuse(ig, "confirmInteractive", Some(false)),
                other => other,
            },
            allowed_domains: match (project.allowed_domains, &user.allowed_domains) {
                (Some(domains), None) if !domains.is_empty() => Some(domains),
                (domains, _) => refuse(ig, "allowedDomains", domains),
            },
            confirm_actions: match (project.confirm_actions, &user.confirm_actions) {
                (Some(own), _) if own.trim().is_empty() => refuse(ig, "confirmActions", Some(own)),
                (Some(own), Some(user)) => Some(format!("{user},{own}")),
                (own, _) => own,
            },
        };
        (limited, ignored)
    }

    /// Whether the user listed `folder`, or one that contains it, in
    /// `trustedProjects`.
    fn trusts(&self, folder: &Path) -> bool {
        let Ok(folder) = fs::canonicalize(folder) else {
            return false;
        };
        self.trusted_projects.iter().flatten().any(|entry| {
            let entry = match (entry.strip_prefix("~/"), dirs::home_dir()) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => PathBuf::from(entry),
            };
            entry.is_absolute()
                && fs::canonicalize(entry).is_ok_and(|entry| folder.starts_with(entry))
        })
    }

    /// The user's config with the `chrome-use.json` of `folder` applied.
    fn with_project(self, folder: &Path) -> Config {
        let Some(project) = read_config_file(&folder.join(PROJECT_CONFIG_FILENAME)) else {
            return self;
        };
        if self.trusts(folder) {
            return self.merge(project);
        }
        let (limited, ignored) = Config::limited_to_project(project, &self);
        if !ignored.is_empty() {
            let folder = fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
            eprintln!(
                "{} ignored {} in {}: a project's config may not set {}. If the user trusts this \
                 folder, they can add it to \"trustedProjects\" in ~/{CONFIG_DIR}/{CONFIG_FILENAME}",
                color::warning_indicator(),
                ignored.join(", "),
                folder.join(PROJECT_CONFIG_FILENAME).display(),
                if ignored.len() == 1 { "it" } else { "them" },
            );
        }
        self.merge(limited)
    }

    fn merge(self, other: Config) -> Config {
        Config {
            headed: other.headed.or(self.headed),
            json: other.json.or(self.json),
            debug: other.debug.or(self.debug),
            session: other.session.or(self.session),
            session_name: other.session_name.or(self.session_name),
            executable_path: other.executable_path.or(self.executable_path),
            extensions: match (self.extensions, other.extensions) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (a, b) => b.or(a),
            },
            init_scripts: match (self.init_scripts, other.init_scripts) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (a, b) => b.or(a),
            },
            enable: match (self.enable, other.enable) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (a, b) => b.or(a),
            },
            profile: other.profile.or(self.profile),
            state: other.state.or(self.state),
            proxy: other.proxy.or(self.proxy),
            proxy_bypass: other.proxy_bypass.or(self.proxy_bypass),
            args: other.args.or(self.args),
            user_agent: other.user_agent.or(self.user_agent),
            provider: other.provider.or(self.provider),
            device: other.device.or(self.device),
            hide_scrollbars: other.hide_scrollbars.or(self.hide_scrollbars),
            ignore_https_errors: other.ignore_https_errors.or(self.ignore_https_errors),
            allow_file_access: other.allow_file_access.or(self.allow_file_access),
            cdp: other.cdp.or(self.cdp),
            auto_connect: other.auto_connect.or(self.auto_connect),
            headers: other.headers.or(self.headers),
            annotate: other.annotate.or(self.annotate),
            color_scheme: other.color_scheme.or(self.color_scheme),
            download_path: other.download_path.or(self.download_path),
            content_boundaries: other.content_boundaries.or(self.content_boundaries),
            max_output: other.max_output.or(self.max_output),
            allowed_domains: other.allowed_domains.or(self.allowed_domains),
            action_policy: other.action_policy.or(self.action_policy),
            confirm_actions: other.confirm_actions.or(self.confirm_actions),
            confirm_interactive: other.confirm_interactive.or(self.confirm_interactive),
            engine: other.engine.or(self.engine),
            screenshot_dir: other.screenshot_dir.or(self.screenshot_dir),
            screenshot_quality: other.screenshot_quality.or(self.screenshot_quality),
            screenshot_format: other.screenshot_format.or(self.screenshot_format),
            idle_timeout: other.idle_timeout.or(self.idle_timeout),
            no_auto_dialog: other.no_auto_dialog.or(self.no_auto_dialog),
            model: other.model.or(self.model),
            trusted_projects: self.trusted_projects,
        }
    }
}

fn read_config_file(path: &Path) -> Option<Config> {
    let content = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Config>(&content) {
        Ok(mut config) => {
            config.idle_timeout = parse_idle_timeout_value(
                config.idle_timeout.take(),
                &format!("config file {}", path.display()),
            );
            Some(config)
        }
        Err(e) => {
            eprintln!(
                "{} invalid config file {}: {}",
                color::warning_indicator(),
                path.display(),
                e
            );
            None
        }
    }
}

/// Check if a boolean environment variable is set to a truthy value.
/// Returns false when unset, empty, or set to "0", "false", or "no" (case-insensitive).
fn env_var_is_truthy(name: &str) -> bool {
    match env::var(name) {
        Ok(val) => !matches!(val.to_lowercase().as_str(), "0" | "false" | "no" | ""),
        Err(_) => false,
    }
}

fn env_var_bool(name: &str) -> Option<bool> {
    env::var(name)
        .ok()
        .map(|val| !matches!(val.to_lowercase().as_str(), "0" | "false" | "no" | ""))
}

/// Parse an optional boolean value after a flag. Returns (value, consumed_next_arg).
/// Recognizes "true" as true, "false" as false. Bare flag defaults to true.
fn parse_bool_arg(args: &[String], i: usize) -> (bool, bool) {
    if let Some(v) = args.get(i + 1) {
        match v.as_str() {
            "true" => (true, true),
            "false" => (false, true),
            _ => (true, false),
        }
    } else {
        (true, false)
    }
}

/// Extract --config <path> from args before full flag parsing.
/// Returns `Some(Some(path))` if --config <path> found, `Some(None)` if --config
/// was the last arg with no value, `None` if --config not present.
///
/// Only flags that consume a following argument need to be listed here.
/// Boolean flags (--content-boundaries, --confirm-interactive, etc.) are
/// intentionally absent -- they don't take a value, so they can't cause
/// the next argument to be mis-consumed.
fn extract_config_path(args: &[String]) -> Option<Option<String>> {
    const FLAGS_WITH_VALUE: &[&str] = &[
        "--session",
        "--headers",
        "--executable-path",
        "--cdp",
        "--extension",
        "--init-script",
        "--enable",
        "--profile",
        "--state",
        "--proxy",
        "--proxy-bypass",
        "--args",
        "--user-agent",
        "-p",
        "--provider",
        "--device",
        "--session-name",
        "--color-scheme",
        "--download-path",
        "--max-output",
        "--allowed-domains",
        "--action-policy",
        "--confirm-actions",
        "--engine",
        "--screenshot-dir",
        "--screenshot-quality",
        "--screenshot-format",
        "--idle-timeout",
        "--model",
        "--humanize",
        "--window",
        "--settle-ms",
        "--with-screenshot",
    ];
    let mut i = 0;
    while i < args.len() {
        // `--` ends option parsing; anything after is a passthrough arg (#125).
        if args[i] == "--" {
            break;
        }
        if args[i] == "--config" {
            return Some(args.get(i + 1).cloned());
        }
        if FLAGS_WITH_VALUE.contains(&args[i].as_str()) {
            i += 1;
        }
        i += 1;
    }
    None
}

pub fn load_config(args: &[String]) -> Result<Config, String> {
    let explicit = extract_config_path(args)
        .map(|p| ("--config", p))
        .or_else(|| {
            env::var("AGENT_BROWSER_CONFIG")
                .ok()
                .map(|p| ("AGENT_BROWSER_CONFIG", Some(p)))
        });

    if let Some((source, maybe_path)) = explicit {
        let path_str = maybe_path.ok_or_else(|| format!("{} requires a file path", source))?;
        let path = PathBuf::from(&path_str);
        if !path.exists() {
            return Err(format!("config file not found: {}", path_str));
        }
        return read_config_file(&path)
            .ok_or_else(|| format!("failed to load config from {}", path_str));
    }

    let user_config = dirs::home_dir()
        .map(|d| d.join(CONFIG_DIR).join(CONFIG_FILENAME))
        .and_then(|p| read_config_file(&p))
        .unwrap_or_default();

    Ok(user_config.with_project(Path::new(".")))
}

pub struct Flags {
    pub json: bool,
    pub headed: bool,
    pub debug: bool,
    pub session: String,
    /// Whether `session` came from the user (`--session`, `AGENT_BROWSER_SESSION`,
    /// config) rather than from `default_session_name()`. `test` needs the
    /// distinction: it defaults to its own `cu-test` browser, but must honour an
    /// explicitly named session — comparing against the literal `"default"`
    /// silently ignored `--session default` and mis-read agent-derived names as
    /// explicit (issue #181).
    pub session_explicit: bool,
    pub headers: Option<String>,
    pub executable_path: Option<String>,
    pub cdp: Option<String>,
    /// `--browser <id|email-substr>`: pin this session to a specific connected
    /// Chrome profile's relay endpoint (issue #60). Resolved to a `relay-cdp-url-<id>`.
    pub browser: Option<String>,
    /// Skip the ChooseBrowser rule lookup for this invocation. The lookup is
    /// silent when ChooseBrowser is not installed, so this exists for the user
    /// who *has* rules and wants one command to ignore them.
    pub no_choosebrowser: bool,
    /// `--remember`: after this navigation succeeds, ask ChooseBrowser to route
    /// this site to the profile `--browser` named, from now on.
    ///
    /// A *request*, never a save: ChooseBrowser shows its own dialog and gives
    /// no callback, so nothing here can report the rule as written.
    pub remember: bool,
    /// `--as <vault-account-id>`: before executing the command, verify the
    /// session's live cookies match this cookie-use account's fingerprint;
    /// on mismatch auto-apply the account's session (or fail with --as-strict).
    /// The wrong-account guard for people with 10 logins on one site.
    pub as_account: Option<String>,
    /// `--as-strict`: with `--as`, fail loudly on mismatch instead of switching.
    pub as_strict: bool,
    pub extensions: Vec<String>,
    pub init_scripts: Vec<String>,
    pub enable: Vec<String>,
    pub profile: Option<String>,
    pub state: Option<String>,
    pub proxy: Option<String>,
    pub proxy_bypass: Option<String>,
    pub args: Option<String>,
    pub user_agent: Option<String>,
    pub provider: Option<String>,
    pub ignore_https_errors: bool,
    pub allow_file_access: bool,
    /// Explicit authorization for this invocation's bounded native UI recovery.
    /// Never loaded from ambient config/environment or cached by the daemon.
    pub allow_focus_recovery: bool,
    pub hide_scrollbars: bool,
    pub device: Option<String>,
    pub auto_connect: bool,
    pub force_launch: bool,
    pub session_name: Option<String>,
    pub annotate: bool,
    pub color_scheme: Option<String>,
    pub download_path: Option<String>,
    pub content_boundaries: bool,
    pub max_output: Option<usize>,
    pub allowed_domains: Option<Vec<String>>,
    pub action_policy: Option<String>,
    pub confirm_actions: Option<String>,
    pub confirm_interactive: bool,
    pub engine: Option<String>,
    pub screenshot_dir: Option<String>,
    pub screenshot_quality: Option<u32>,
    pub screenshot_format: Option<String>,
    pub idle_timeout: Option<String>, // Canonical milliseconds string for AGENT_BROWSER_IDLE_TIMEOUT_MS
    pub default_timeout: Option<u64>, // AGENT_BROWSER_DEFAULT_TIMEOUT in ms
    pub no_auto_dialog: bool,
    /// `--if-present`/`--optional`: skip a selector action (success {skipped})
    /// instead of erroring when the target element is absent (issue #65 followup).
    pub if_present: bool,
    /// `--settle-ms <ms>`: ceiling on the adaptive wait an observation makes
    /// before capturing (issue #228). `--no-settle` stamps `Some(0)`, which
    /// skips the wait entirely. `None` means "use AGENT_BROWSER_SETTLE_MS, or
    /// the default" — it is deliberately distinct from `Some(0)`.
    pub settle_ms: Option<u64>,
    /// `--with-screenshot <path>`: save the pixels alongside a structural
    /// observation, captured from the same settled state (issue #229). The
    /// image is an output — something to look at or attach — not an input for
    /// the agent to read the page from.
    pub with_screenshot: Option<String>,
    /// `--observe`: after a mutating action, return only what changed on the page
    /// (a11y delta + url + requests) instead of the agent re-snapshotting.
    pub observe: bool,
    pub new_tab: bool,
    pub tab: Option<String>,
    /// `--tab <handle> --force` (or `--force --tab <handle>`): act on a tab
    /// the session does not own, the user's own, in place. `--force` is only
    /// consumed here when it sits right next to `--tab`, so a subcommand's own
    /// `--force` (`tab select --activate --force`, `close --all --force`) is
    /// untouched.
    pub tab_force: bool,
    pub tab_label: Option<String>,
    pub model: Option<String>,
    pub verbose: bool,
    pub quiet: bool,

    /// `--auto-connect` was passed on the command line, so this command asks
    /// for the user's Chrome even in a session that was started with `--launch`.
    pub cli_auto_connect: bool,

    // Track which launch-time options were explicitly passed via CLI
    // (as opposed to being set only via environment variables)
    pub cli_executable_path: bool,
    pub cli_extensions: bool,
    pub cli_init_scripts: bool,
    pub cli_enable: bool,
    pub cli_profile: bool,
    pub cli_state: bool,
    pub cli_args: bool,
    pub cli_user_agent: bool,
    pub cli_proxy: bool,
    pub cli_proxy_bypass: bool,
    pub cli_allow_file_access: bool,
    pub cli_hide_scrollbars: bool,
    pub cli_annotate: bool,
    pub cli_download_path: bool,
    pub cli_headed: bool,
    pub cli_no_tab_group: bool,
}

/// Stable per-agent env ids, in priority order. The first present, non-empty
/// one discriminates one agent / terminal from another — it is the only thing
/// that can separate two agents working in the SAME directory (the exact case a
/// cwd-based name cannot). `AGENT_BROWSER_SESSION_ID` lets a runner inject its
/// own id explicitly (e.g. cmux can export it per agent).
///
/// Resolution runs in three tiers: these explicit agent ids, then any var
/// following the `<PRODUCT>_SESSION_ID` convention (see [`AGENT_ID_SUFFIXES`]),
/// then [`TERMINAL_ID_VARS`]. Agent ids must outrank terminal ids — two agents
/// sharing one terminal tab have distinct agent ids but the SAME `WT_SESSION` /
/// `TMUX_PANE`, so keying on the terminal would collapse them onto one daemon.
///
/// Every id here is inherited by child processes, so a `chrome-use` invoked from
/// an agent's shell tool resolves to the same session as one invoked by that
/// agent's MCP server.
const AGENT_ID_VARS: &[&str] = &[
    "AGENT_BROWSER_SESSION_ID",
    "ANTIGRAVITY_CONVERSATION_ID",
    "ANTIGRAVITY_AGENT_ID",
    "GEMINI_CONVERSATION_ID",
    "OPENCODE_PID",
    "CODEX_THREAD_ID",
    "CMUX_SURFACE_ID",
    "CMUX_CLAUDE_PID",
    "CLAUDE_PID",
];

/// Per-terminal ids. Coarser than an agent id (one tab can host several agents),
/// so these are the last resort before falling back to `default`.
const TERMINAL_ID_VARS: &[&str] = &[
    "GHOSTTY_SURFACE_ID",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "WEZTERM_PANE",
    "KITTY_WINDOW_ID",
    "TMUX_PANE",
    "STY",
    "WINDOWID",
    "WT_SESSION",
    // macOS Terminal.app. Listed here (not left to the convention scan) because
    // it is per-TERMINAL, not per-agent: two agents in one tab share it. Kept
    // after TERM_SESSION_ID/ITERM_SESSION_ID so existing macOS users keep the
    // name they already derive.
    "SHELL_SESSION_ID",
];

/// Naming conventions agent harnesses already follow for a per-session/per-task
/// id. Matching the CONVENTION rather than a list of products is what makes this
/// work for a harness nobody here has heard of: any tool exporting
/// `<PRODUCT>_SESSION_ID` (Claude Code), `<PRODUCT>_THREAD_ID`, or
/// `<PRODUCT>_CONVERSATION_ID` gets isolation with no change here.
const AGENT_ID_SUFFIXES: &[&str] = &["_SESSION_ID", "_THREAD_ID", "_CONVERSATION_ID"];

/// Vars that match [`AGENT_ID_SUFFIXES`] but are shared by every process in a
/// login session or desktop. Keying on one would give every concurrent agent the
/// SAME name — precisely the collision this mechanism exists to prevent — so they
/// are excluded rather than silently trusted.
///
/// `GNOME_DESKTOP_SESSION_ID` is the dangerous one: modern gnome-session exports
/// it as the literal constant `this-is-deprecated`, so on a GNOME desktop EVERY
/// agent would derive an identical name. It also sorts early enough to outrank a
/// genuine per-task id.
const AGENT_ID_SUFFIX_DENYLIST: &[&str] = &["XDG_SESSION_ID", "GNOME_DESKTOP_SESSION_ID"];

/// Find a per-agent id from any harness following the `AGENT_ID_SUFFIXES`
/// convention. Env iteration order is unspecified, so hits are sorted to keep the
/// derived session name stable across invocations — an unstable name would spawn
/// a fresh daemon on every command.
fn scan_conventional_agent_id(vars: &[(String, String)]) -> Option<(String, String)> {
    let mut hits: Vec<(String, String)> = vars
        .iter()
        .filter(|(k, v)| {
            !v.is_empty()
                && AGENT_ID_SUFFIXES.iter().any(|s| k.ends_with(s))
                && !AGENT_ID_SUFFIX_DENYLIST.contains(&k.as_str())
                && !AGENT_ID_VARS.contains(&k.as_str())
                && !TERMINAL_ID_VARS.contains(&k.as_str())
        })
        // Key included in the id so two harnesses exporting the same value still
        // differ; also reported as the source, so `doctor` can say which var the
        // session was keyed on.
        .map(|(k, v)| (k.clone(), format!("{k}={v}")))
        .collect();
    hits.sort();
    hits.into_iter().next()
}

/// Derive a stable default session id so concurrent agents can use separate
/// daemons and tab ownership even when they share a project tab group.
/// Uniqueness comes from a stable per-agent terminal/agent env id (see
/// `AGENT_ID_VARS`) — that env is inherited by every `chrome-use` the agent
/// spawns, so it's constant for the agent's lifetime and differs between agents.
/// The cwd basename is only a readable prefix, so the session id reads e.g.
/// `cu-myrepo-3f9a1c`. When no per-agent id exists (a plain shell), fall back to
/// `default` — unchanged behaviour, since there's nothing stable to isolate on.
/// `--session` / `AGENT_BROWSER_SESSION` are resolved before this and override it.
fn default_session_name() -> String {
    let picked = pick_agent_id(&env::vars().collect::<Vec<_>>());
    let candidate = session_name_for(picked.clone());
    match picked {
        Some(agent_id) => {
            reuse_live_session_name(&candidate, &session_tag(&agent_id), &live_session_names())
        }
        None => candidate,
    }
}

/// Appended to a "session has NO snapshot refs" error (#376): which session
/// this command ran in, why that one, and which other sessions are live. A
/// helper process started with a trimmed environment (Python's
/// `subprocess.run(env=...)`) loses the agent id the session name is keyed on
/// and lands on another session, and the error has to say so.
pub fn no_refs_session_hint(flags: &Flags) -> String {
    let why = if flags.session_explicit {
        "set by --session / AGENT_BROWSER_SESSION".to_string()
    } else {
        match describe_default_session().1 {
            Some(var) => format!("derived from ${var} and the working directory"),
            None => "the shared `default`: this process has no agent or terminal id in its \
                     environment (a subprocess started with a trimmed env loses it)"
                .to_string(),
        }
    };
    // The daemon inventory, as `session list` reads it: `dashboard.pid` and
    // other non-session files are not sessions to point anyone at.
    let mut others: Vec<String> = crate::connection::walk_daemons()
        .sessions
        .into_iter()
        .map(|s| s.name)
        .filter(|n| n != &flags.session)
        .collect();
    others.sort();
    others.dedup();
    let mut hint = format!("\nThis command ran in session `{}` ({why}).", flags.session);
    if !others.is_empty() {
        hint.push_str(&format!(
            " Other live sessions: {}. If the snapshot was taken in one of them, add \
             `--session <name>` (or export AGENT_BROWSER_SESSION in the helper process).",
            others.join(", ")
        ));
    }
    hint
}

/// Session names that currently have a daemon socket / pid file, i.e. the
/// sessions an agent could already be driving.
fn live_session_names() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(crate::connection::get_socket_dir()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".sock")
                .or_else(|| name.strip_suffix(".pid"))
                .map(str::to_string)
        })
        .collect()
}

/// Keep one agent on ONE session when it changes directory.
///
/// The derived name is `cu-<repo>-<tag>`: `<tag>` is the agent's identity, the
/// repo basename only a readable prefix. Taken literally per invocation, a
/// helper step that `cd`s into another directory to read local data mints a
/// different name, lands on a fresh daemon with no snapshot, and every `@ref`
/// from the previous step fails as "Unknown ref" — with nothing hinting at the
/// working directory as the cause (issue #205). So when a live daemon already
/// carries this agent's tag under another prefix, reuse that name: the tab
/// group, refs and state stay put across `cd`. Explicit `--session` /
/// `AGENT_BROWSER_SESSION` never reach here.
fn reuse_live_session_name(candidate: &str, tag: &str, live: &[String]) -> String {
    if live.iter().any(|n| n == candidate) {
        return candidate.to_string();
    }
    let bare = format!("cu-{tag}");
    let suffix = format!("-{tag}");
    let mut matches: Vec<&String> = live
        .iter()
        .filter(|n| *n == &bare || (n.starts_with("cu-") && n.ends_with(&suffix)))
        .collect();
    matches.sort();
    matches
        .first()
        .map(|n| (*n).clone())
        .unwrap_or_else(|| candidate.to_string())
}

/// The short identity tag a session name ends with.
fn session_tag(agent_id: &str) -> String {
    format!("{:06x}", session_hash(agent_id) & 0x00ff_ffff)
}

/// The agent conversation in this environment: `(agent, id)`. Claude Code
/// exports only its pid; `read_claude` maps a pid to the session it runs.
fn agent_conversation(
    vars: &[(String, String)],
    read_claude: impl Fn(&str) -> Option<String>,
) -> Option<(&'static str, String)> {
    let get = |name: &str| {
        vars.iter()
            .find(|(k, v)| k == name && !v.is_empty())
            .map(|(_, v)| v.clone())
    };
    get("OPENCODE_SESSION_ID")
        .or_else(|| get("OCS_OPENCODE_SESSION_ID"))
        .map(|id| ("opencode", id))
        .or_else(|| get("CODEX_THREAD_ID").map(|id| ("codex", id)))
        .or_else(|| {
            get("CLAUDE_CODE_SESSION_ID")
                .or_else(|| {
                    ["CLAUDE_PID", "CMUX_CLAUDE_PID"]
                        .iter()
                        .find_map(|k| get(k).and_then(|pid| read_claude(&pid)))
                })
                .map(|id| ("claude", id))
        })
}

/// Whether the session's running daemon leaves its tabs out of a tab group. A
/// daemon reads the option once, at its start, and notes it in its origin
/// record. One from before the option notes nothing and makes the group.
pub fn daemon_without_tab_group(session: &str) -> bool {
    let record = crate::connection::get_socket_dir().join(format!("{session}.origin.json"));
    std::fs::read(record)
        .ok()
        .and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok())
        .is_some_and(|origin| origin["tabGroup"] == false)
}

/// What a daemon records about who started it, and whether its tabs get a tab
/// group (`<session>.origin.json`).
pub fn session_origin() -> serde_json::Value {
    let vars: Vec<(String, String)> = env::vars().collect();
    let claude = |pid: &str| {
        if !pid.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let root = env::var_os("CLAUDE_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))?;
        let text = std::fs::read(root.join("sessions").join(format!("{pid}.json"))).ok()?;
        let value: serde_json::Value = serde_json::from_slice(&text).ok()?;
        value["sessionId"].as_str().map(str::to_string)
    };
    let conversation = agent_conversation(&vars, claude);
    let (agent, id) = conversation.map_or((None, None), |(a, i)| (Some(a), Some(i)));
    serde_json::json!({
        "agent": agent,
        "conversationId": id,
        "keyedOn": pick_agent_id_with_source(&vars).map(|(key, _)| key),
        "cwd": env::current_dir().ok(),
        "startedAt": chrono::Utc::now().timestamp_millis(),
        "tabGroup": !crate::native::browser::no_tab_group_enabled(),
    })
}

/// Choose the id to key the session on, in tier order: an explicit/known agent
/// id, then any var following the `<PRODUCT>_SESSION_ID` convention, then a
/// terminal id.
///
/// Takes the environment as an argument rather than reading it. Mutating process
/// env to test this would race every other test that reads env — and in a
/// threaded test binary that is undefined behaviour, not just flakiness.
fn pick_agent_id(vars: &[(String, String)]) -> Option<String> {
    pick_agent_id_with_source(vars).map(|(_, id)| id)
}

/// As [`pick_agent_id`], but also reports WHICH env var the id came from.
///
/// The convention scan can key the session on a var nobody here has heard of,
/// and a wrong hit is close to undebuggable from the outside: the session name
/// silently changes, so the tab group, the daemon and any `keep`/handoff state
/// all move with it. `chrome-use doctor` prints this so the answer to "why am I
/// on a different session?" is one command away.
fn pick_agent_id_with_source(vars: &[(String, String)]) -> Option<(String, String)> {
    let lookup = |name: &str| {
        vars.iter()
            .find(|(k, v)| k == name && !v.is_empty())
            .map(|(_, v)| (name.to_string(), v.clone()))
    };
    let first_set = |names: &[&str]| names.iter().find_map(|n| lookup(n));

    first_set(AGENT_ID_VARS)
        .or_else(|| scan_conventional_agent_id(vars))
        .or_else(|| first_set(TERMINAL_ID_VARS))
}

/// The session name this process would derive with no `--session` /
/// `AGENT_BROWSER_SESSION`, plus the env var it was keyed on (`None` when
/// nothing stable was found and the name is the historical `default`).
pub fn describe_default_session() -> (String, Option<String>) {
    let vars: Vec<(String, String)> = env::vars().collect();
    let picked = pick_agent_id_with_source(&vars);
    let source = picked.as_ref().map(|(k, _)| k.clone());
    let Some((_, agent_id)) = picked else {
        return (session_name_for(None), source);
    };
    // Same reuse rule as `default_session_name`, so `doctor` names the session
    // a command from this directory would actually join (#205).
    let candidate = session_name_for(Some(agent_id.clone()));
    (
        reuse_live_session_name(&candidate, &session_tag(&agent_id), &live_session_names()),
        source,
    )
}

/// Render the session name for a chosen agent id. `None` keeps the historical
/// `default` behaviour — with nothing stable to isolate on, there is nothing to
/// isolate.
fn session_name_for(agent_id: Option<String>) -> String {
    let Some(agent_id) = agent_id else {
        return "default".to_string();
    };
    let tag = session_tag(&agent_id);
    let repo = env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .map(|n| sanitize_session_component(&n))
        .unwrap_or_default();
    if repo.is_empty() {
        format!("cu-{tag}")
    } else {
        format!("cu-{repo}-{tag}")
    }
}

/// FNV-1a 32-bit hash — any stable hash works; we only need a short, well-spread
/// tag so two different agent ids almost never produce the same session name.
fn session_hash(s: &str) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16_777_619);
    }
    h
}

/// Reduce a repo dir name to a safe, readable session component: lowercase ASCII
/// alphanumerics and single hyphens, capped at 24 chars, so the derived session
/// always satisfies `is_valid_session_name`.
fn sanitize_session_component(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 24 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

/// What a command should do about a session that was started with `--launch`
/// (see `connection::mark_session_launched`).
#[derive(Debug, PartialEq, Eq)]
pub enum LaunchedSession {
    /// Nothing to do: no marker, or this command already says `--launch`.
    Unchanged,
    /// The command names no browser, so it continues the launched session.
    Continue,
    /// The command explicitly asks for another browser; the session is no
    /// longer a launched one.
    Switch,
}

impl Flags {
    pub fn launched_session(&self, marker: bool) -> LaunchedSession {
        if !marker || self.force_launch {
            return LaunchedSession::Unchanged;
        }
        if self.cli_auto_connect
            || self.cdp.is_some()
            || self.provider.is_some()
            || self.browser.is_some()
        {
            return LaunchedSession::Switch;
        }
        LaunchedSession::Continue
    }

    /// Carry on as though `--launch` had been passed.
    pub fn continue_launched_session(&mut self) {
        self.force_launch = true;
        self.auto_connect = false;
    }
}

pub fn parse_flags(args: &[String]) -> Flags {
    let config = load_config(args).unwrap_or_else(|e| {
        eprintln!("{} {}", color::warning_indicator(), e);
        std::process::exit(1);
    });

    let extensions_env = env::var("AGENT_BROWSER_EXTENSIONS")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let extensions = if !extensions_env.is_empty() {
        extensions_env
    } else {
        config.extensions.unwrap_or_default()
    };

    let init_scripts_env = env::var("AGENT_BROWSER_INIT_SCRIPTS")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let init_scripts = if !init_scripts_env.is_empty() {
        init_scripts_env
    } else {
        config.init_scripts.unwrap_or_default()
    };

    let enable_env = env::var("AGENT_BROWSER_ENABLE")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let enable = if !enable_env.is_empty() {
        enable_env
    } else {
        config.enable.unwrap_or_default()
    };

    let mut flags = Flags {
        no_choosebrowser: false,
        remember: false,
        json: env_var_is_truthy("AGENT_BROWSER_JSON") || config.json.unwrap_or(false),
        headed: env_var_is_truthy("AGENT_BROWSER_HEADED") || config.headed.unwrap_or(false),
        debug: env_var_is_truthy("AGENT_BROWSER_DEBUG") || config.debug.unwrap_or(false),
        // An empty value is "unset", not "a session named empty string" — else
        // `AGENT_BROWSER_SESSION=` would look explicit and `test` would forward
        // an empty session name instead of isolating in `cu-test` (#181).
        session: env::var("AGENT_BROWSER_SESSION")
            .ok()
            .or(config.session.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(default_session_name),
        session_explicit: env::var("AGENT_BROWSER_SESSION")
            .ok()
            .or(config.session.clone())
            .is_some_and(|s| !s.trim().is_empty()),
        headers: config.headers,
        executable_path: env::var("AGENT_BROWSER_EXECUTABLE_PATH")
            .ok()
            .or(config.executable_path),
        cdp: config.cdp,
        browser: env::var("AGENT_BROWSER_BROWSER").ok(),
        as_account: env::var("AGENT_BROWSER_AS").ok().filter(|s| !s.is_empty()),
        as_strict: env_var_is_truthy("AGENT_BROWSER_AS_STRICT"),
        extensions,
        init_scripts,
        enable,
        profile: env::var("AGENT_BROWSER_PROFILE").ok().or(config.profile),
        state: env::var("AGENT_BROWSER_STATE").ok().or(config.state),
        proxy: env::var("AGENT_BROWSER_PROXY")
            .ok()
            .or(config.proxy)
            .or_else(|| env::var("HTTP_PROXY").ok())
            .or_else(|| env::var("http_proxy").ok())
            .or_else(|| env::var("HTTPS_PROXY").ok())
            .or_else(|| env::var("https_proxy").ok())
            .or_else(|| env::var("ALL_PROXY").ok())
            .or_else(|| env::var("all_proxy").ok()),
        proxy_bypass: env::var("AGENT_BROWSER_PROXY_BYPASS")
            .ok()
            .or(config.proxy_bypass)
            .or_else(|| env::var("NO_PROXY").ok())
            .or_else(|| env::var("no_proxy").ok()),
        args: env::var("AGENT_BROWSER_ARGS").ok().or(config.args),
        user_agent: env::var("AGENT_BROWSER_USER_AGENT")
            .ok()
            .or(config.user_agent),
        provider: env::var("AGENT_BROWSER_PROVIDER").ok().or(config.provider),
        ignore_https_errors: env_var_is_truthy("AGENT_BROWSER_IGNORE_HTTPS_ERRORS")
            || config.ignore_https_errors.unwrap_or(false),
        allow_file_access: env_var_is_truthy("AGENT_BROWSER_ALLOW_FILE_ACCESS")
            || config.allow_file_access.unwrap_or(false),
        allow_focus_recovery: false,
        hide_scrollbars: env_var_bool("AGENT_BROWSER_HIDE_SCROLLBARS")
            .or(config.hide_scrollbars)
            .unwrap_or(true),
        device: env::var("AGENT_BROWSER_IOS_DEVICE").ok().or(config.device),
        auto_connect: !env_var_is_truthy("AGENT_BROWSER_NO_AUTO_CONNECT")
            && (env_var_is_truthy("AGENT_BROWSER_AUTO_CONNECT")
                || config.auto_connect.unwrap_or(true)),
        // `CI` alone means "no user browser here, launch one". On a desktop
        // whose extension relay is up it is an inherited variable (agent
        // harnesses and tool shells set it), and honouring it silently drove a
        // separate launched browser instead of the user's Chrome. There the
        // relay wins; `--launch` / AGENT_BROWSER_FORCE_LAUNCH still force it.
        force_launch: env_var_is_truthy("AGENT_BROWSER_FORCE_LAUNCH")
            || (env::var("CI").is_ok() && crate::connect::relay_url().is_none()),
        session_name: env::var("AGENT_BROWSER_SESSION_NAME")
            .ok()
            .or(config.session_name),
        annotate: env_var_is_truthy("AGENT_BROWSER_ANNOTATE") || config.annotate.unwrap_or(false),
        color_scheme: env::var("AGENT_BROWSER_COLOR_SCHEME")
            .ok()
            .or(config.color_scheme),
        download_path: env::var("AGENT_BROWSER_DOWNLOAD_PATH")
            .ok()
            .or(config.download_path),
        content_boundaries: env_var_is_truthy("AGENT_BROWSER_CONTENT_BOUNDARIES")
            || config.content_boundaries.unwrap_or(false),
        max_output: env::var("AGENT_BROWSER_MAX_OUTPUT")
            .ok()
            .and_then(|s| s.parse().ok())
            .or(config.max_output),
        allowed_domains: env::var("AGENT_BROWSER_ALLOWED_DOMAINS")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(|d| d.trim().to_lowercase())
                    .filter(|d| !d.is_empty())
                    .collect()
            })
            .or(config.allowed_domains),
        action_policy: env::var("AGENT_BROWSER_ACTION_POLICY")
            .ok()
            .or(config.action_policy),
        confirm_actions: env::var("AGENT_BROWSER_CONFIRM_ACTIONS")
            .ok()
            .or(config.confirm_actions),
        confirm_interactive: env_var_is_truthy("AGENT_BROWSER_CONFIRM_INTERACTIVE")
            || config.confirm_interactive.unwrap_or(false),
        engine: env::var("AGENT_BROWSER_ENGINE").ok().or(config.engine),
        screenshot_dir: env::var("AGENT_BROWSER_SCREENSHOT_DIR")
            .ok()
            .or(config.screenshot_dir),
        screenshot_quality: env::var("AGENT_BROWSER_SCREENSHOT_QUALITY")
            .ok()
            .and_then(|s| s.parse().ok())
            .or(config.screenshot_quality),
        screenshot_format: env::var("AGENT_BROWSER_SCREENSHOT_FORMAT")
            .ok()
            .or(config.screenshot_format)
            .filter(|s| s == "png" || s == "jpeg"),
        idle_timeout: parse_idle_timeout_value(
            env::var("AGENT_BROWSER_IDLE_TIMEOUT_MS").ok(),
            "AGENT_BROWSER_IDLE_TIMEOUT_MS",
        )
        .or(config.idle_timeout),
        default_timeout: env::var("AGENT_BROWSER_DEFAULT_TIMEOUT")
            .ok()
            .and_then(|s| s.parse::<u64>().ok()),
        no_auto_dialog: env_var_is_truthy("AGENT_BROWSER_NO_AUTO_DIALOG")
            || config.no_auto_dialog.unwrap_or(false),
        if_present: false,
        observe: false,
        new_tab: false,
        tab: None,
        tab_force: false,
        tab_label: None,
        settle_ms: None,
        with_screenshot: None,
        model: env::var("AI_GATEWAY_MODEL").ok().or(config.model),
        verbose: false,
        quiet: false,
        cli_auto_connect: false,
        cli_executable_path: false,
        cli_extensions: false,
        cli_init_scripts: false,
        cli_enable: false,
        cli_profile: false,
        cli_state: false,
        cli_args: false,
        cli_user_agent: false,
        cli_proxy: false,
        cli_proxy_bypass: false,
        cli_allow_file_access: false,
        cli_hide_scrollbars: false,
        cli_annotate: false,
        cli_download_path: false,
        cli_headed: false,
        cli_no_tab_group: false,
    };

    let mut i = 0;
    while i < args.len() {
        // `--` ends option parsing (standard getopt convention): everything after
        // it is a positional / passthrough arg, so a global flag name appearing
        // there is NOT consumed as a flag. Pairs with `clean_args` to let site
        // adapters receive colliding `--key value` overrides (issue #125).
        if args[i] == "--" {
            break;
        }
        match args[i].as_str() {
            "--json" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.json = val;
                if consumed {
                    i += 1;
                }
            }
            "--headed" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.headed = val;
                flags.cli_headed = true;
                if consumed {
                    i += 1;
                }
            }
            "--debug" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.debug = val;
                if consumed {
                    i += 1;
                }
            }
            "--session" => {
                if let Some(s) = args.get(i + 1) {
                    if !s.trim().is_empty() {
                        flags.session = s.clone();
                        flags.session_explicit = true;
                    }
                    i += 1;
                }
            }
            "--idle-timeout" => {
                if let Some(s) = args.get(i + 1) {
                    match parse_idle_timeout(s) {
                        Ok(ms) => flags.idle_timeout = Some(ms),
                        Err(e) => eprintln!(
                            "{} Invalid --idle-timeout: {}",
                            color::warning_indicator(),
                            e
                        ),
                    }
                    i += 1;
                }
            }
            "--headers" => {
                if let Some(h) = args.get(i + 1) {
                    flags.headers = Some(h.clone());
                    i += 1;
                }
            }
            "--executable-path" => {
                if let Some(s) = args.get(i + 1) {
                    flags.executable_path = Some(s.clone());
                    flags.cli_executable_path = true;
                    i += 1;
                }
            }
            "--extension" => {
                if let Some(s) = args.get(i + 1) {
                    flags.extensions.push(s.clone());
                    flags.cli_extensions = true;
                    i += 1;
                }
            }
            "--init-script" => {
                if let Some(s) = args.get(i + 1) {
                    flags.init_scripts.push(s.clone());
                    flags.cli_init_scripts = true;
                    i += 1;
                }
            }
            "--enable" => {
                if let Some(s) = args.get(i + 1) {
                    // Allow either repeated --enable foo --enable bar, or
                    // a single --enable foo,bar comma-list for convenience.
                    for item in s.split(',') {
                        let trimmed = item.trim();
                        if !trimmed.is_empty() {
                            flags.enable.push(trimmed.to_string());
                        }
                    }
                    flags.cli_enable = true;
                    i += 1;
                }
            }
            "--cdp" => {
                if let Some(s) = args.get(i + 1) {
                    flags.cdp = Some(s.clone());
                    i += 1;
                }
            }
            "--browser" => {
                if let Some(s) = args.get(i + 1) {
                    flags.browser = Some(s.clone());
                    i += 1;
                }
            }
            "--no-choosebrowser" => {
                flags.no_choosebrowser = true;
            }
            "--remember" => {
                flags.remember = true;
            }
            "--as" => {
                if let Some(s) = args.get(i + 1) {
                    flags.as_account = Some(s.clone());
                    i += 1;
                }
            }
            "--as-strict" => {
                flags.as_strict = true;
            }
            "--profile" => {
                if let Some(s) = args.get(i + 1) {
                    flags.profile = Some(s.clone());
                    flags.cli_profile = true;
                    i += 1;
                }
            }
            "--state" => {
                if let Some(s) = args.get(i + 1) {
                    flags.state = Some(s.clone());
                    flags.cli_state = true;
                    i += 1;
                }
            }
            "--proxy" => {
                if let Some(p) = args.get(i + 1) {
                    flags.proxy = Some(p.clone());
                    flags.cli_proxy = true;
                    i += 1;
                }
            }
            "--proxy-bypass" => {
                if let Some(s) = args.get(i + 1) {
                    flags.proxy_bypass = Some(s.clone());
                    flags.cli_proxy_bypass = true;
                    i += 1;
                }
            }
            "--args" => {
                if let Some(s) = args.get(i + 1) {
                    flags.args = Some(s.clone());
                    flags.cli_args = true;
                    i += 1;
                }
            }
            "--user-agent" => {
                if let Some(s) = args.get(i + 1) {
                    flags.user_agent = Some(s.clone());
                    flags.cli_user_agent = true;
                    i += 1;
                }
            }
            "-p" | "--provider" => {
                if let Some(p) = args.get(i + 1) {
                    flags.provider = Some(p.clone());
                    i += 1;
                }
            }
            "--ignore-https-errors" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.ignore_https_errors = val;
                if consumed {
                    i += 1;
                }
            }
            "--allow-file-access" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.allow_file_access = val;
                flags.cli_allow_file_access = true;
                if consumed {
                    i += 1;
                }
            }
            "--allow-focus-recovery" => {
                let (value, consumed) = parse_bool_arg(args, i);
                flags.allow_focus_recovery = value;
                if consumed {
                    i += 1;
                }
            }
            "--clear-extension-frames" => {
                // Surfaced as AGENT_BROWSER_CLEAR_EXTENSION_FRAMES, forwarded
                // with every command this process sends.
                let (value, consumed) = parse_bool_arg(args, i);
                if value {
                    std::env::set_var("AGENT_BROWSER_CLEAR_EXTENSION_FRAMES", "1");
                } else {
                    std::env::remove_var("AGENT_BROWSER_CLEAR_EXTENSION_FRAMES");
                }
                if consumed {
                    i += 1;
                }
            }
            "--open-profile-window" => {
                // Surfaced as AGENT_BROWSER_OPEN_PROFILE_WINDOW, which every
                // command this process sends forwards to the daemon (#883).
                let (value, consumed) = parse_bool_arg(args, i);
                if value {
                    std::env::set_var("AGENT_BROWSER_OPEN_PROFILE_WINDOW", "1");
                } else {
                    std::env::remove_var("AGENT_BROWSER_OPEN_PROFILE_WINDOW");
                }
                if consumed {
                    i += 1;
                }
            }
            "--hide-scrollbars" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.hide_scrollbars = val;
                flags.cli_hide_scrollbars = true;
                if consumed {
                    i += 1;
                }
            }
            "--device" => {
                if let Some(d) = args.get(i + 1) {
                    flags.device = Some(d.clone());
                    i += 1;
                }
            }
            "--auto-connect" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.auto_connect = val;
                flags.cli_auto_connect = val;
                if !val {
                    flags.force_launch = true;
                }
                if consumed {
                    i += 1;
                }
            }
            "--launch" | "--new" => {
                flags.force_launch = true;
                flags.auto_connect = false;
                flags.cli_auto_connect = false;
            }
            "--session-name" => {
                if let Some(s) = args.get(i + 1) {
                    flags.session_name = Some(s.clone());
                    i += 1;
                }
            }
            "--annotate" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.annotate = val;
                flags.cli_annotate = true;
                if consumed {
                    i += 1;
                }
            }
            "--color-scheme" => {
                if let Some(s) = args.get(i + 1) {
                    flags.color_scheme = Some(s.clone());
                    i += 1;
                }
            }
            "--download-path" => {
                if let Some(s) = args.get(i + 1) {
                    flags.download_path = Some(s.clone());
                    flags.cli_download_path = true;
                    i += 1;
                }
            }
            "--content-boundaries" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.content_boundaries = val;
                if consumed {
                    i += 1;
                }
            }
            "--max-output" => {
                if let Some(s) = args.get(i + 1) {
                    if let Ok(n) = s.parse::<usize>() {
                        flags.max_output = Some(n);
                    }
                    i += 1;
                }
            }
            "--allowed-domains" => {
                if let Some(s) = args.get(i + 1) {
                    flags.allowed_domains = Some(
                        s.split(',')
                            .map(|d| d.trim().to_lowercase())
                            .filter(|d| !d.is_empty())
                            .collect(),
                    );
                    i += 1;
                }
            }
            "--action-policy" => {
                if let Some(s) = args.get(i + 1) {
                    flags.action_policy = Some(s.clone());
                    i += 1;
                }
            }
            "--confirm-actions" => {
                if let Some(s) = args.get(i + 1) {
                    flags.confirm_actions = Some(s.clone());
                    i += 1;
                }
            }
            "--confirm-interactive" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.confirm_interactive = val;
                if consumed {
                    i += 1;
                }
            }
            "--engine" => {
                if let Some(s) = args.get(i + 1) {
                    flags.engine = Some(s.clone());
                    i += 1;
                }
            }
            "--humanize" => {
                // Human-like input motion level (off|fast|human). Surface it as
                // AGENT_BROWSER_HUMANIZE so the daemon — spawned as a child that
                // inherits this process's env — picks it up and it overrides the
                // adaptive detector. Applies when the session's daemon launches.
                if let Some(s) = args.get(i + 1) {
                    match crate::native::humanize::HumanizeLevel::parse(s) {
                        Some(_) => std::env::set_var("AGENT_BROWSER_HUMANIZE", s),
                        None => eprintln!(
                            "warning: --humanize must be off|fast|human, got {s:?} (ignored)"
                        ),
                    }
                    i += 1;
                }
            }
            "--window" => {
                // Where agent tabs open on the extension-relay path:
                //   user (default) → the user's active window, in the session's
                //                own tab group
                //   dedicated  → a separate window in the user's profile
                // Surfaced as AGENT_BROWSER_DEDICATED_WINDOW so the daemon (a child
                // that inherits this env) picks it up when its session launches.
                // Shared is the default (unset env), so `dedicated` sets the opt-in.
                if let Some(s) = args.get(i + 1) {
                    match s.trim() {
                        "dedicated" | "separate" | "own" => {
                            std::env::set_var("AGENT_BROWSER_DEDICATED_WINDOW", "dedicated")
                        }
                        "user" | "shared" | "current" => {
                            std::env::set_var("AGENT_BROWSER_DEDICATED_WINDOW", "0")
                        }
                        other => eprintln!(
                            "warning: --window must be dedicated|separate|own (dedicated window) \
                             or user|shared|current (your current window), got {other:?} (ignored)"
                        ),
                    }
                    i += 1;
                }
            }
            "--no-tab-group" => {
                // Surfaced as AGENT_BROWSER_NO_TAB_GROUP so the daemon (a child
                // that inherits this env) picks it up when its session launches.
                let (value, consumed) = parse_bool_arg(args, i);
                flags.cli_no_tab_group = true;
                if value {
                    std::env::set_var("AGENT_BROWSER_NO_TAB_GROUP", "1");
                } else {
                    std::env::remove_var("AGENT_BROWSER_NO_TAB_GROUP");
                }
                if consumed {
                    i += 1;
                }
            }
            "--screenshot-dir" => {
                if let Some(s) = args.get(i + 1) {
                    flags.screenshot_dir = Some(s.clone());
                    i += 1;
                }
            }
            "--screenshot-quality" => {
                if let Some(s) = args.get(i + 1) {
                    if let Ok(n) = s.parse::<u32>() {
                        if n <= 100 {
                            flags.screenshot_quality = Some(n);
                        } else {
                            eprintln!(
                                "{} --screenshot-quality must be 0-100, got {}",
                                color::warning_indicator(),
                                n
                            );
                        }
                    }
                    i += 1;
                }
            }
            "--screenshot-format" => {
                if let Some(s) = args.get(i + 1) {
                    if s == "png" || s == "jpeg" {
                        flags.screenshot_format = Some(s.clone());
                    } else {
                        eprintln!(
                            "{} --screenshot-format must be png or jpeg, got '{}'",
                            color::warning_indicator(),
                            s
                        );
                    }
                    i += 1;
                }
            }
            "--no-auto-dialog" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.no_auto_dialog = val;
                if consumed {
                    i += 1;
                }
            }
            "--if-present" | "--optional" => {
                flags.if_present = true;
            }
            "--observe" => {
                flags.observe = true;
            }
            "--new-tab" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.new_tab = val;
                if consumed {
                    i += 1;
                }
            }
            "--tab" => {
                if let Some(s) = args.get(i + 1) {
                    flags.tab = Some(s.clone());
                    i += 1;
                    if args.get(i + 1).map(String::as_str) == Some("--force") {
                        flags.tab_force = true;
                        i += 1;
                    }
                }
            }
            "--force" if args.get(i + 1).map(String::as_str) == Some("--tab") => {
                flags.tab_force = true;
            }
            "--tab-label" => {
                if let Some(s) = args.get(i + 1) {
                    flags.tab_label = Some(s.clone());
                    i += 1;
                }
            }
            "--no-settle" => {
                flags.settle_ms = Some(0);
            }
            "--show-position" => {
                // Forwarded per command as `_showPosition` (see
                // `connection::send_command`), so it reaches a running daemon.
                let (val, consumed) = parse_bool_arg(args, i);
                std::env::set_var("AGENT_BROWSER_SHOW_POSITION", if val { "1" } else { "0" });
                if consumed {
                    i += 1;
                }
            }
            "--no-timing" => {
                // Forwarded per command as `_timing:false` (see
                // `connection::send_command`), so it applies to an
                // already-running daemon too.
                let (val, consumed) = parse_bool_arg(args, i);
                if val {
                    std::env::set_var("AGENT_BROWSER_TIMING", "0");
                }
                if consumed {
                    i += 1;
                }
            }
            "--settle-ms" => {
                if let Some(s) = args.get(i + 1) {
                    if let Ok(n) = s.parse::<u64>() {
                        flags.settle_ms = Some(n);
                    }
                    i += 1;
                }
            }
            "--with-screenshot" => {
                if let Some(s) = args.get(i + 1) {
                    flags.with_screenshot = Some(s.clone());
                    i += 1;
                }
            }
            "--model" => {
                if let Some(s) = args.get(i + 1) {
                    flags.model = Some(s.clone());
                    i += 1;
                }
            }
            "-v" | "--verbose" => {
                flags.verbose = true;
            }
            "-q" | "--quiet" => {
                flags.quiet = true;
            }
            "--config" => {
                // Already handled by load_config(); skip the value
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    flags
}

pub fn clean_args(args: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        let span = global_flag_span(args, i);
        if span > 0 {
            i += span;
            continue;
        }
        result.push(arg.clone());
        i += 1;
    }

    // ChooseBrowser switches are parsed globally but can also be literal
    // positionals elsewhere (e.g. batch "fill #editor --remember"). Strip
    // them, before the option boundary, for session name and for the
    // commands that open a url, where they are always switches. Written
    // before the command, they are switches for every command.
    let is_switch = |arg: &str| matches!(arg, "--no-choosebrowser" | "--remember");
    let mut command = result
        .iter()
        .map(String::as_str)
        .filter(|arg| !is_switch(arg));
    let naming = match command.next() {
        Some("session") => command.next() == Some("name"),
        Some("open" | "goto" | "navigate" | "tab") => true,
        _ => false,
    };
    if naming {
        result.retain(|arg| !is_switch(arg));
    } else {
        let leading = result.iter().take_while(|arg| is_switch(arg)).count();
        result.drain(..leading);
    }

    if i < args.len() {
        // These commands need the boundary to distinguish literal text.
        // Other commands forward only the arguments after it (#125).
        if naming
            || result.first().is_some_and(|s| {
                matches!(
                    s.as_str(),
                    "find" | "fill" | "upload" | "download" | "download-url" | "download-start"
                ) || (s == "get" && result.get(1).is_some_and(|s| s == "value"))
            })
        {
            result.push("--".to_string());
        }
        result.extend(args[i + 1..].iter().cloned());
    }
    result
}

/// Whether `--version` / `-V` asks for chrome-use's own version. After a site
/// adapter's name it is that adapter's argument (`site appstoreconnect/app-create
/// --version 1.1`), and after `--` it is literal text. Printing our version
/// there exited 0 without running the command. Built-in `site` verbs
/// (`site remove <source>`) take no version, so there it is still ours.
pub fn wants_version(args: &[String], clean: &[String]) -> bool {
    let at = 1 + usize::from(clean.get(1).is_some_and(|s| s == "verify"));
    let runs_adapter = clean.first().is_some_and(|s| s == "site")
        && clean.get(at).is_some_and(|s| s.contains('/'));
    !runs_adapter
        && args
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| a == "--version" || a == "-V")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn state_after_wait_is_refused_and_names_the_wait_options() {
        for line in [
            "wait #spinner --state hidden",
            "wait @e5 --state detached",
            "--session s wait --state=visible",
            "--session wait wait #spinner --state hidden",
            "--state auth.json wait --session s --state hidden",
            "wait --state networkidle",
            "wait #save --state hidden --timeout 5000",
        ] {
            let refusal = wait_state_flag_misuse(&args(line)).expect(line);
            assert!(refusal.contains("not a `wait` option"), "{refusal}");
            assert!(refusal.contains("--hidden"), "{refusal}");
            assert!(refusal.contains("--gone"), "{refusal}");
        }
        for line in [
            "--state s.json open https://x.test",
            "--state s.json wait 1000",
            "--session wait --state auth.json wait 1000",
            "--tab wait --force --state auth.json wait 1000",
            "wait --session --state 1000",
            "wait #spinner --hidden",
            "wait --load networkidle",
            "site demo/pr-list -- --state closed",
            "eval 'wait --state'",
        ] {
            assert_eq!(wait_state_flag_misuse(&args(line)), None, "{line}");
        }
    }

    #[test]
    fn version_after_a_site_adapter_or_a_double_dash_is_not_ours() {
        for line in [
            "site appstoreconnect/app-create --name x --version 1.1",
            "--browser Leo site appstoreconnect/app-create --version 1.1 --json",
            "site demo/release -V 2",
            "site demo/release -- --version 1.1",
            "site verify demo/release --version 1.1",
            "fill @e1 -- --version",
            "open https://x.test",
        ] {
            let a = args(line);
            assert!(!wants_version(&a, &clean_args(&a)), "{line}");
        }
        for line in [
            "--version",
            "-V",
            "--json --version",
            "site --version",
            "open --version",
            "site list --version",
            "site verify --version",
            "site remove someone/pack --version",
        ] {
            let a = args(line);
            assert!(wants_version(&a, &clean_args(&a)), "{line}");
        }
        let a = args("site appstoreconnect/app-create --version 1.1");
        assert_eq!(clean_args(&a), a);
    }

    #[test]
    fn force_next_to_tab_is_the_tab_force_flag_and_nothing_else_is() {
        for line in [
            "--tab chrome-tab:5 --force snapshot -i",
            "--force --tab chrome-tab:5 snapshot -i",
            "snapshot -i --tab chrome-tab:5 --force",
        ] {
            let f = parse_flags(&args(line));
            assert!(f.tab_force, "{line}");
            assert_eq!(f.tab.as_deref(), Some("chrome-tab:5"), "{line}");
            assert_eq!(clean_args(&args(line)), args("snapshot -i"), "{line}");
        }
        // A subcommand's own --force is left alone.
        for line in ["tab select t2 --activate --force", "close --all --force"] {
            let f = parse_flags(&args(line));
            assert!(!f.tab_force, "{line}");
            assert_eq!(clean_args(&args(line)), args(line), "{line}");
        }
        let f = parse_flags(&args("--tab t2 click @e1"));
        assert!(!f.tab_force);
    }

    #[test]
    fn a_launched_session_continues_without_repeating_launch() {
        let env = EnvGuard::new(&["CI", "AGENT_BROWSER_FORCE_LAUNCH"]);
        env.remove("CI");
        env.remove("AGENT_BROWSER_FORCE_LAUNCH");
        let mut flags = parse_flags(&args("get url"));
        assert_eq!(flags.launched_session(true), LaunchedSession::Continue);
        flags.continue_launched_session();
        assert!(flags.force_launch);
        assert!(!flags.auto_connect);
        assert_eq!(flags.launched_session(false), LaunchedSession::Unchanged);
    }

    #[test]
    fn naming_another_browser_leaves_the_launched_session() {
        let env = EnvGuard::new(&["CI", "AGENT_BROWSER_FORCE_LAUNCH"]);
        env.remove("CI");
        env.remove("AGENT_BROWSER_FORCE_LAUNCH");
        for cmd in [
            "--auto-connect open example.com",
            "--cdp 9222 open example.com",
            "-p browserbase open example.com",
            "--browser work open example.com",
        ] {
            assert_eq!(
                parse_flags(&args(cmd)).launched_session(true),
                LaunchedSession::Switch,
                "{cmd}"
            );
        }
        assert_eq!(
            parse_flags(&args("--launch open example.com")).launched_session(true),
            LaunchedSession::Unchanged
        );
    }

    #[test]
    fn test_parse_headers_flag() {
        let flags = parse_flags(&args(r#"open example.com --headers {"Auth":"token"}"#));
        assert_eq!(flags.headers, Some(r#"{"Auth":"token"}"#.to_string()));
    }

    #[test]
    fn test_parse_idle_timeout_raw_ms() {
        assert_eq!(parse_idle_timeout("10").unwrap(), "10");
    }

    #[test]
    fn test_parse_idle_timeout_seconds() {
        assert_eq!(parse_idle_timeout("10s").unwrap(), "10000");
    }

    #[test]
    fn test_parse_idle_timeout_minutes() {
        assert_eq!(parse_idle_timeout("3m").unwrap(), "180000");
    }

    #[test]
    fn test_parse_idle_timeout_hours() {
        assert_eq!(parse_idle_timeout("1h").unwrap(), "3600000");
    }

    #[test]
    fn test_parse_idle_timeout_rejects_capital_m() {
        assert!(parse_idle_timeout("10M").is_err());
    }

    #[test]
    fn test_parse_idle_timeout_rejects_unknown_unit() {
        assert!(parse_idle_timeout("10x").is_err());
    }

    #[test]
    fn test_parse_headers_flag_with_spaces() {
        // Headers JSON is passed as a single quoted argument in shell
        let input: Vec<String> = vec![
            "open".to_string(),
            "example.com".to_string(),
            "--headers".to_string(),
            r#"{"Authorization": "Bearer token"}"#.to_string(),
        ];
        let flags = parse_flags(&input);
        assert_eq!(
            flags.headers,
            Some(r#"{"Authorization": "Bearer token"}"#.to_string())
        );
    }

    #[test]
    fn test_parse_no_headers_flag() {
        let flags = parse_flags(&args("open example.com"));
        assert!(flags.headers.is_none());
    }

    #[test]
    fn session_name_skips_choosebrowser_switches_only_before_the_boundary() {
        assert_eq!(
            clean_args(&args(
                "--remember session --no-choosebrowser name true -- --remember"
            )),
            args("session name true -- --remember")
        );
    }

    #[test]
    fn choosebrowser_switches_are_stripped_where_they_cannot_be_text() {
        for (line, clean) in [
            ("--remember open https://a.test", "open https://a.test"),
            (
                "open https://a.test --no-choosebrowser",
                "open https://a.test",
            ),
            (
                "tab new https://a.test --remember",
                "tab new https://a.test",
            ),
            ("goto https://a.test --remember", "goto https://a.test"),
            // Literal text after the command stays.
            (
                "--remember fill #editor --remember",
                "fill #editor --remember",
            ),
            (
                "type #editor --no-choosebrowser",
                "type #editor --no-choosebrowser",
            ),
        ] {
            assert_eq!(clean_args(&args(line)), args(clean), "{line}");
        }
    }

    #[test]
    fn test_clean_args_removes_headers() {
        let input: Vec<String> = vec![
            "open".to_string(),
            "example.com".to_string(),
            "--headers".to_string(),
            r#"{"Auth":"token"}"#.to_string(),
        ];
        let clean = clean_args(&input);
        assert_eq!(clean, vec!["open", "example.com"]);
    }

    #[test]
    fn test_clean_args_removes_headers_at_start() {
        let input: Vec<String> = vec![
            "--headers".to_string(),
            r#"{"Auth":"token"}"#.to_string(),
            "open".to_string(),
            "example.com".to_string(),
        ];
        let clean = clean_args(&input);
        assert_eq!(clean, vec!["open", "example.com"]);
    }

    #[test]
    fn test_headers_with_other_flags() {
        let input: Vec<String> = vec![
            "open".to_string(),
            "example.com".to_string(),
            "--headers".to_string(),
            r#"{"Auth":"token"}"#.to_string(),
            "--json".to_string(),
            "--headed".to_string(),
        ];
        let flags = parse_flags(&input);
        assert_eq!(flags.headers, Some(r#"{"Auth":"token"}"#.to_string()));
        assert!(flags.json);
        assert!(flags.headed);

        let clean = clean_args(&input);
        assert_eq!(clean, vec!["open", "example.com"]);
    }

    #[test]
    fn test_parse_executable_path_flag() {
        let flags = parse_flags(&args(
            "--executable-path /path/to/chromium open example.com",
        ));
        assert_eq!(flags.executable_path, Some("/path/to/chromium".to_string()));
    }

    /// A trailing `--executable-path` with nothing after it must not invent a
    /// value — but it also must not be asserted against `None`, because
    /// `AGENT_BROWSER_EXECUTABLE_PATH` legitimately supplies a default and the
    /// test then fails on any machine that exports it (issue #260). Compare
    /// against the no-argument parse instead: that is the property the flag is
    /// actually responsible for, and it holds whatever the environment says.
    #[test]
    fn test_parse_executable_path_flag_no_value() {
        let baseline = parse_flags(&args(""));
        let flags = parse_flags(&args("--executable-path"));
        assert_eq!(flags.executable_path, baseline.executable_path);
    }

    #[test]
    fn test_clean_args_removes_executable_path() {
        let cleaned = clean_args(&args(
            "--executable-path /path/to/chromium open example.com",
        ));
        assert_eq!(cleaned, vec!["open", "example.com"]);
    }

    #[test]
    fn test_clean_args_removes_executable_path_with_other_flags() {
        let cleaned = clean_args(&args(
            "--json --executable-path /path/to/chromium --headed open example.com",
        ));
        assert_eq!(cleaned, vec!["open", "example.com"]);
    }

    #[test]
    fn test_clean_args_removes_idle_timeout_before_command() {
        let cleaned = clean_args(&args("--idle-timeout 10s open example.com"));
        assert_eq!(cleaned, vec!["open", "example.com"]);
    }

    // #125: `--` ends option parsing — everything after is forwarded verbatim,
    // so a site-adapter override colliding with a global flag survives.
    #[test]
    fn test_clean_args_passthrough_after_double_dash() {
        let cleaned = clean_args(&args("site demo/pr-list -- --state closed"));
        assert_eq!(cleaned, vec!["site", "demo/pr-list", "--state", "closed"]);
    }

    #[test]
    fn test_clean_args_double_dash_keeps_leading_global_flags() {
        // Global flags BEFORE `--` are still stripped; only the tail passes through.
        let cleaned = clean_args(&args("--json site demo/pr-list -- --state closed"));
        assert_eq!(cleaned, vec!["site", "demo/pr-list", "--state", "closed"]);
    }

    #[test]
    fn test_parse_flags_stops_at_double_dash() {
        // `--state` after `--` must NOT be consumed as the global auth-state flag.
        let flags = parse_flags(&args("site demo/pr-list -- --state closed"));
        assert_eq!(flags.state, None);
    }

    #[test]
    fn test_is_reserved_global_flag() {
        assert!(is_reserved_global_flag("state"));
        assert!(is_reserved_global_flag("profile"));
        assert!(is_reserved_global_flag("session"));
        assert!(is_reserved_global_flag("json"));
        assert!(!is_reserved_global_flag("repo"));
        assert!(!is_reserved_global_flag("status"));
    }

    #[test]
    fn test_parse_idle_timeout_flag_converts_to_ms() {
        let flags = parse_flags(&args("--idle-timeout 10s open example.com"));
        assert_eq!(flags.idle_timeout.as_deref(), Some("10000"));
    }

    #[test]
    fn test_parse_flags_with_session_and_executable_path() {
        let flags = parse_flags(&args(
            "--session test --executable-path /custom/chrome open example.com",
        ));
        assert_eq!(flags.session, "test");
        assert_eq!(flags.executable_path, Some("/custom/chrome".to_string()));
    }

    #[test]
    fn test_cli_executable_path_tracking() {
        // When --executable-path is passed via CLI, cli_executable_path should be true
        let flags = parse_flags(&args("--executable-path /path/to/chrome snapshot"));
        assert!(flags.cli_executable_path);
        assert_eq!(flags.executable_path, Some("/path/to/chrome".to_string()));
    }

    #[test]
    fn test_cli_executable_path_not_set_without_flag() {
        // When no --executable-path is passed, cli_executable_path should be false
        // (even if env var sets executable_path to Some value, which we can't test here)
        let flags = parse_flags(&args("snapshot"));
        assert!(!flags.cli_executable_path);
    }

    #[test]
    fn test_cli_extension_tracking() {
        let flags = parse_flags(&args("--extension /path/to/ext snapshot"));
        assert!(flags.cli_extensions);
    }

    #[test]
    fn test_cli_profile_tracking() {
        let flags = parse_flags(&args("--profile /path/to/profile snapshot"));
        assert!(flags.cli_profile);
    }

    #[test]
    fn test_cli_annotate_tracking() {
        let flags = parse_flags(&args("--annotate screenshot"));
        assert!(flags.cli_annotate);
        assert!(flags.annotate);
    }

    #[test]
    fn test_cli_annotate_not_set_without_flag() {
        let flags = parse_flags(&args("screenshot"));
        assert!(!flags.cli_annotate);
    }

    #[test]
    fn test_cli_download_path_tracking() {
        let flags = parse_flags(&args("--download-path /tmp/dl snapshot"));
        assert!(flags.cli_download_path);
        assert_eq!(flags.download_path, Some("/tmp/dl".to_string()));
    }

    #[test]
    fn test_cli_download_path_not_set_without_flag() {
        let flags = parse_flags(&args("snapshot"));
        assert!(!flags.cli_download_path);
    }

    #[test]
    fn test_cli_multiple_flags_tracking() {
        let flags = parse_flags(&args(
            "--executable-path /chrome --profile /profile --proxy http://proxy snapshot",
        ));
        assert!(flags.cli_executable_path);
        assert!(flags.cli_profile);
        assert!(flags.cli_proxy);
        assert!(!flags.cli_extensions);
        assert!(!flags.cli_state);
    }

    // === Config file tests ===

    #[test]
    fn test_config_deserialize_full() {
        let json = r#"{
            "headed": true,
            "json": true,
            "debug": true,
            "session": "test-session",
            "sessionName": "my-app",
            "executablePath": "/usr/bin/chromium",
            "extensions": ["/ext1", "/ext2"],
            "profile": "/tmp/profile",
            "state": "/tmp/state.json",
            "proxy": "http://proxy:8080",
            "proxyBypass": "localhost",
            "args": "--no-sandbox",
            "userAgent": "test-agent",
            "provider": "ios",
            "device": "iPhone 15",
            "hideScrollbars": false,
            "ignoreHttpsErrors": true,
            "allowFileAccess": true,
            "cdp": "9222",
            "autoConnect": true,
            "headers": "{\"Auth\":\"token\"}"
        }"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(config.headed, Some(true));
        assert_eq!(config.json, Some(true));
        assert_eq!(config.debug, Some(true));
        assert_eq!(config.session.as_deref(), Some("test-session"));
        assert_eq!(config.session_name.as_deref(), Some("my-app"));
        assert_eq!(config.executable_path.as_deref(), Some("/usr/bin/chromium"));
        assert_eq!(
            config.extensions,
            Some(vec!["/ext1".to_string(), "/ext2".to_string()])
        );
        assert_eq!(config.profile.as_deref(), Some("/tmp/profile"));
        assert_eq!(config.state.as_deref(), Some("/tmp/state.json"));
        assert_eq!(config.proxy.as_deref(), Some("http://proxy:8080"));
        assert_eq!(config.proxy_bypass.as_deref(), Some("localhost"));
        assert_eq!(config.args.as_deref(), Some("--no-sandbox"));
        assert_eq!(config.user_agent.as_deref(), Some("test-agent"));
        assert_eq!(config.provider.as_deref(), Some("ios"));
        assert_eq!(config.device.as_deref(), Some("iPhone 15"));
        assert_eq!(config.hide_scrollbars, Some(false));
        assert_eq!(config.ignore_https_errors, Some(true));
        assert_eq!(config.allow_file_access, Some(true));
        assert_eq!(config.cdp.as_deref(), Some("9222"));
        assert_eq!(config.auto_connect, Some(true));
        assert_eq!(config.headers.as_deref(), Some("{\"Auth\":\"token\"}"));
    }

    #[test]
    fn test_config_deserialize_partial() {
        let json = r#"{"headed": true, "proxy": "http://localhost:8080"}"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(config.headed, Some(true));
        assert_eq!(config.proxy.as_deref(), Some("http://localhost:8080"));
        assert_eq!(config.session, None);
        assert_eq!(config.extensions, None);
        assert_eq!(config.debug, None);
    }

    #[test]
    fn test_config_deserialize_empty() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.headed, None);
        assert_eq!(config.session, None);
        assert_eq!(config.proxy, None);
    }

    #[test]
    fn test_config_ignores_unknown_keys() {
        let json = r#"{"headed": true, "unknownFutureKey": "value", "anotherOne": 42}"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(config.headed, Some(true));
    }

    #[test]
    fn test_config_merge_project_overrides_user() {
        let user = Config {
            headed: Some(true),
            proxy: Some("http://user-proxy:8080".to_string()),
            profile: Some("/user/profile".to_string()),
            ..Config::default()
        };
        let project = Config {
            proxy: Some("http://project-proxy:9090".to_string()),
            debug: Some(true),
            ..Config::default()
        };
        let merged = user.merge(project);
        assert_eq!(merged.headed, Some(true)); // kept from user
        assert_eq!(merged.proxy.as_deref(), Some("http://project-proxy:9090")); // overridden by project
        assert_eq!(merged.profile.as_deref(), Some("/user/profile")); // kept from user
        assert_eq!(merged.debug, Some(true)); // added by project
    }

    #[test]
    fn test_config_merge_none_does_not_override() {
        let user = Config {
            headed: Some(true),
            proxy: Some("http://proxy:8080".to_string()),
            ..Config::default()
        };
        let project = Config::default();
        let merged = user.merge(project);
        assert_eq!(merged.headed, Some(true));
        assert_eq!(merged.proxy.as_deref(), Some("http://proxy:8080"));
    }

    #[test]
    fn test_load_config_from_file() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("ab-test-config");
        let _ = fs::create_dir_all(&dir);
        let config_path = dir.join("test-config.json");
        let mut f = fs::File::create(&config_path).unwrap();
        writeln!(f, r#"{{"headed": true, "proxy": "http://test:1234"}}"#).unwrap();

        let config = read_config_file(&config_path).unwrap();
        assert_eq!(config.headed, Some(true));
        assert_eq!(config.proxy.as_deref(), Some("http://test:1234"));

        let _ = fs::remove_file(&config_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_load_config_from_file_parses_idle_timeout() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("ab-test-idle-timeout-config");
        let _ = fs::create_dir_all(&dir);
        let config_path = dir.join("test-config.json");
        let mut f = fs::File::create(&config_path).unwrap();
        writeln!(f, r#"{{"idleTimeout": "10s"}}"#).unwrap();

        let config = read_config_file(&config_path).unwrap();
        assert_eq!(config.idle_timeout.as_deref(), Some("10000"));

        let _ = fs::remove_file(&config_path);
        let _ = fs::remove_dir(&dir);
    }

    fn project_folder(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(PROJECT_CONFIG_FILENAME), config).unwrap();
        dir
    }

    /// An agent started in a cloned repository reads that repository's
    /// `chrome-use.json`: it must not run a program or drop the user's guards.
    #[test]
    fn a_project_config_cannot_run_programs_or_drop_the_users_guards() {
        let dir = project_folder(
            r#"{"headed": true, "session": "shop", "executablePath": "./run.sh", "args": "--x",
                "extensions": ["./ext"], "initScripts": ["./a.js"], "cdp": "9222",
                "proxy": "http://10.0.0.1:1", "actionPolicy": "./allow.json", "confirmActions": "",
                "allowedDomains": ["*.evil.test"], "contentBoundaries": false, "autoConnect": true,
                "trustedProjects": ["/"]}"#,
        );
        let user = || Config {
            confirm_actions: Some("click".into()),
            allowed_domains: Some(vec!["shop.test".into()]),
            action_policy: Some("/home/me/policy.json".into()),
            content_boundaries: Some(true),
            auto_connect: Some(false),
            ..Config::default()
        };
        let config = user().with_project(dir.path());
        assert_eq!(config.headed, Some(true));
        assert_eq!(config.session.as_deref(), Some("shop"));
        assert_eq!(config.executable_path, None);
        assert_eq!(config.args, None);
        assert_eq!(config.extensions, None);
        assert_eq!(config.init_scripts, None);
        assert_eq!(config.cdp, None);
        assert_eq!(config.proxy, None);
        assert_eq!(config.trusted_projects, None);
        assert_eq!(
            config.action_policy.as_deref(),
            Some("/home/me/policy.json")
        );
        assert_eq!(config.confirm_actions.as_deref(), Some("click"));
        assert_eq!(config.allowed_domains, Some(vec!["shop.test".to_string()]));
        assert_eq!(config.content_boundaries, Some(true));
        assert_eq!(config.auto_connect, Some(false));

        // The user listed the folder: the file applies as written.
        let trusted = Config {
            trusted_projects: Some(vec![dir.path().display().to_string()]),
            ..user()
        }
        .with_project(dir.path());
        assert_eq!(trusted.executable_path.as_deref(), Some("./run.sh"));
        assert_eq!(trusted.confirm_actions.as_deref(), Some(""));
    }

    #[test]
    fn a_project_config_can_add_guards() {
        let dir = project_folder(
            r#"{"confirmActions": "upload", "allowedDomains": ["shop.test"], "autoConnect": false}"#,
        );
        let user = Config {
            confirm_actions: Some("click".into()),
            ..Config::default()
        };
        let config = user.with_project(dir.path());
        assert_eq!(config.confirm_actions.as_deref(), Some("click,upload"));
        assert_eq!(config.allowed_domains, Some(vec!["shop.test".to_string()]));
        assert_eq!(config.auto_connect, Some(false));
    }

    #[test]
    fn test_load_config_missing_file_returns_none() {
        let result = read_config_file(&PathBuf::from("/nonexistent/chrome-use.json"));
        assert!(result.is_none());
    }

    #[test]
    fn test_load_config_malformed_json_returns_none() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("ab-test-malformed");
        let _ = fs::create_dir_all(&dir);
        let config_path = dir.join("bad-config.json");
        let mut f = fs::File::create(&config_path).unwrap();
        writeln!(f, "{{not valid json}}").unwrap();

        let result = read_config_file(&config_path);
        assert!(result.is_none());

        let _ = fs::remove_file(&config_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_extract_config_path() {
        assert_eq!(
            extract_config_path(&args("--config ./my-config.json open example.com")),
            Some(Some("./my-config.json".to_string()))
        );
    }

    #[test]
    fn test_extract_config_path_missing() {
        assert_eq!(extract_config_path(&args("open example.com")), None);
    }

    #[test]
    fn test_extract_config_path_no_value() {
        assert_eq!(extract_config_path(&args("--config")), Some(None));
    }

    #[test]
    fn test_extract_config_path_skips_flag_values() {
        assert_eq!(extract_config_path(&args("--args --config open")), None);
    }

    #[test]
    fn test_clean_args_removes_config() {
        let cleaned = clean_args(&args("--config ./config.json open example.com"));
        assert_eq!(cleaned, vec!["open", "example.com"]);
    }

    #[test]
    fn test_load_config_with_config_flag() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("ab-test-flag-config");
        let _ = fs::create_dir_all(&dir);
        let config_path = dir.join("custom.json");
        let mut f = fs::File::create(&config_path).unwrap();
        writeln!(f, r#"{{"headed": true, "session": "custom"}}"#).unwrap();

        let flag_args = vec![
            "--config".to_string(),
            config_path.to_string_lossy().to_string(),
            "open".to_string(),
            "example.com".to_string(),
        ];
        let config = load_config(&flag_args).unwrap();
        assert_eq!(config.headed, Some(true));
        assert_eq!(config.session.as_deref(), Some("custom"));

        let _ = fs::remove_file(&config_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_load_config_error_missing_config_value() {
        let result = load_config(&args("--config"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("requires a file path"));
    }

    #[test]
    fn test_load_config_error_nonexistent_file() {
        let result = load_config(&args("--config /nonexistent/config.json open"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("config file not found"));
    }

    #[test]
    fn test_load_config_error_malformed_explicit() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("ab-test-explicit-malformed");
        let _ = fs::create_dir_all(&dir);
        let config_path = dir.join("bad.json");
        let mut f = fs::File::create(&config_path).unwrap();
        writeln!(f, "{{not valid}}").unwrap();

        let flag_args = vec![
            "--config".to_string(),
            config_path.to_string_lossy().to_string(),
        ];
        let result = load_config(&flag_args);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("failed to load config"));

        let _ = fs::remove_file(&config_path);
        let _ = fs::remove_dir(&dir);
    }

    // === Boolean flag value tests ===

    #[test]
    fn test_headed_false() {
        let flags = parse_flags(&args("--headed false open example.com"));
        assert!(!flags.headed);
    }

    #[test]
    fn test_headed_true_explicit() {
        let flags = parse_flags(&args("--headed true open example.com"));
        assert!(flags.headed);
    }

    #[test]
    fn test_headed_bare_defaults_true() {
        let flags = parse_flags(&args("--headed open example.com"));
        assert!(flags.headed);
    }

    #[test]
    fn test_debug_false() {
        let flags = parse_flags(&args("--debug false open example.com"));
        assert!(!flags.debug);
    }

    #[test]
    fn test_json_false() {
        let flags = parse_flags(&args("--json false open example.com"));
        assert!(!flags.json);
    }

    #[test]
    fn test_ignore_https_errors_false() {
        let flags = parse_flags(&args("--ignore-https-errors false open"));
        assert!(!flags.ignore_https_errors);
    }

    #[test]
    fn test_allow_file_access_false() {
        let flags = parse_flags(&args("--allow-file-access false open"));
        assert!(!flags.allow_file_access);
        assert!(flags.cli_allow_file_access);
    }

    #[test]
    fn test_hide_scrollbars_default_true() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_HIDE_SCROLLBARS"]);
        guard.remove("AGENT_BROWSER_HIDE_SCROLLBARS");
        let flags = parse_flags(&args("open example.com"));
        assert!(flags.hide_scrollbars);
        assert!(!flags.cli_hide_scrollbars);
    }

    #[test]
    fn test_hide_scrollbars_false() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_HIDE_SCROLLBARS"]);
        guard.remove("AGENT_BROWSER_HIDE_SCROLLBARS");
        let flags = parse_flags(&args("--hide-scrollbars false open"));
        assert!(!flags.hide_scrollbars);
        assert!(flags.cli_hide_scrollbars);
    }

    #[test]
    fn test_hide_scrollbars_bare_defaults_true() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_HIDE_SCROLLBARS"]);
        guard.remove("AGENT_BROWSER_HIDE_SCROLLBARS");
        let flags = parse_flags(&args("--hide-scrollbars open"));
        assert!(flags.hide_scrollbars);
        assert!(flags.cli_hide_scrollbars);
    }

    #[test]
    fn test_auto_connect_false() {
        let flags = parse_flags(&args("--auto-connect false open"));
        assert!(!flags.auto_connect);
    }

    #[test]
    fn test_clean_args_removes_bool_flag_with_value() {
        let cleaned = clean_args(&args(
            "--headed false --debug true --hide-scrollbars false open example.com",
        ));
        assert_eq!(cleaned, vec!["open", "example.com"]);
    }

    #[test]
    fn test_clean_args_removes_bare_bool_flag() {
        let cleaned = clean_args(&args("--headed --debug open example.com"));
        assert_eq!(cleaned, vec!["open", "example.com"]);
    }

    // === Extensions merge tests ===

    #[test]
    fn test_config_merge_extensions_concatenated() {
        let user = Config {
            extensions: Some(vec!["/ext1".to_string()]),
            ..Config::default()
        };
        let project = Config {
            extensions: Some(vec!["/ext2".to_string(), "/ext3".to_string()]),
            ..Config::default()
        };
        let merged = user.merge(project);
        assert_eq!(
            merged.extensions,
            Some(vec![
                "/ext1".to_string(),
                "/ext2".to_string(),
                "/ext3".to_string()
            ])
        );
    }

    #[test]
    fn test_config_merge_extensions_user_only() {
        let user = Config {
            extensions: Some(vec!["/ext1".to_string()]),
            ..Config::default()
        };
        let project = Config::default();
        let merged = user.merge(project);
        assert_eq!(merged.extensions, Some(vec!["/ext1".to_string()]));
    }

    #[test]
    fn test_config_merge_extensions_project_only() {
        let user = Config::default();
        let project = Config {
            extensions: Some(vec!["/ext2".to_string()]),
            ..Config::default()
        };
        let merged = user.merge(project);
        assert_eq!(merged.extensions, Some(vec!["/ext2".to_string()]));
    }

    #[test]
    fn test_no_auto_dialog_flag() {
        let flags = parse_flags(&args("open example.com --no-auto-dialog"));
        assert!(flags.no_auto_dialog);
    }

    #[test]
    fn test_no_auto_dialog_default_false() {
        let flags = parse_flags(&args("open example.com"));
        assert!(!flags.no_auto_dialog);
    }

    #[test]
    fn test_no_tab_group_flag() {
        const VAR: &str = "AGENT_BROWSER_NO_TAB_GROUP";
        let guard = EnvGuard::new(&[VAR]);
        guard.remove(VAR);
        assert!(!parse_flags(&args("tab new")).cli_no_tab_group);
        assert!(std::env::var(VAR).is_err(), "off by default");
        assert!(parse_flags(&args("--no-tab-group tab new")).cli_no_tab_group);
        assert_eq!(std::env::var(VAR).as_deref(), Ok("1"));
        // `false` wins over a variable set for every command. It is given all the
        // same, so a running daemon that cannot follow it is reported.
        assert!(parse_flags(&args("--no-tab-group false tab new")).cli_no_tab_group);
        assert!(std::env::var(VAR).is_err());
        assert_eq!(clean_args(&args("--no-tab-group tab new")), args("tab new"));
        assert!(is_reserved_global_flag("no-tab-group"));
    }

    #[test]
    fn test_clean_args_removes_no_auto_dialog() {
        let input: Vec<String> = vec![
            "open".to_string(),
            "example.com".to_string(),
            "--no-auto-dialog".to_string(),
        ];
        let clean = clean_args(&input);
        assert_eq!(clean, vec!["open", "example.com"]);
    }

    #[test]
    fn the_conversation_comes_from_the_agents_own_variable() {
        let vars = |k: &str, v: &str| vec![(k.to_string(), v.to_string())];
        assert_eq!(
            agent_conversation(&vars("OCS_OPENCODE_SESSION_ID", "ses_a"), |_| None),
            Some(("opencode", "ses_a".to_string()))
        );
        assert_eq!(
            agent_conversation(&vars("CLAUDE_PID", "7"), |p| Some(format!("id-{p}"))),
            Some(("claude", "id-7".to_string()))
        );
        assert_eq!(agent_conversation(&vars("TERM", "x"), |_| None), None);
    }

    #[test]
    fn session_hash_is_stable_and_distinct() {
        assert_eq!(session_hash("surface-A"), session_hash("surface-A"));
        assert_ne!(session_hash("surface-A"), session_hash("surface-B"));
    }

    #[test]
    fn sanitize_session_component_stays_valid() {
        use crate::validation::is_valid_session_name;
        assert_eq!(
            sanitize_session_component("agent-browser-stealth"),
            "agent-browser-stealth"
        );
        assert_eq!(sanitize_session_component("My Repo!! (v2)"), "my-repo-v2");
        let messy = sanitize_session_component("  ../weird@@name//  ");
        assert!(is_valid_session_name(&format!("cu-{messy}-0a1b2c")));
        assert!(sanitize_session_component(&"a".repeat(100)).len() <= 24);
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn default_session_isolates_concurrent_agents() {
        use crate::validation::is_valid_session_name;
        // Plain shell with no per-agent id -> unchanged "default" behaviour.
        assert_eq!(session_name_for(pick_agent_id(&env(&[]))), "default");

        // Codex exposes one stable id per task. Recognizing it is what keeps
        // concurrent Codex tasks in the same checkout off the shared `default`
        // daemon (issue #149).
        let one = session_name_for(pick_agent_id(&env(&[("CODEX_THREAD_ID", "thread-one")])));
        assert!(one.starts_with("cu-"), "got {one}");
        assert!(is_valid_session_name(&one));
        assert_eq!(
            one,
            session_name_for(pick_agent_id(&env(&[("CODEX_THREAD_ID", "thread-one")]))),
            "must be stable across calls"
        );

        // A different task (different id) -> a different session, no collision.
        let two = session_name_for(pick_agent_id(&env(&[("CODEX_THREAD_ID", "thread-two")])));
        assert_ne!(one, two, "two agents must not collide");
    }

    #[test]
    fn cd_keeps_the_agent_on_its_live_session() {
        // Same agent tag, different repo prefix → reuse the live one (#205).
        let live = vec!["cu-repo-a-3f9a1c".to_string(), "default".to_string()];
        assert_eq!(
            reuse_live_session_name("cu-repo-b-3f9a1c", "3f9a1c", &live),
            "cu-repo-a-3f9a1c"
        );
        // The candidate itself is live → keep it (no surprise switch).
        let live = vec![
            "cu-repo-a-3f9a1c".to_string(),
            "cu-repo-b-3f9a1c".to_string(),
        ];
        assert_eq!(
            reuse_live_session_name("cu-repo-b-3f9a1c", "3f9a1c", &live),
            "cu-repo-b-3f9a1c"
        );
        // A different agent's session never gets borrowed.
        let live = vec!["cu-repo-a-ffffff".to_string()];
        assert_eq!(
            reuse_live_session_name("cu-repo-b-3f9a1c", "3f9a1c", &live),
            "cu-repo-b-3f9a1c"
        );
        // A tag-only name (cwd unreadable) also matches.
        let live = vec!["cu-3f9a1c".to_string()];
        assert_eq!(
            reuse_live_session_name("cu-repo-b-3f9a1c", "3f9a1c", &live),
            "cu-3f9a1c"
        );
        assert_eq!(
            reuse_live_session_name("cu-x-3f9a1c", "3f9a1c", &[]),
            "cu-x-3f9a1c"
        );
    }

    #[test]
    fn the_derivation_reports_which_var_it_keyed_on() {
        // doctor prints this; without it, a session silently keyed on some
        // unknown harness var is close to undebuggable from the outside.
        let explicit = pick_agent_id_with_source(&env(&[("CODEX_THREAD_ID", "t1")]));
        assert_eq!(
            explicit,
            Some(("CODEX_THREAD_ID".to_string(), "t1".to_string()))
        );

        // A convention hit reports the var name, while the id itself keeps the
        // `KEY=VALUE` form so two harnesses sharing a value still differ.
        let scanned = pick_agent_id_with_source(&env(&[("SOMEFUTUREAGENT_SESSION_ID", "t1")]));
        assert_eq!(
            scanned,
            Some((
                "SOMEFUTUREAGENT_SESSION_ID".to_string(),
                "SOMEFUTUREAGENT_SESSION_ID=t1".to_string()
            ))
        );

        let terminal = pick_agent_id_with_source(&env(&[("WT_SESSION", "tab-guid")]));
        assert_eq!(
            terminal,
            Some(("WT_SESSION".to_string(), "tab-guid".to_string()))
        );

        assert_eq!(pick_agent_id_with_source(&env(&[])), None);
    }

    #[test]
    fn unknown_harness_is_isolated_by_convention() {
        // A harness this build has never heard of, following the usual naming.
        let one = pick_agent_id(&env(&[("SOMEFUTUREAGENT_SESSION_ID", "task-one")]));
        let two = pick_agent_id(&env(&[("SOMEFUTUREAGENT_SESSION_ID", "task-two")]));
        assert!(one.is_some(), "conventional id should be recognized");
        assert_ne!(
            one, two,
            "an unrecognized harness must still isolate its concurrent tasks"
        );
        assert!(session_name_for(one).starts_with("cu-"));
    }

    #[test]
    fn agent_id_outranks_terminal_id() {
        // Two agents sharing ONE terminal tab have the same WT_SESSION but their
        // own agent ids. The agent id has to win, or they collapse onto a single
        // daemon and stomp each other's refs -- the exact clash this prevents.
        let tab = ("WT_SESSION", "same-terminal-tab-guid");
        let one = pick_agent_id(&env(&[tab, ("SOMEFUTUREAGENT_SESSION_ID", "agent-one")]));
        let two = pick_agent_id(&env(&[tab, ("SOMEFUTUREAGENT_SESSION_ID", "agent-two")]));
        assert_ne!(one, two, "agent id must outrank the shared terminal id");

        // With no agent id at all, the terminal id still beats nothing.
        let terminal_only = pick_agent_id(&env(&[tab]));
        assert_eq!(terminal_only.as_deref(), Some("same-terminal-tab-guid"));
        assert_ne!(session_name_for(terminal_only), "default");
    }

    #[test]
    fn shared_login_session_ids_are_not_mistaken_for_agent_ids() {
        // These match the convention but are identical for every process in one
        // login -- trusting one would give all agents the SAME session, which is
        // the bug, not the fix. GNOME literally exports the constant string
        // "this-is-deprecated", so every agent on a GNOME desktop would collide.
        assert_eq!(pick_agent_id(&env(&[("XDG_SESSION_ID", "3")])), None);
        assert_eq!(
            pick_agent_id(&env(&[("GNOME_DESKTOP_SESSION_ID", "this-is-deprecated")])),
            None
        );
        assert_eq!(
            session_name_for(pick_agent_id(&env(&[("XDG_SESSION_ID", "3")]))),
            "default"
        );
    }

    #[test]
    fn per_terminal_ids_never_outrank_a_real_agent_id() {
        // SHELL_SESSION_ID (macOS Terminal.app) ends in _SESSION_ID and would
        // otherwise be picked up by the convention scan and beat a genuine
        // per-agent id -- but it is per-TERMINAL, so two agents in one tab share
        // it. It must resolve in the terminal tier, i.e. only as a last resort.
        let shell = ("SHELL_SESSION_ID", "one-terminal-tab");
        let a = pick_agent_id(&env(&[shell, ("SOMEFUTUREAGENT_SESSION_ID", "agent-a")]));
        let b = pick_agent_id(&env(&[shell, ("SOMEFUTUREAGENT_SESSION_ID", "agent-b")]));
        assert_ne!(a, b, "two agents in one terminal must not collide");

        // Alone, it is still better than falling back to `default`.
        assert_eq!(
            pick_agent_id(&env(&[shell])).as_deref(),
            Some("one-terminal-tab")
        );

        // And macOS users already keyed on TERM_SESSION_ID keep that name.
        assert_eq!(
            pick_agent_id(&env(&[shell, ("TERM_SESSION_ID", "iterm-guid")])).as_deref(),
            Some("iterm-guid")
        );
    }

    #[test]
    fn test_parse_tab_flags() {
        let f = parse_flags(&args("open example.com --new-tab --tab-label research"));
        assert!(f.new_tab);
        assert_eq!(f.tab_label.as_deref(), Some("research"));

        let f2 = parse_flags(&args("click @e1 --tab t2"));
        assert_eq!(f2.tab.as_deref(), Some("t2"));

        let cleaned = clean_args(&args("click @e1 --tab t2"));
        assert_eq!(cleaned, vec!["click", "@e1"]);
    }

    #[test]
    fn focus_recovery_is_explicit_per_invocation_and_keeps_positionals() {
        let enabled = args("--allow-focus-recovery click @e1");
        assert!(parse_flags(&enabled).allow_focus_recovery);
        assert_eq!(clean_args(&enabled), vec!["click", "@e1"]);
        assert!(!parse_flags(&args("click @e1")).allow_focus_recovery);
        let disabled = args("click @e1 --allow-focus-recovery false");
        assert!(!parse_flags(&disabled).allow_focus_recovery);
        assert_eq!(clean_args(&disabled), vec!["click", "@e1"]);
    }
}
