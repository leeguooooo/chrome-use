use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::io::{self, BufRead};

use crate::color;
use crate::flags::Flags;
use crate::validation::{is_valid_session_name, session_name_error};

/// Error type for command parsing with contextual information
#[derive(Debug)]
pub enum ParseError {
    /// Command does not exist
    UnknownCommand { command: String },
    /// Command exists but subcommand is invalid
    UnknownSubcommand {
        subcommand: String,
        valid_options: &'static [&'static str],
    },
    /// Command/subcommand exists but required arguments are missing
    MissingArguments {
        context: String,
        usage: &'static str,
    },
    /// Argument exists but has an invalid value
    InvalidValue {
        message: String,
        usage: &'static str,
    },
    /// Invalid session name (path traversal or invalid characters)
    InvalidSessionName { name: String },
}

const UPLOAD_USAGE: &str = "upload <selector> <files...> [--expect-origin <https://host>]";

/// The origin `upload --expect-origin` names: scheme and host (and port), as a
/// page's own `origin` spells it. A path, a login or an unreadable value is
/// refused rather than trimmed, so nobody believes the path was checked.
pub(crate) fn upload_origin(value: &str) -> Result<String, ParseError> {
    let refused = || ParseError::InvalidValue {
        message: format!(
            "--expect-origin takes a site such as https://example.com, not \"{value}\""
        ),
        usage: UPLOAD_USAGE,
    };
    let authority = value.split_once("://").ok_or_else(refused)?.1;
    if authority.trim_end_matches('/').is_empty()
        || authority
            .strip_suffix('/')
            .unwrap_or(authority)
            .contains(['/', '@', '\\'])
        || value.chars().any(char::is_whitespace)
    {
        return Err(refused());
    }
    let url = url::Url::parse(value).map_err(|_| refused())?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if !plain {
        return Err(refused());
    }
    Ok(url.origin().ascii_serialization())
}

const PICK_USAGE: &str =
    "pick <selector|@ref> --option \"<text>\"  (or: pick <selector|@ref> \"<text>\")";

const TAB_LIST_USAGE: &str = "tab list [--full] [--all [--limit <n>] [--match <text>] \
     [--host <hostname>] [--owner self|session|user]]";

/// `tab list [--full] [--all [--limit <n>] ...]`. `--all` lists every tab in
/// the connected profile (read-only). `--limit` bounds the rows and the
/// filter flags narrow them; all of those need `--all`, and a filter token
/// anywhere else is refused instead of being ignored.
pub(crate) fn tab_list_command(
    id: &str,
    rest: &[&str],
) -> Result<(Value, crate::native::browser::TabListFilter), ParseError> {
    let invalid = |message: String| ParseError::InvalidValue {
        message,
        usage: TAB_LIST_USAGE,
    };
    let mut cmd = json!({ "id": id, "action": "tab_list" });
    let mut saw_list = false;
    let mut args = rest.iter().copied();
    while let Some(arg) = args.next() {
        match arg {
            "list" if !saw_list => saw_list = true,
            // parse_flags handles this switch, but clean_args keeps it
            // because other commands can take it as literal text.
            "--no-choosebrowser" => {}
            "--full" => cmd["full"] = json!(true),
            "--all" => cmd["all"] = json!(true),
            "--limit" if cmd.get("limit").is_none() => {
                let rows = args
                    .next()
                    .and_then(|n| n.parse::<u64>().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| invalid("--limit needs a positive number of rows".into()))?;
                cmd["limit"] = json!(rows);
            }
            "--match" | "--host" | "--owner" => {
                let value = args
                    .next()
                    .filter(|v| !v.starts_with('-'))
                    .ok_or_else(|| invalid(format!("{arg} needs a value")))?;
                let key = &arg[2..];
                if let Some(values) = cmd[key].as_array_mut() {
                    values.push(json!(value));
                } else {
                    cmd[key] = json!([value]);
                }
            }
            _ => return Err(invalid(format!("tab list: unexpected argument {arg:?}"))),
        }
    }
    if cmd.get("limit").is_some() && cmd.get("all").is_none() {
        return Err(invalid("--limit applies to `tab list --all` only".into()));
    }
    let filter = crate::native::browser::TabListFilter::from_command(&cmd).map_err(invalid)?;
    Ok((cmd, filter))
}

/// `pick` arguments: `<target> --option <text…>` or the positional sugar
/// `<target> <text…>`. A stray word between the target and `--option`, or an
/// unknown flag in the positional form, is ambiguous and refused rather than
/// guessed at.
fn parse_pick_args(rest: &[&str]) -> Result<(String, String), ParseError> {
    let missing = || ParseError::MissingArguments {
        context: "pick".to_string(),
        usage: PICK_USAGE,
    };
    let sel = match rest.first() {
        Some(s) if *s != "--option" && *s != "-o" => *s,
        _ => return Err(missing()),
    };
    let opt_pos = rest.iter().position(|a| *a == "--option" || *a == "-o");
    let option = match opt_pos {
        Some(p) => {
            if p != 1 {
                return Err(ParseError::InvalidValue {
                    message: format!(
                        "pick: unexpected {:?} before --option; give the target, then --option and the option text",
                        rest[1..p].join(" ")
                    ),
                    usage: PICK_USAGE,
                });
            }
            rest[p + 1..].join(" ")
        }
        None => {
            if let Some(flag) = rest[1..].iter().find(|a| a.starts_with("--")) {
                return Err(ParseError::InvalidValue {
                    message: format!("pick: unknown flag {flag:?}"),
                    usage: PICK_USAGE,
                });
            }
            rest[1..].join(" ")
        }
    };
    if option.trim().is_empty() {
        return Err(missing());
    }
    Ok((sel.to_string(), option))
}

const SCROLL_UNTIL_USAGE: &str = "scroll [direction] [amount] --until <selector|@ref|text=…> \
     [--until-text <text>] [--max-steps <n>] [--timeout <ms>] [--selector <container>]";

const SCREENSHOT_USAGE: &str = "screenshot [selector|@ref] [path] | screenshot [path] \
     --selector <selector|@ref>  [--full] [--clip x,y,w,h] [--tab <t>] [--max-width <px>] \
     [--max-height <px>] [--scale <0..1>] [--full-res] [--base64]";

/// Whether a screenshot positional can only be an output image path, so it
/// may be taken as the path even when it comes first (`screenshot out.png
/// main`). Deliberately narrow: it must end in an image extension and must
/// not be shaped like a selector. CSS starts with `.`, `#`, `@` or carries
/// `[`; XPath starts with `/` too, so `//main` and anything with `(` or
/// `[` stays a selector. Everything else keeps the old selector-first order.
/// The error for a `connect` argument that is neither a port nor a URL. A
/// flag there (`connect --install`, which an old `extension status` hint
/// told people to run) gets the commands that do exist.
fn connect_endpoint_error(endpoint: &str) -> String {
    if endpoint.starts_with('-') {
        format!(
            "Invalid value: '{endpoint}' is not a valid port number or URL — `connect` takes a \
             CDP port or URL. To install the extension run `chrome-use extension install`; to \
             connect a Chrome profile, `chrome-use connect --browser <profile>`."
        )
    } else {
        format!("Invalid value: '{endpoint}' is not a valid port number or URL")
    }
}

fn screenshot_arg_is_image_path(s: &str) -> bool {
    let relative = s.starts_with("./") || s.starts_with("../");
    if !relative && (s.starts_with('.') || s.starts_with('#') || s.starts_with('@')) {
        return false;
    }
    if s.starts_with("//") || s.contains('[') || s.contains('(') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp"]
        .iter()
        .any(|e| lower.ends_with(e))
}

/// Top-level commands an agent is likely to mistype, used for "did you mean"
/// suggestions on an unknown command (issue #29). Not exhaustive — just the
/// common verbs plus a few known wrong-guesses mapped to the real command.
const KNOWN_COMMANDS: &[&str] = &[
    "open",
    "navigate",
    "addinitscript",
    "removeinitscript",
    "read",
    "expect",
    "extract",
    "script",
    "teach",
    "form",
    "click",
    "fill",
    "type",
    "press",
    "snapshot",
    "a11y",
    "screenshot",
    "eval",
    "get",
    "text",
    "html",
    "frames",
    "diagnose",
    "find",
    "wait",
    "scroll",
    "hover",
    "select",
    "select-text",
    "paste",
    "check",
    "uncheck",
    "tab",
    "tabs",
    "close",
    "back",
    "forward",
    "reload",
    "sessions",
    "status",
    "daemon",
    "doctor",
    "diag",
    "upgrade",
    "connect",
    "cookies",
    "mouse",
    "keyboard",
    "stream",
    "frame",
    "profiles",
    "title",
    "url",
    "is",
    "drag",
    "solve-slider",
    "dialog",
    "upload",
    "download",
    "download-url",
    "downloads",
    "site",
    "box",
    "adopt",
    "canvas",
    "viewport",
    "resize",
    "keep",
    "done",
];

/// Parse a `drag` offset argument: `60`, `+60`, `-12`, or `60,-3` (dx[,dy]).
/// Returns `None` for anything that isn't a pure pixel offset — those fall
/// through to the normal ref/selector/text target path.
fn parse_drag_offset(s: &str) -> Option<(f64, f64)> {
    let s = s.trim();
    let (dx_str, dy_str) = match s.split_once(',') {
        Some((x, y)) => (x.trim(), Some(y.trim())),
        None => (s, None),
    };
    // Reject empties and bare signs; require the whole token to be numeric so a
    // selector like `.foo` or `@e5` never gets mistaken for an offset.
    let dx: f64 = dx_str.parse().ok()?;
    let dy: f64 = match dy_str {
        Some(y) => y.parse().ok()?,
        None => 0.0,
    };
    if !dx.is_finite() || !dy.is_finite() {
        return None;
    }
    Some((dx, dy))
}

/// Levenshtein distance, capped — small inputs only (command names).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Whether `name` is a command the parser knows.
pub fn is_known_command(name: &str) -> bool {
    KNOWN_COMMANDS.contains(&name)
}

/// Commands agents reach for that do not exist, mapped to the one that does
/// what they meant. Seen in real sessions; edit distance alone suggested
/// `is` for `js`.
fn guessed_command(input: &str) -> Option<&'static str> {
    Some(match input.to_lowercase().as_str() {
        "js" | "javascript" | "exec" | "execute" | "evaluate" | "run" => "eval '<js>'",
        "requests" | "request" | "xhr" => "network requests",
        "har" => "network har start   (then `network har stop <path>`)",
        "logs" | "log" | "console-logs" => "console",
        "links" => "snapshot -i -f link   (links are listed as `link \"…\" [ref=eN]`)",
        "innertext" | "page-text" => "get text body   (or `read` for the main content)",
        _ => return None,
    })
}

/// Closest known command within a small edit distance, or a prefix/substring
/// match — `None` if nothing is close enough to suggest confidently.
fn nearest_command(input: &str) -> Option<String> {
    let lower = input.to_lowercase();
    // Exact prefix/substring hits first (e.g. "session" -> "sessions").
    if let Some(c) = KNOWN_COMMANDS
        .iter()
        .find(|c| c.starts_with(&lower) || lower.starts_with(**c))
    {
        return Some(c.to_string());
    }
    // Tolerance scales with length: short words get distance 1, longer get 2.
    let max_dist = if lower.len() <= 4 { 1 } else { 2 };
    KNOWN_COMMANDS
        .iter()
        .map(|c| (*c, edit_distance(&lower, c)))
        .filter(|(_, d)| *d <= max_dist)
        .min_by_key(|(_, d)| *d)
        .map(|(c, _)| c.to_string())
}

impl ParseError {
    pub fn format(&self) -> String {
        match self {
            ParseError::UnknownCommand { command } => match guessed_command(command)
                .map(|g| format!("Use: chrome-use {g}"))
                .or_else(|| {
                    nearest_command(command).map(|c| format!("Did you mean: chrome-use {c}?"))
                }) {
                Some(next) => format!("Unknown command: {command}\n{next}"),
                None => format!("Unknown command: {command}"),
            },
            ParseError::UnknownSubcommand {
                subcommand,
                valid_options,
            } => {
                format!(
                    "Unknown subcommand: {}\nValid options: {}",
                    subcommand,
                    valid_options.join(", ")
                )
            }
            ParseError::MissingArguments { context, usage } => {
                format!(
                    "Missing arguments for: {}\nUsage: chrome-use {}",
                    context, usage
                )
            }
            ParseError::InvalidValue { message, usage } => {
                format!("{}\nUsage: chrome-use {}", message, usage)
            }
            ParseError::InvalidSessionName { name } => session_name_error(name),
        }
    }
}

/// `upload`'s file path as Chrome must get it: absolute. A relative path is
/// joined to `cwd`; anything else is returned as given.
pub fn resolve_upload_path(file: &str, cwd: Option<&std::path::Path>) -> String {
    match cwd {
        Some(dir) if std::path::Path::new(file).is_relative() => {
            dir.join(file).to_string_lossy().into_owned()
        }
        _ => file.to_string(),
    }
}

pub fn gen_id() -> String {
    format!(
        "r{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros()
            % 1000000
    )
}

/// Parse a cookies file in one of three auto-detected formats:
///
/// 1. JSON array — `[{"name":"x","value":"y"}, ...]`
/// 2. cURL dump  — the output of DevTools → Network → Copy → Copy as cURL
///    (the Cookie header is extracted from `-H 'cookie: ...'` or
///    `-b '...'`/`--cookie '...'`)
/// 3. Bare cookie header — `name=value; name2=value2`
///
/// Returns a JSON array of cookie objects (each `{ name, value }`) suitable
/// for the `cookies_set` daemon action. Error text never echoes the secret
/// value.
pub fn parse_curl_cookies(raw: &str) -> Result<Vec<Value>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("cookies file is empty".to_string());
    }

    if trimmed.starts_with('[') {
        let arr: Vec<Value> = serde_json::from_str(trimmed)
            .map_err(|e| format!("cookies JSON parse error: {}", e))?;
        let mut out = Vec::with_capacity(arr.len());
        for (i, c) in arr.into_iter().enumerate() {
            let name = c
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("cookies[{}] missing string name", i))?;
            let value = c
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("cookies[{}] missing string value", i))?;
            let mut cookie = json!({ "name": name, "value": value });
            let obj = cookie.as_object_mut().unwrap();
            // Preserve any CDP Network.setCookie attributes present on the
            // source object so a full auth state round-trips: httpOnly session
            // tokens, per-domain cookies (a single export spans .chatgpt.com,
            // .openai.com, ...), and secure/sameSite/expiry. A bare
            // {name,value} export is unchanged. Common aliases from DevTools /
            // EditThisCookie / extension exports are accepted.
            if let Some(v) = c.get("url").and_then(|v| v.as_str()) {
                obj.insert("url".into(), json!(v));
            }
            if let Some(v) = c.get("domain").and_then(|v| v.as_str()) {
                obj.insert("domain".into(), json!(v));
            }
            if let Some(v) = c.get("path").and_then(|v| v.as_str()) {
                obj.insert("path".into(), json!(v));
            }
            if let Some(v) = c.get("secure").and_then(|v| v.as_bool()) {
                obj.insert("secure".into(), json!(v));
            }
            if let Some(v) = c
                .get("httpOnly")
                .or_else(|| c.get("httponly"))
                .or_else(|| c.get("http_only"))
                .and_then(|v| v.as_bool())
            {
                obj.insert("httpOnly".into(), json!(v));
            }
            if let Some(v) = c
                .get("sameSite")
                .or_else(|| c.get("samesite"))
                .or_else(|| c.get("same_site"))
                .and_then(|v| v.as_str())
            {
                let norm = match v.to_lowercase().as_str() {
                    "strict" => "Strict",
                    "lax" => "Lax",
                    "none" | "no_restriction" => "None",
                    _ => "",
                };
                if !norm.is_empty() {
                    obj.insert("sameSite".into(), json!(norm));
                }
            }
            // CDP `expires` is seconds since the Unix epoch (f64). Accept
            // `expires` or EditThisCookie's `expirationDate`.
            if let Some(v) = c
                .get("expires")
                .or_else(|| c.get("expirationDate"))
                .and_then(|v| v.as_f64())
            {
                if v > 0.0 {
                    obj.insert("expires".into(), json!(v));
                }
            }
            out.push(cookie);
        }
        return Ok(out);
    }

    // Heuristic: cURL commands start with `curl` followed by space/quote.
    let looks_like_curl = {
        let head: String = trimmed.chars().take(5).collect::<String>().to_lowercase();
        head.starts_with("curl") && head.len() > 4 && {
            let c = head.chars().nth(4).unwrap();
            c.is_whitespace() || c == '\'' || c == '"'
        }
    };

    let header = if looks_like_curl {
        extract_cookie_header_from_curl(trimmed).ok_or_else(|| {
            "no Cookie header found in this cURL - right-click an authenticated request in DevTools → Network → Copy → Copy as cURL".to_string()
        })?
    } else {
        trimmed.to_string()
    };

    parse_cookie_header(&header)
}

fn extract_cookie_header_from_curl(curl: &str) -> Option<String> {
    // Strip bash (`\`) and cmd (`^`) line continuations so -H is on one line.
    let joined = curl
        .replace("\\\r\n", " ")
        .replace("\\\n", " ")
        .replace("^\r\n", " ")
        .replace("^\n", " ");
    if let Some(v) = match_quoted_arg(&joined, "-H", Some("cookie")) {
        return Some(v);
    }
    if let Some(v) = match_quoted_arg(&joined, "-b", None) {
        return Some(v);
    }
    if let Some(v) = match_quoted_arg(&joined, "--cookie", None) {
        return Some(v);
    }
    None
}

/// Find `flag <quote>[header:]value<quote>` in haystack and return the value.
/// When `expect_header` is set, the quoted value must start with that header
/// name followed by a colon (case-insensitive) and the prefix is stripped.
fn match_quoted_arg(haystack: &str, flag: &str, expect_header: Option<&str>) -> Option<String> {
    let bytes = haystack.as_bytes();
    let flag_b = flag.as_bytes();
    let mut i = 0;
    while i + flag_b.len() < bytes.len() {
        if &bytes[i..i + flag_b.len()] != flag_b {
            i += 1;
            continue;
        }
        // Must be at a word boundary on the left (start of string or whitespace).
        if i > 0 && !bytes[i - 1].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let mut j = i + flag_b.len();
        // Require a whitespace separator after the flag.
        if j >= bytes.len() || !bytes[j].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() {
            return None;
        }
        let quote = bytes[j];
        if quote != b'\'' && quote != b'"' {
            i = j;
            continue;
        }
        let start = j + 1;
        let mut k = start;
        while k < bytes.len() && bytes[k] != quote {
            k += 1;
        }
        if k >= bytes.len() {
            return None;
        }
        let value = String::from_utf8_lossy(&bytes[start..k]).into_owned();
        if let Some(header) = expect_header {
            let lower = value.to_lowercase();
            let prefix = format!("{}:", header.to_lowercase());
            if let Some(stripped) = lower.strip_prefix(&prefix) {
                let _ = stripped;
                return Some(value[prefix.len()..].trim().to_string());
            }
            i = k + 1;
            continue;
        }
        return Some(value);
    }
    None
}

fn parse_cookie_header(header: &str) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for piece in header.split(';') {
        let piece = piece.trim();
        let Some(eq) = piece.find('=') else { continue };
        let name = piece[..eq].trim();
        let value = piece[eq + 1..].trim();
        if !name.is_empty() {
            out.push(json!({ "name": name, "value": value }));
        }
    }
    if out.is_empty() {
        return Err("no cookies found in input".to_string());
    }
    Ok(out)
}

const CLIPBOARD_FLAG: &str = "--allow-clipboard-fallback";
const CLIPBOARD_USAGE: &str = "fill <selector> <text> [--allow-clipboard-fallback] | get value <selector> [--allow-clipboard-fallback]";

/// Mandatory editor arguments are data, including a text value that happens
/// to equal a flag. Only a final optional token before `--` grants permission.
fn editor_clipboard_args<'a>(
    args: &[&'a str],
    required: usize,
) -> Result<(Vec<&'a str>, bool), ParseError> {
    let boundary = args.iter().position(|a| *a == "--").unwrap_or(args.len());
    let mut allow = false;
    for (index, arg) in args.iter().enumerate().take(boundary).skip(required) {
        if arg.starts_with("--allow-clipboard-fallback=") {
            return Err(ParseError::InvalidValue {
                message: "--allow-clipboard-fallback takes no value".into(),
                usage: CLIPBOARD_USAGE,
            });
        }
        if *arg == CLIPBOARD_FLAG {
            if index + 1 != boundary || allow {
                return Err(ParseError::InvalidValue {
                    message:
                        "--allow-clipboard-fallback takes no value and must be the last option"
                            .into(),
                    usage: CLIPBOARD_USAGE,
                });
            }
            allow = true;
        }
    }
    let rest = args
        .iter()
        .enumerate()
        .filter_map(|(i, a)| {
            if i == boundary || (allow && i + 1 == boundary) {
                None
            } else {
                Some(*a)
            }
        })
        .collect();
    Ok((rest, allow))
}

/// A URL for `tab new`: without a scheme it is a web address, as for `open`.
/// Chrome would read it as a path inside the extension that opens the tab.
fn with_scheme(url: &str) -> String {
    let scheme = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    };
    let opaque = ["about", "data", "file", "blob", "javascript", "view-source"];
    let has_scheme = url.split_once("://").is_some_and(|(s, _)| scheme(s))
        || url
            .split_once(':')
            .is_some_and(|(s, _)| opaque.contains(&s.to_ascii_lowercase().as_str()));
    if has_scheme {
        url.to_string()
    } else {
        format!("https://{url}")
    }
}

pub fn parse_command(args: &[String], flags: &Flags) -> Result<Value, ParseError> {
    let mut result = parse_command_inner(args, flags)?;
    stamp_command_flags(&mut result, flags);
    Ok(result)
}

/// The per-command global flags `parse_command` stamps onto a parsed action.
fn stamp_command_flags(result: &mut Value, flags: &Flags) {
    // Permission travels on each request, including to an already-running daemon.
    if flags.allow_focus_recovery {
        result["allowFocusRecovery"] = json!(true);
    }

    // Inject AGENT_BROWSER_DEFAULT_TIMEOUT into any wait-family command that
    // doesn't already carry an explicit timeout. Centralised here so that new
    // wait variants automatically inherit the default without per-variant wiring.
    let is_wait = result
        .get("action")
        .and_then(|a| a.as_str())
        .is_some_and(|action| action.starts_with("wait"));
    if is_wait {
        if result.get("timeout").is_none() {
            if let Some(t) = flags.default_timeout {
                result["timeout"] = json!(t);
            }
        }
        // A wait may outlast the socket read's default budget (the daemon's
        // 30 s plus a margin): give the read room past the wait's own timeout,
        // so the daemon's answer (success or "timed out") is what arrives.
        if result.get("timeout_ms").is_none() {
            if let Some(t) = result.get("timeout").and_then(|v| v.as_u64()) {
                let read_ms = t.saturating_add(10_000);
                if read_ms > 30_000 {
                    result["timeout_ms"] = json!(read_ms);
                }
            }
        }
    }

    // Action guards (#65 followup): stamp the `--if-present`/`--optional` flag onto
    // the action so the daemon turns an "element absent" error into a skip.
    if flags.if_present {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("ifPresent".to_string(), json!(true));
        }
    }
    // `--observe`: stamp so the daemon returns the post-action a11y delta.
    if flags.observe {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("observe".to_string(), json!(true));
        }
    }
    // `--settle-ms` / `--no-settle` (issue #228): ceiling on the adaptive wait
    // an observation makes before capturing. Stamped rather than read from the
    // environment in the daemon so a per-command override actually reaches it —
    // the daemon is a long-lived process that does not see this run's flags.
    if let Some(ms) = flags.settle_ms {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("settleMs".to_string(), json!(ms));
        }
    }
    // `--with-screenshot <path>` (issue #229): structure and pixels from one
    // call, and — because both are taken after the same settle — from one
    // moment. Two separately-waited captures would describe two different
    // states, which is worse than not combining them at all.
    if let Some(ref path) = flags.with_screenshot {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("withScreenshot".to_string(), json!(path));
        }
    }

    if flags.new_tab {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("newTab".to_string(), json!(true));
        }
    }
    if let Some(ref t) = flags.tab {
        if let Some(obj) = result.as_object_mut() {
            if !obj.contains_key("tabId") && !obj.contains_key("tab") {
                obj.insert("tabId".to_string(), json!(t));
            }
            // `--tab <handle> --force`: act on a tab the session does not own
            // (the user's own), in place, only on the user's request.
            if flags.tab_force {
                obj.insert("forceTab".to_string(), json!(true));
            }
        }
    }
    if let Some(ref lbl) = flags.tab_label {
        if let Some(obj) = result.as_object_mut() {
            if !obj.contains_key("label") {
                obj.insert("label".to_string(), json!(lbl));
            }
        }
    }
}

const BATCH_STEP_USAGE: &str = "batch \"<command> [args] [--observe] [--no-settle] \
     [--settle-ms <ms>] [--with-screenshot <path>] [--if-present] [--new-tab] [--tab <t>]\" ...";

/// Parse one `batch` step the way the same words would parse as their own
/// command line.
///
/// A step used to go straight to `parse_command` with the batch's flags and
/// its words uncleaned, so a per-step `--observe` (`batch "click @e8
/// --observe"`) was never recognised as a flag: the subcommand parser ignored
/// it and the step returned without an observation, silently. Per-command
/// flags written inside a step now apply to that step; flags that configure
/// the whole session (`--headed`, `--profile`, ...) cannot change mid-batch and
/// are refused with a pointer to put them before `batch`. `--json` is accepted
/// and has no per-step meaning: output mode belongs to the batch.
pub fn parse_batch_step(step: &[String], flags: &Flags) -> Result<Value, ParseError> {
    // `None` inherits the batch's own flag; an explicit `false` in the step
    // overrides it (`--if-present batch "click #x --if-present false"` must
    // fail on a missing element, not skip it).
    let mut observe: Option<bool> = None;
    let mut if_present: Option<bool> = None;
    let mut settle_ms: Option<u64> = None;
    let mut with_screenshot: Option<String> = None;
    let mut new_tab: Option<bool> = None;
    let mut tab: Option<String> = None;
    let mut tab_label: Option<String> = None;
    let bool_value = |i: usize| -> Option<bool> {
        match step.get(i + 1).map(String::as_str) {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        }
    };
    let value = |i: usize, flag: &str| -> Result<String, ParseError> {
        step.get(i + 1)
            .cloned()
            .ok_or_else(|| ParseError::InvalidValue {
                message: format!("{flag} in a batch step needs a value"),
                usage: BATCH_STEP_USAGE,
            })
    };
    let mut i = 0;
    while i < step.len() {
        let arg = step[i].as_str();
        if arg == "--" {
            break;
        }
        match arg {
            "--observe" => observe = Some(bool_value(i).inspect(|_| i += 1).unwrap_or(true)),
            "--if-present" | "--optional" => {
                if_present = Some(bool_value(i).inspect(|_| i += 1).unwrap_or(true))
            }
            "--no-settle" => settle_ms = Some(0),
            "--settle-ms" => {
                let v = value(i, arg)?;
                settle_ms = Some(v.parse().map_err(|_| ParseError::InvalidValue {
                    message: format!("--settle-ms expects milliseconds, got '{v}'"),
                    usage: BATCH_STEP_USAGE,
                })?);
                i += 1;
            }
            "--with-screenshot" => {
                with_screenshot = Some(value(i, arg)?);
                i += 1;
            }
            "--new-tab" => new_tab = Some(bool_value(i).inspect(|_| i += 1).unwrap_or(true)),
            "--tab" => {
                tab = Some(value(i, arg)?);
                i += 1;
            }
            "--tab-label" => {
                tab_label = Some(value(i, arg)?);
                i += 1;
            }
            "--json" => {}
            other
                if crate::flags::GLOBAL_BOOL_FLAGS.contains(&other)
                    || crate::flags::GLOBAL_FLAGS_WITH_VALUE.contains(&other) =>
            {
                return Err(ParseError::InvalidValue {
                    message: format!(
                        "`{other}` configures the whole session and cannot change inside a \
                         batch step; pass it before `batch`"
                    ),
                    usage: BATCH_STEP_USAGE,
                });
            }
            _ => {}
        }
        i += 1;
    }

    let clean = crate::flags::clean_args(step);
    let mut cmd = parse_command_inner(&clean, flags)?;
    // A step's `--tab` may replace the tab the batch inherited, never the
    // command's own target: `tab close t1 --tab t2` must not close t2. Same
    // value is fine; a different one is refused rather than guessed between.
    if let (Some(t), Some(obj)) = (tab.as_ref(), cmd.as_object_mut()) {
        let own = obj
            .get("tabId")
            .or_else(|| obj.get("tab"))
            .filter(|v| !v.is_null())
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| v.to_string())
            });
        match own {
            Some(own) if own != *t => {
                return Err(ParseError::InvalidValue {
                    message: format!(
                        "this step names tab {own} and also --tab {t}; drop one of them"
                    ),
                    usage: BATCH_STEP_USAGE,
                });
            }
            Some(_) => {}
            None => {
                obj.insert("tabId".to_string(), json!(t));
            }
        }
    }
    stamp_command_flags(&mut cmd, flags);
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(o) = observe {
            obj.insert("observe".to_string(), json!(o));
        }
        if let Some(p) = if_present {
            obj.insert("ifPresent".to_string(), json!(p));
        }
        if let Some(ms) = settle_ms {
            obj.insert("settleMs".to_string(), json!(ms));
        }
        if let Some(path) = with_screenshot {
            obj.insert("withScreenshot".to_string(), json!(path));
        }
        if let Some(nt) = new_tab {
            obj.insert("newTab".to_string(), json!(nt));
        }
        if let Some(l) = tab_label {
            obj.insert("label".to_string(), json!(l));
        }
    }
    Ok(cmd)
}

fn parse_command_inner(args: &[String], flags: &Flags) -> Result<Value, ParseError> {
    if args.is_empty() {
        return Err(ParseError::MissingArguments {
            context: "".to_string(),
            usage: "<command> [args...]",
        });
    }

    let cmd = args[0].as_str();
    let rest: Vec<&str> = args[1..].iter().map(|s| s.as_str()).collect();
    let editor_command = cmd == "fill" || (cmd == "get" && rest.first() == Some(&"value"));
    if !editor_command
        && rest
            .iter()
            .take_while(|a| **a != "--")
            .any(|a| *a == CLIPBOARD_FLAG || a.starts_with("--allow-clipboard-fallback="))
    {
        return Err(ParseError::InvalidValue {
            message: "--allow-clipboard-fallback is supported only by fill and get value".into(),
            usage: CLIPBOARD_USAGE,
        });
    }

    let id = gen_id();

    if flags.cli_annotate && cmd != "screenshot" {
        eprintln!(
            "{} --annotate only applies to the screenshot command",
            color::warning_indicator()
        );
    }

    match cmd {
        // === Navigation ===
        // Maps to "navigate" action in protocol; reflected in ACTION_CATEGORIES in action-policy.ts
        "open" | "goto" | "navigate" => {
            // `open` without a URL launches the browser but stays on
            // about:blank. Lets agents set up routes, cookies, or init
            // scripts before the first real navigation (see `batch`).
            // `goto` and `navigate` still require a URL since those verbs
            // imply the navigation itself.
            // The URL is the first positional arg, skipping flags AND any value
            // consumed by `--wait-until` (so it isn't mistaken for the URL).
            let first_url = {
                let mut url = None;
                let mut skip_next = false;
                for a in &rest {
                    if skip_next {
                        skip_next = false;
                        continue;
                    }
                    if *a == "--wait-until"
                        || *a == "--label"
                        || *a == "--tab-label"
                        || *a == "--tab"
                    {
                        skip_next = true;
                        continue;
                    }
                    if !a.starts_with("--") && *a != "-t" && !a.starts_with('-') {
                        url = Some(a);
                        break;
                    }
                }
                url
            };
            let url = match first_url {
                Some(u) => *u,
                None if cmd == "open" => {
                    return Ok(json!({ "id": id, "action": "launch", "headless": !flags.headed }));
                }
                None => {
                    return Err(ParseError::MissingArguments {
                        context: cmd.to_string(),
                        usage: "goto <url>",
                    });
                }
            };
            let url_lower = url.to_lowercase();
            let url = if url_lower.starts_with("http://")
                || url_lower.starts_with("https://")
                || url_lower.starts_with("about:")
                || url_lower.starts_with("data:")
                || url_lower.starts_with("file:")
                || url_lower.starts_with("chrome-extension://")
                || url_lower.starts_with("chrome://")
            {
                url.to_string()
            } else {
                format!("https://{}", url)
            };
            let mut nav_cmd = json!({ "id": id, "action": "navigate", "url": url });
            if flags.provider.is_some() {
                nav_cmd["waitUntil"] = json!("none");
            }
            // `--new-tab` / `-t`: open URL in a fresh tab instead of navigating the
            // active tab, even when a tab already shows the page
            if rest.iter().any(|a| *a == "--new-tab" || *a == "-t") {
                nav_cmd["newTab"] = json!(true);
            }
            if let Some(i) = rest
                .iter()
                .position(|a| *a == "--label" || *a == "--tab-label")
            {
                if let Some(lbl) = rest.get(i + 1) {
                    nav_cmd["label"] = json!(lbl);
                }
            }
            // `--reuse-tab`: adopt an existing tab already on this URL instead of
            // navigating/spawning a new one (issue #21 — avoids duplicate tabs on
            // rebind, preserves in-page state).
            if rest.iter().any(|a| *a == "--reuse-tab" || *a == "--reuse") {
                nav_cmd["reuseTab"] = json!(true);
            }
            // `--prefer-spa`: when the page is already on the target's origin and
            // an in-page link points at the target, click it instead of doing a
            // full navigation (#311). Opt-in, because a client-side route can
            // leave stale state a reload would have cleared.
            if rest.contains(&"--prefer-spa") {
                nav_cmd["preferSpa"] = json!(true);
            }
            // Explicit readiness override (issue #10): SPAs whose `load` event
            // never fires (a long-lived XHR/websocket holds it open) hang out the
            // load-event wait. `--wait-until domcontentloaded` returns as soon as
            // the DOM is parsed.
            if let Some(i) = rest.iter().position(|a| *a == "--wait-until") {
                let val = rest.get(i + 1).ok_or(ParseError::MissingArguments {
                    context: "open --wait-until".to_string(),
                    usage: "open <url> --wait-until <load|domcontentloaded|networkidle|none>",
                })?;
                if !["load", "domcontentloaded", "networkidle", "none"].contains(val) {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unknown --wait-until value: {}", val),
                        usage: "open <url> --wait-until <load|domcontentloaded|networkidle|none>",
                    });
                }
                nav_cmd["waitUntil"] = json!(val);
            }
            if let Some(ref headers_json) = flags.headers {
                let headers =
                    serde_json::from_str::<serde_json::Value>(headers_json).map_err(|_| {
                        ParseError::InvalidValue {
                            message: format!("Invalid JSON for --headers: {}", headers_json),
                            usage: "open <url> --headers '{\"Key\": \"Value\"}'",
                        }
                    })?;
                nav_cmd["headers"] = headers;
            }
            // Include iOS device info if specified (needed for auto-launch with existing daemon)
            if flags.provider.as_deref() == Some("ios") {
                if let Some(ref device) = flags.device {
                    nav_cmd["iosDevice"] = json!(device);
                }
            }
            Ok(nav_cmd)
        }
        "back" => Ok(json!({ "id": id, "action": "back" })),
        "forward" => Ok(json!({ "id": id, "action": "forward" })),
        "reload" => Ok(json!({ "id": id, "action": "reload" })),
        // Explicit opt-in to raise the active tab to the foreground (the core
        // skill references it; the daemon handler existed but the CLI didn't map
        // it — issue #19). Accept the documented camelCase + kebab/lowercase.
        "bringToFront" | "bring-to-front" | "bringtofront" => {
            Ok(json!({ "id": id, "action": "bringtofront" }))
        }

        // === Core Actions ===
        "click" => {
            let new_tab = rest.contains(&"--new-tab");
            let background_link = rest.contains(&"--background-link");
            if background_link && new_tab {
                return Err(ParseError::InvalidValue {
                    message: "Choose --background-link or --new-tab".into(),
                    usage: "click <selector> --background-link",
                });
            }
            // `--follow`: if the click opens a new tab, switch the active tab to
            // it (default reports the opened tab but stays put) (issue #24-A).
            let follow = rest.contains(&"--follow");
            // Coordinate click as a first-class form (issue #8.4): when the only
            // handle is a pixel position, no element/selector is needed.
            //   click <x> <y>          e.g. click 449 320
            //   click <x>,<y>          e.g. click 449,320
            //   click --coords <x>,<y> | --coords <x> <y>
            let coord_args: Vec<&str> = rest
                .iter()
                .copied()
                .filter(|a| !a.starts_with("--"))
                .collect();
            if let Some((x, y)) = parse_coords(&coord_args) {
                if background_link {
                    return Err(ParseError::InvalidValue {
                        message: "--background-link requires an element".into(),
                        usage: "click <selector> --background-link",
                    });
                }
                let mut cmd = json!({ "id": id, "action": "click", "x": x, "y": y });
                // A point can be a `target=_blank` link too: `--follow` used
                // to be dropped here, so the click never looked for its tab.
                if follow {
                    cmd["follow"] = json!(true);
                }
                return Ok(cmd);
            }
            let sel = rest
                .iter()
                .find(|arg| !arg.starts_with("--"))
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "click".to_string(),
                    usage:
                        "click <selector> | click <x> <y> | click --coords <x>,<y> [--new-tab] [--follow] [--allow-dom]",
                })?;
            // A purely numeric first arg is never a valid CSS selector or @ref,
            // so it is almost certainly a coordinate that failed to parse as a
            // pair — e.g. an odd token count when a stray value slipped into the
            // args. Say so loudly instead of shipping `1155` to the DOM as a
            // selector and reporting the misleading "selector matched nothing"
            // (reported by the chatgpt-use session).
            if looks_like_coordinate(&coord_args) {
                return Err(ParseError::InvalidValue {
                    message: format!(
                        "click: `{}` looks like a coordinate but the arguments are not a single \
                         `x y` (or `x,y`) pair — got {:?}. Pass exactly two numbers, e.g. \
                         `click 1155 467` or `click --coords 1155,467`.",
                        sel, coord_args
                    ),
                    usage: "click <x> <y> | click --coords <x>,<y>",
                });
            }
            let mut cmd = json!({ "id": id, "action": "click", "selector": sel });
            if background_link {
                cmd["backgroundLink"] = json!(true);
            }
            // `--allow-dom`: if the target is covered, click it through the DOM
            // (isTrusted=false) instead of refusing.
            if rest.contains(&"--allow-dom") {
                cmd["allowDom"] = json!(true);
            }
            if new_tab {
                cmd["newTab"] = json!(true);
            }
            if follow {
                cmd["follow"] = json!(true);
            }
            Ok(cmd)
        }
        "dblclick" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "dblclick".to_string(),
                usage: "dblclick <selector>",
            })?;
            Ok(json!({ "id": id, "action": "dblclick", "selector": sel }))
        }
        "fill" => {
            let literal_value = rest.get(1) == Some(&"--");
            let required = if matches!(rest.get(1), Some(&"--file" | &"--from-env")) {
                3
            } else {
                2
            };
            let (editor_args, allow_clipboard) = editor_clipboard_args(&rest, required)?;
            let rest = editor_args.as_slice();
            let stamp = |mut cmd: Value| {
                if allow_clipboard {
                    cmd["allowClipboardFallback"] = json!(true);
                }
                cmd
            };
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "fill".to_string(),
                usage: "fill <selector> <text> | fill <selector> --file <path> | fill <selector> --stdin | fill <selector> --from-env <VAR>",
            })?;
            // Large/multiline content without shell-escaping hell (issue #41):
            // `fill <sel> --file <path>` reads the value from a UTF-8 file, and
            // `fill <sel> --stdin` reads it from stdin — sent verbatim, so backticks,
            // quotes, newlines and non-ASCII pass through untouched.
            let value = if literal_value {
                rest[1..].join(" ")
            } else {
                match rest.get(1).copied() {
                    Some("--file") => {
                        let path = rest.get(2).ok_or(ParseError::InvalidValue {
                            message: "fill --file requires a path".to_string(),
                            usage: "fill <selector> --file <path>",
                        })?;
                        std::fs::read_to_string(path).map_err(|e| ParseError::InvalidValue {
                            message: format!("fill --file: cannot read {path}: {e}"),
                            usage: "fill <selector> --file <path>",
                        })?
                    }
                    Some("--stdin") => {
                        use std::io::Read;
                        let mut buf = String::new();
                        io::stdin().read_to_string(&mut buf).map_err(|e| {
                            ParseError::InvalidValue {
                                message: format!("fill --stdin: {e}"),
                                usage: "fill <selector> --stdin",
                            }
                        })?;
                        buf
                    }
                    // A secret from a password manager's `run` (e.g. `bwu run --env
                    // PW='item#password' -- chrome-use fill @e3 --from-env PW`): the
                    // value goes from the vault to the field without ever being an
                    // argument, a shell variable expansion, or output.
                    Some("--from-env") => {
                        let var = rest.get(2).ok_or(ParseError::InvalidValue {
                            message: "fill --from-env requires a variable name".to_string(),
                            usage: "fill <selector> --from-env <VAR>",
                        })?;
                        let value = std::env::var(var).map_err(|_| ParseError::InvalidValue {
                            message: format!(
                                "fill --from-env: {var} is not set. Run this under a password \
                             manager that sets it, e.g. `bwu run --env {var}='<item>#password' \
                             -- chrome-use fill {sel} --from-env {var}`"
                            ),
                            usage: "fill <selector> --from-env <VAR>",
                        })?;
                        // A daemon this command starts inherits the environment;
                        // drop the secret before that can happen.
                        std::env::remove_var(var);
                        return Ok(stamp(json!({ "id": id, "action": "fill", "selector": sel,
                                       "value": value, "secret": true })));
                    }
                    _ => rest[1..].join(" "),
                }
            };
            Ok(stamp(
                json!({ "id": id, "action": "fill", "selector": sel, "value": value }),
            ))
        }
        "type" => {
            // `--key-events` (alias `--keys`): send real per-character keystrokes
            // instead of Input.insertText, so autocomplete/combobox widgets that
            // only react to key events fire (e.g. Google address postal lookup).
            let mut key_events = rest.iter().any(|a| *a == "--key-events" || *a == "--keys");
            // `--enter` (alias `--commit-enter`): press Enter after typing to commit
            // the highlighted candidate in an async-autocomplete widget (e.g.
            // juejin's tag input — issue #50). Implies `--key-events`: a bulk
            // Input.insertText never fires the keydown/input the dropdown queries
            // off, so the candidate Enter would commit never appears.
            let commit_enter = rest
                .iter()
                .any(|a| *a == "--enter" || *a == "--commit-enter");
            if commit_enter {
                key_events = true;
            }
            // `--clear` clears the field before typing; `--delay <ms>` types with
            // a per-key delay. The daemon has always honored these, but the CLI
            // used to join every remaining arg into the text, so they leaked in
            // as literal characters. Parse them out here. (Ported from
            // vercel-labs/agent-browser #1432.)
            let clear = rest.contains(&"--clear");
            let mut delay: Option<u64> = None;
            let type_usage =
                "type <selector> <text>   (or: type --focused <text>) [--clear] [--delay <ms>] [--key-events] [--enter]";
            if let Some(i) = rest.iter().position(|a| *a == "--delay") {
                let raw = rest
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "type --delay".to_string(),
                        usage: type_usage,
                    })?;
                delay = Some(raw.parse::<u64>().map_err(|_| ParseError::InvalidValue {
                    message: format!("--delay expects a number in ms, got '{}'", raw),
                    usage: type_usage,
                })?);
            }
            // Strip flags (and --delay's value) from the positional args.
            let mut rest: Vec<&str> = {
                let mut out = Vec::new();
                let mut skip_next = false;
                for a in rest.iter().copied() {
                    if skip_next {
                        skip_next = false;
                        continue;
                    }
                    match a {
                        "--key-events" | "--keys" | "--enter" | "--commit-enter" | "--clear" => {}
                        "--delay" => skip_next = true,
                        other => out.push(other),
                    }
                }
                out
            };
            // `type --focused <text>` types into whatever element currently has
            // focus (no selector) — for custom widgets that move focus to a hidden
            // input after you open them.
            if rest.first() == Some(&"--focused") {
                rest.remove(0);
                return Ok(json!({
                    "id": id, "action": "type", "focused": true,
                    "text": rest.join(" "), "keyEvents": key_events,
                    "commitEnter": commit_enter, "clear": clear, "delay": delay,
                }));
            }
            // A lone argument used to become the SELECTOR with empty text, so
            // `type "12491249"` went looking for an element called `12491249`
            // and failed with "selector matched nothing in the page DOM" — a
            // hint that sends the reader hunting for a label instead of telling
            // them the command shape is wrong (issue #280). Both parts are
            // required; typing nothing into something is not a thing to do.
            if rest.len() < 2 {
                return Err(ParseError::MissingArguments {
                    context: match rest.first() {
                        Some(only) => format!(
                            "type: got one argument ('{only}') but needs a target AND the text.                              If '{only}' is the text you want typed, name where it goes                              (`type <selector|@ref> \"{only}\"`) or type into the focused                              element (`type --focused \"{only}\"`)"
                        ),
                        None => "type".to_string(),
                    },
                    usage: type_usage,
                });
            }
            let sel = rest[0];
            Ok(
                json!({ "id": id, "action": "type", "selector": sel, "text": rest[1..].join(" "), "keyEvents": key_events, "commitEnter": commit_enter, "clear": clear, "delay": delay }),
            )
        }
        "pick" => {
            // pick <selector|@ref> --option "<text>"  — atomic combobox select:
            // open the control, wait for options (incl. portal menus), match by
            // text, fire the right event sequence, verify. Covers native <select>,
            // ARIA combobox/listbox, react-select, and type-to-search
            // (autocomplete) fields. `pick <ref> "<text>"` is accepted as sugar.
            let (sel, option) = parse_pick_args(&rest)?;
            Ok(json!({ "id": id, "action": "pick", "selector": sel, "option": option }))
        }
        "hover" => {
            // Coordinates as for `click` (#662): `hover <x> <y>`, `hover <x>,<y>`,
            // `hover --coords <x>,<y>`, for a tooltip trigger with no selector.
            let coord_args: Vec<&str> = rest
                .iter()
                .copied()
                .filter(|a| !a.starts_with("--"))
                .collect();
            if let Some((x, y)) = parse_coords(&coord_args) {
                return Ok(json!({ "id": id, "action": "hover", "x": x, "y": y }));
            }
            let sel = rest
                .iter()
                .find(|arg| !arg.starts_with("--"))
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "hover".to_string(),
                    usage: "hover <selector> | hover <x> <y> | hover --coords <x>,<y>",
                })?;
            if looks_like_coordinate(&coord_args) {
                return Err(ParseError::InvalidValue {
                    message: format!(
                        "hover: `{}` looks like a coordinate but the arguments are not a single \
                         `x y` (or `x,y`) pair — got {:?}. Pass exactly two numbers, e.g. \
                         `hover 767 340` or `hover --coords 767,340`.",
                        sel, coord_args
                    ),
                    usage: "hover <x> <y> | hover --coords <x>,<y>",
                });
            }
            Ok(json!({ "id": id, "action": "hover", "selector": sel }))
        }
        "focus" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "focus".to_string(),
                usage: "focus <selector>",
            })?;
            Ok(json!({ "id": id, "action": "focus", "selector": sel }))
        }
        "check" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "check".to_string(),
                usage: "check <selector>",
            })?;
            Ok(json!({ "id": id, "action": "check", "selector": sel }))
        }
        "uncheck" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "uncheck".to_string(),
                usage: "uncheck <selector>",
            })?;
            Ok(json!({ "id": id, "action": "uncheck", "selector": sel }))
        }
        "select" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "select".to_string(),
                usage: "select <selector> <value...>",
            })?;
            let _val = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "select".to_string(),
                usage: "select <selector> <value...>",
            })?;
            let values = &rest[1..];
            if values.len() == 1 {
                Ok(json!({ "id": id, "action": "select", "selector": sel, "values": values[0] }))
            } else {
                Ok(json!({ "id": id, "action": "select", "selector": sel, "values": values }))
            }
        }
        "drag" => {
            let src = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "drag".to_string(),
                usage: "drag <source> <target|dx[,dy]>",
            })?;
            let tgt = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "drag".to_string(),
                usage: "drag <source> <target|dx[,dy]>",
            })?;
            // Offset mode (sliders/canvas): `drag <handle> 60` or `drag <handle> +60,-3`
            // presses at the source center and moves by (dx,dy) px along the humanize
            // trajectory, instead of dragging to another element. A pure numeric /
            // `dx,dy` second arg is unambiguous vs a @ref/selector/text target.
            if let Some((dx, dy)) = parse_drag_offset(tgt) {
                Ok(
                    json!({ "id": id, "action": "drag", "source": src, "offset_dx": dx, "offset_dy": dy }),
                )
            } else {
                Ok(json!({ "id": id, "action": "drag", "source": src, "target": tgt }))
            }
        }
        "upload" => {
            let (before, literal) = match rest.iter().position(|a| *a == "--") {
                Some(i) => (&rest[..i], &rest[i + 1..]),
                None => (&rest[..], &rest[rest.len()..]),
            };
            let (positional, literal) = if before.is_empty() {
                literal.split_at(literal.len().min(1))
            } else {
                (before, literal)
            };
            let sel = positional
                .first()
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "upload".to_string(),
                    usage: UPLOAD_USAGE,
                })?;
            let mut args: Vec<&str> = positional[1..].to_vec();
            let expect_origin = match args
                .iter()
                .position(|a| *a == "--expect-origin" || a.starts_with("--expect-origin="))
            {
                Some(at) if args[at].starts_with("--expect-origin=") => {
                    Some(upload_origin(args.remove(at).split_once('=').unwrap().1)?)
                }
                Some(at) => {
                    let value = args.get(at + 1).copied().unwrap_or("");
                    let origin = upload_origin(value)?;
                    args.drain(at..at + 2);
                    Some(origin)
                }
                None => None,
            };
            if args
                .iter()
                .any(|a| *a == "--expect-origin" || a.starts_with("--expect-origin="))
            {
                return Err(ParseError::InvalidValue {
                    message: "--expect-origin is given twice".to_string(),
                    usage: UPLOAD_USAGE,
                });
            }
            args.extend_from_slice(literal);
            // A relative path is the caller's: the daemon and Chrome run in
            // another directory, so resolve it here.
            let cwd = std::env::current_dir().ok();
            let files: Vec<String> = args
                .iter()
                .map(|f| resolve_upload_path(f, cwd.as_deref()))
                .collect();
            let mut cmd = json!({ "id": id, "action": "upload", "selector": sel, "files": files });
            if let Some(origin) = expect_origin {
                cmd["expectOrigin"] = json!(origin);
            }
            Ok(cmd)
        }
        "solve-slider" | "solve_slider" => {
            // Optional retry count: `solve-slider [retries]` (default 3).
            let retries = rest
                .first()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(3);
            Ok(json!({ "id": id, "action": "solve_slider", "retries": retries }))
        }
        "download" => {
            const USAGE: &str = "download <selector> <path> [--timeout <ms>]";
            let mut positionals: Vec<&str> = Vec::new();
            let mut timeout: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--timeout" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: "download --timeout".to_string(),
                            usage: USAGE,
                        })?;
                    let ms = val.parse::<u64>().ok().filter(|&n| n > 0).ok_or_else(|| {
                        ParseError::InvalidValue {
                            message: format!(
                                "Invalid timeout '{}': expected a positive integer (milliseconds)",
                                val
                            ),
                            usage: USAGE,
                        }
                    })?;
                    timeout = Some(ms);
                    i += 2;
                } else if let Some(val) = rest[i].strip_prefix("--timeout=") {
                    let ms = val.parse::<u64>().ok().filter(|&n| n > 0).ok_or_else(|| {
                        ParseError::InvalidValue {
                            message: format!(
                                "Invalid timeout '{}': expected a positive integer (milliseconds)",
                                val
                            ),
                            usage: USAGE,
                        }
                    })?;
                    timeout = Some(ms);
                    i += 1;
                } else if rest[i] == "--" {
                    positionals.extend_from_slice(&rest[i + 1..]);
                    break;
                } else if rest[i].starts_with("--") {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unknown flag for download: {}", rest[i]),
                        usage: USAGE,
                    });
                } else {
                    positionals.push(rest[i]);
                    i += 1;
                }
            }
            let sel = positionals
                .first()
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "download".to_string(),
                    usage: USAGE,
                })?;
            let path = positionals
                .get(1)
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "download".to_string(),
                    usage: USAGE,
                })?;
            let mut cmd = json!({ "id": id, "action": "download", "selector": sel, "path": path });
            if let Some(ms) = timeout {
                cmd["timeout"] = json!(ms);
            }
            Ok(cmd)
        }
        "download-url" | "download-start" => {
            const USAGE: &str = "download-url <url> [path] [--timeout <ms>]";
            let mut positionals: Vec<&str> = Vec::new();
            let mut timeout: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--timeout" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: "download-url --timeout".to_string(),
                            usage: USAGE,
                        })?;
                    let ms = val.parse::<u64>().ok().filter(|&n| n > 0).ok_or_else(|| {
                        ParseError::InvalidValue {
                            message: format!(
                                "Invalid timeout '{}': expected a positive integer (milliseconds)",
                                val
                            ),
                            usage: USAGE,
                        }
                    })?;
                    timeout = Some(ms);
                    i += 2;
                } else if let Some(val) = rest[i].strip_prefix("--timeout=") {
                    let ms = val.parse::<u64>().ok().filter(|&n| n > 0).ok_or_else(|| {
                        ParseError::InvalidValue {
                            message: format!(
                                "Invalid timeout '{}': expected a positive integer (milliseconds)",
                                val
                            ),
                            usage: USAGE,
                        }
                    })?;
                    timeout = Some(ms);
                    i += 1;
                } else if rest[i] == "--" {
                    positionals.extend_from_slice(&rest[i + 1..]);
                    break;
                } else if rest[i].starts_with("--") {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unknown flag for download-url: {}", rest[i]),
                        usage: USAGE,
                    });
                } else {
                    positionals.push(rest[i]);
                    i += 1;
                }
            }
            let url = positionals
                .first()
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "download-url".to_string(),
                    usage: USAGE,
                })?;
            let mut cmd = json!({ "id": id, "action": "download_url", "url": url });
            if let Some(path) = positionals.get(1) {
                cmd["path"] = json!(path);
            }
            if let Some(ms) = timeout {
                cmd["timeout"] = json!(ms);
            }
            Ok(cmd)
        }
        "downloads" => {
            let mut cmd = json!({ "id": id, "action": "downloads" });
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--clear" => {
                        cmd["clear"] = json!(true);
                        i += 1;
                    }
                    "--limit" => {
                        let value =
                            rest.get(i + 1)
                                .ok_or_else(|| ParseError::MissingArguments {
                                    context: "downloads --limit".to_string(),
                                    usage: "downloads [--limit <count>] [--clear]",
                                })?;
                        let limit = value.parse::<u64>().map_err(|_| ParseError::InvalidValue {
                            message: format!(
                                "Invalid limit '{}': expected a positive integer",
                                value
                            ),
                            usage: "downloads [--limit <count>] [--clear]",
                        })?;
                        if !(1..=100).contains(&limit) {
                            return Err(ParseError::InvalidValue {
                                message: format!(
                                    "Invalid limit '{}': expected an integer from 1 to 100",
                                    limit
                                ),
                                usage: "downloads [--limit <count>] [--clear]",
                            });
                        }
                        cmd["limit"] = json!(limit);
                        i += 2;
                    }
                    flag => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag for downloads: {}", flag),
                            usage: "downloads [--limit <count>] [--clear]",
                        });
                    }
                }
            }
            Ok(cmd)
        }

        // === Keyboard ===
        "press" | "key" => {
            // Scan positionally so a flag's VALUE is never mistaken for the key
            // (`press --selector "textarea[name=q]" Enter` must press Enter, not
            // the selector).
            let mut key: Option<&str> = None;
            let mut hold: Option<u64> = None;
            let mut selector: Option<&str> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    // `--hold <ms>`: hold the key down for <ms> then release, timed
                    // inside the daemon (one round-trip, no shell-sleep jitter) —
                    // for games and hold-to-charge where keydown+sleep+keyup over 3
                    // round-trips is too imprecise.
                    "--hold" => {
                        hold = Some(rest.get(i + 1).and_then(|s| s.parse::<u64>().ok()).ok_or(
                            ParseError::MissingArguments {
                                context: "press --hold".to_string(),
                                usage: "press <key> --hold <ms>",
                            },
                        )?);
                        i += 2;
                    }
                    // `--selector <css|@ref>`: focus the target before the key, so
                    // the press can't land on whatever the page left focused (#167).
                    "--selector" | "--on" => {
                        // A following flag means the value was omitted. Storing
                        // it would fail later as "element --hold not found",
                        // which reads like a page problem, not a typo.
                        selector = Some(
                            rest.get(i + 1)
                                .copied()
                                .filter(|v| !v.starts_with("--"))
                                .ok_or(ParseError::MissingArguments {
                                    context: "press --selector".to_string(),
                                    usage: "press <key> --selector <css|@ref>",
                                })?,
                        );
                        i += 2;
                    }
                    arg if arg.starts_with("--") => i += 1,
                    arg => {
                        if key.is_none() {
                            key = Some(arg);
                        }
                        i += 1;
                    }
                }
            }
            let key = key.ok_or_else(|| ParseError::MissingArguments {
                context: "press".to_string(),
                usage: "press <key> [--selector <css|@ref>] [--hold <ms>]",
            })?;
            let mut c = json!({ "id": id, "action": "press", "key": key });
            if let Some(ms) = hold {
                c["hold"] = json!(ms);
            }
            if let Some(sel) = selector {
                c["selector"] = json!(sel);
            }
            Ok(c)
        }
        "keydown" => {
            let key = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "keydown".to_string(),
                usage: "keydown <key>",
            })?;
            Ok(json!({ "id": id, "action": "keydown", "key": key }))
        }
        "keyup" => {
            let key = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "keyup".to_string(),
                usage: "keyup <key>",
            })?;
            Ok(json!({ "id": id, "action": "keyup", "key": key }))
        }
        "keyboard" => {
            let sub = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "keyboard".to_string(),
                usage: "keyboard <type|inserttext> <text>",
            })?;
            match *sub {
                "type" => {
                    let text: String = rest[1..].join(" ");
                    if text.is_empty() {
                        return Err(ParseError::MissingArguments {
                            context: "keyboard type".to_string(),
                            usage: "keyboard type <text>",
                        });
                    }
                    Ok(json!({ "id": id, "action": "keyboard", "subaction": "type", "text": text }))
                }
                "inserttext" | "insertText" => {
                    // `--file <path>` / `--stdin` send the WHOLE payload in one
                    // `Input.insertText`, the way `fill` already does (#301).
                    // Chunking a large insert into back-to-back `inserttext`
                    // calls corrupts text at each boundary: a call returns when
                    // Chrome dispatched the insert, not when the editor (e.g.
                    // ProseMirror) committed it, so the next chunk races the
                    // uncommitted tail. Total length is preserved, so a
                    // char-count check passes and the scrambled text ships. One
                    // insert removes the boundary entirely.
                    let text: String = match rest.get(1).copied() {
                        Some("--file") => {
                            let path = rest.get(2).ok_or(ParseError::InvalidValue {
                                message: "keyboard inserttext --file requires a path".to_string(),
                                usage: "keyboard inserttext --file <path>",
                            })?;
                            std::fs::read_to_string(path).map_err(|e| ParseError::InvalidValue {
                                message: format!(
                                    "keyboard inserttext --file: cannot read {path}: {e}"
                                ),
                                usage: "keyboard inserttext --file <path>",
                            })?
                        }
                        Some("--stdin") => {
                            use std::io::Read;
                            let mut buf = String::new();
                            io::stdin().read_to_string(&mut buf).map_err(|e| {
                                ParseError::InvalidValue {
                                    message: format!("keyboard inserttext --stdin: {e}"),
                                    usage: "keyboard inserttext --stdin",
                                }
                            })?;
                            buf
                        }
                        _ => rest[1..].join(" "),
                    };
                    if text.is_empty() {
                        return Err(ParseError::MissingArguments {
                            context: "keyboard inserttext".to_string(),
                            usage: "keyboard inserttext <text> | --file <path> | --stdin",
                        });
                    }
                    Ok(
                        json!({ "id": id, "action": "keyboard", "subaction": "insertText", "text": text }),
                    )
                }
                _ => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: &["type", "inserttext"],
                }),
            }
        }

        // === Scroll ===
        "scroll" => {
            let mut cmd = json!({ "id": id, "action": "scroll" });
            let obj = cmd.as_object_mut().unwrap();
            let mut positional_index = 0;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "-s" | "--selector" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(s));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "scroll --selector".to_string(),
                                usage: "scroll [direction] [amount] [--selector <sel>] [--at <x,y>] [--frame <n>]",
                            });
                        }
                    }
                    "--at" => {
                        // `--at x,y`: dispatch the wheel at this viewport pixel, so it
                        // scrolls whatever element/iframe is under the pointer — including
                        // cross-origin iframes that `window.scrollBy` can't reach (#36).
                        let val = rest.get(i + 1).ok_or(ParseError::MissingArguments {
                            context: "scroll --at".to_string(),
                            usage: "scroll [direction] [amount] --at <x,y>",
                        })?;
                        let mut parts = val.split(',');
                        match (
                            parts.next().and_then(|s| s.trim().parse::<f64>().ok()),
                            parts.next().and_then(|s| s.trim().parse::<f64>().ok()),
                        ) {
                            (Some(x), Some(y)) => {
                                obj.insert("at".to_string(), json!([x, y]));
                            }
                            _ => {
                                return Err(ParseError::InvalidValue {
                                    message: format!("scroll --at: invalid coordinate `{}`", val),
                                    usage:
                                        "scroll [direction] [amount] --at <x,y> (e.g. --at 640,400)",
                                })
                            }
                        }
                        i += 1;
                    }
                    "--frame" => {
                        // `--frame n`: scroll the n-th frame from `chrome-use frames` by
                        // dispatching the wheel at that frame's center — reaches content in
                        // a cross-origin iframe without needing a selector into it (#36).
                        let val = rest.get(i + 1).ok_or(ParseError::MissingArguments {
                            context: "scroll --frame".to_string(),
                            usage: "scroll [direction] [amount] --frame <n>",
                        })?;
                        match val.trim().parse::<usize>() {
                            Ok(n) => {
                                obj.insert("frame".to_string(), json!(n));
                            }
                            Err(_) => {
                                return Err(ParseError::InvalidValue {
                                    message: format!("scroll --frame: invalid index `{}`", val),
                                    usage: "scroll [direction] [amount] --frame <n> (index from `chrome-use frames`)",
                                })
                            }
                        }
                        i += 1;
                    }
                    // `--until <selector|@ref|text=…>` / `--until-text "…"`:
                    // keep scrolling until the target is in the viewport.
                    flag @ ("--until" | "--until-text") => {
                        let val = rest.get(i + 1).filter(|v| !v.is_empty()).ok_or(
                            ParseError::MissingArguments {
                                context: format!("scroll {flag}"),
                                usage: SCROLL_UNTIL_USAGE,
                            },
                        )?;
                        let target = if flag == "--until-text" {
                            format!("text={val}")
                        } else {
                            val.to_string()
                        };
                        obj.insert("until".to_string(), json!(target));
                        i += 1;
                    }
                    flag @ ("--max-steps" | "--timeout") => {
                        let val = rest
                            .get(i + 1)
                            .and_then(|v| v.parse::<u64>().ok())
                            .filter(|n| *n > 0)
                            .ok_or_else(|| ParseError::InvalidValue {
                                message: format!("scroll {flag} needs a positive number"),
                                usage: SCROLL_UNTIL_USAGE,
                            })?;
                        let key = if flag == "--max-steps" {
                            "maxSteps"
                        } else {
                            "timeout"
                        };
                        obj.insert(key.to_string(), json!(val));
                        i += 1;
                    }
                    arg if arg.starts_with('-') => {}
                    _ => {
                        match positional_index {
                            0 => {
                                obj.insert("direction".to_string(), json!(rest[i]));
                            }
                            1 => {
                                if let Ok(n) = rest[i].parse::<i32>() {
                                    obj.insert("amount".to_string(), json!(n));
                                }
                            }
                            _ => {}
                        }
                        positional_index += 1;
                    }
                }
                i += 1;
            }
            if !obj.contains_key("direction") {
                obj.insert("direction".to_string(), json!("down"));
            }
            if obj.contains_key("until") {
                // An explicit `--timeout` can outlast the socket read's default
                // budget; give the read room so the "not found" answer arrives.
                if let Some(t) = obj.get("timeout").and_then(|v| v.as_u64()) {
                    obj.insert("timeout_ms".to_string(), json!(t + 10_000));
                }
                // No amount: the daemon steps by most of a viewport.
            } else if obj.contains_key("maxSteps") || obj.contains_key("timeout") {
                return Err(ParseError::InvalidValue {
                    message: "scroll --max-steps/--timeout only apply with --until".to_string(),
                    usage: SCROLL_UNTIL_USAGE,
                });
            } else if !obj.contains_key("amount") {
                obj.insert("amount".to_string(), json!(300));
            }
            Ok(cmd)
        }
        "scrollintoview" | "scrollinto" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "scrollintoview".to_string(),
                usage: "scrollintoview <selector>",
            })?;
            Ok(json!({ "id": id, "action": "scrollintoview", "selector": sel }))
        }

        // === Wait ===
        "wait" => {
            // `--timeout <ms>` applies to every condition wait below (numeric
            // `wait <ms>` is a fixed sleep). `--fn` and `--load` used to drop
            // it, so they always ran the 25 s default.
            let timeout_ms = rest
                .iter()
                .position(|&s| s == "--timeout")
                .and_then(|idx| rest.get(idx + 1))
                .and_then(|s| s.parse::<u64>().ok());
            let with_timeout = |mut cmd: Value| {
                if let Some(ms) = timeout_ms {
                    cmd["timeout"] = json!(ms);
                }
                cmd
            };

            // Check for --url flag: wait --url "**/dashboard" [--timeout ms]
            if let Some(idx) = rest.iter().position(|&s| s == "--url" || s == "-u") {
                let url = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --url".to_string(),
                        usage: "wait --url <pattern>",
                    })?;
                if url.is_empty() {
                    return Err(ParseError::InvalidValue {
                        message: "wait --url needs a non-empty pattern (an empty pattern would \
                                  match any URL)."
                            .to_string(),
                        usage: "wait --url <pattern>",
                    });
                }
                return Ok(with_timeout(
                    json!({ "id": id, "action": "waitforurl", "url": url }),
                ));
            }

            // Check for --load flag: wait --load networkidle
            if let Some(idx) = rest.iter().position(|&s| s == "--load" || s == "-l") {
                let state = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --load".to_string(),
                        usage: "wait --load <state>",
                    })?;
                return Ok(with_timeout(
                    json!({ "id": id, "action": "waitforloadstate", "state": state }),
                ));
            }

            // Check for --fn flag: wait --fn "window.ready === true"
            if let Some(idx) = rest.iter().position(|&s| s == "--fn" || s == "-f") {
                let expr = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --fn".to_string(),
                        usage: "wait --fn <expression>",
                    })?;
                return Ok(with_timeout(
                    json!({ "id": id, "action": "waitforfunction", "expression": expr }),
                ));
            }

            // Check for --text flag: wait --text "Welcome" [--timeout ms]
            if let Some(idx) = rest.iter().position(|&s| s == "--text" || s == "-t") {
                let text = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --text".to_string(),
                        usage: "wait --text <text>",
                    })?;
                return Ok(with_timeout(
                    json!({ "id": id, "action": "wait", "text": text }),
                ));
            }

            // Check for --download flag: wait --download [path] [--timeout ms]
            if rest.iter().any(|&s| s == "--download" || s == "-d") {
                let mut cmd = json!({ "id": id, "action": "waitfordownload" });
                // Check for optional path (first non-flag argument after --download)
                let download_idx = rest
                    .iter()
                    .position(|&s| s == "--download" || s == "-d")
                    .unwrap();
                if let Some(path) = rest.get(download_idx + 1) {
                    if !path.starts_with("--") {
                        cmd["path"] = json!(path);
                    }
                }
                return Ok(with_timeout(cmd));
            }

            // --gone / --hidden: wait for an element to leave the DOM or
            // become invisible. Useful after a click that's supposed to
            // close a dialog, so the next command fails fast instead of
            // racing into a half-rendered UI.
            let state_override = if rest.iter().any(|&s| s == "--gone" || s == "--detached") {
                Some("detached")
            } else if rest.contains(&"--hidden") {
                Some("hidden")
            } else {
                None
            };

            // Default: selector or timeout
            // First non-flag positional is selector or numeric timeout. The
            // value of `--timeout` is not a positional: `wait --timeout 5000
            // "#x"` waits for `#x`, it does not sleep 5 s (#929).
            let positional = rest
                .iter()
                .enumerate()
                .find(|&(i, &s)| !s.starts_with("--") && (i == 0 || rest[i - 1] != "--timeout"))
                .map(|(_, s)| s);

            if let Some(arg) = positional {
                if let Ok(timeout) = arg.parse::<u64>() {
                    Ok(json!({ "id": id, "action": "wait", "timeout": timeout }))
                } else {
                    let mut cmd = json!({ "id": id, "action": "wait", "selector": arg });
                    if let Some(state) = state_override {
                        cmd["state"] = json!(state);
                    }
                    Ok(with_timeout(cmd))
                }
            } else {
                Err(ParseError::MissingArguments {
                    context: "wait".to_string(),
                    usage: "wait <selector|ms> [--gone|--hidden] [--timeout ms]",
                })
            }
        }

        // === Screenshot/PDF ===
        "screenshot" => {
            // screenshot [selector] [path] [--full/-f]
            // selector: @ref or CSS selector
            // path: file path (contains / or . or ends with known extension)
            let mut full_page = false;
            let mut base64 = false;
            let mut clip: Option<Value> = None;
            let mut max_width: Option<u32> = None;
            let mut max_height: Option<u32> = None;
            let mut scale: Option<f64> = None;
            let mut full_res = false;
            let mut allow_window_restore = false;
            let mut tab: Option<String> = None;
            let mut positional: Vec<&str> = Vec::new();
            let mut selector_flag: Option<&str> = None;
            let mut i = 0;
            // Parse a numeric value for a downscale flag (issue #42).
            let parse_num = |i: &mut usize, flag: &str| -> Result<String, ParseError> {
                let v = rest
                    .get(*i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: format!("screenshot {flag}"),
                        usage: "screenshot [--max-width <px>] [--max-height <px>] [--scale <0..1>]",
                    })?;
                *i += 1;
                Ok(v.to_string())
            };
            while i < rest.len() {
                match rest[i] {
                    "--full" | "-f" => full_page = true,
                    "--base64" | "-b" => base64 = true,
                    // Keep the captured size: skip the default 1200px cap.
                    "--full-res" => full_res = true,
                    "--allow-window-restore" => allow_window_restore = true,
                    // Downscale the saved image so retina/full-page shots fit an
                    // agent's image reader and screenshot px line up with click px (#42).
                    "--max-width" => {
                        let v = parse_num(&mut i, "--max-width")?;
                        max_width = Some(v.parse().map_err(|_| ParseError::InvalidValue {
                            message: format!("--max-width expects a number, got '{v}'"),
                            usage: "screenshot --max-width <px>",
                        })?);
                    }
                    "--max-height" => {
                        let v = parse_num(&mut i, "--max-height")?;
                        max_height = Some(v.parse().map_err(|_| ParseError::InvalidValue {
                            message: format!("--max-height expects a number, got '{v}'"),
                            usage: "screenshot --max-height <px>",
                        })?);
                    }
                    // Capture a specific tab (issue #88): `--tab t2` / `--tab <targetId>`.
                    // Without it, screenshot always uses the active tab, which can
                    // drift onto a background scratch pin.
                    "--tab" => {
                        let v = rest
                            .get(i + 1)
                            .ok_or_else(|| ParseError::MissingArguments {
                                context: "screenshot --tab".to_string(),
                                usage: "screenshot --tab <ref> [selector] [path]",
                            })?;
                        tab = Some(v.to_string());
                        i += 1;
                    }
                    "--scale" => {
                        let v = parse_num(&mut i, "--scale")?;
                        let s: f64 = v.parse().map_err(|_| ParseError::InvalidValue {
                            message: format!("--scale expects a number like 0.5, got '{v}'"),
                            usage: "screenshot --scale <0..1>",
                        })?;
                        if s <= 0.0 || s > 1.0 {
                            return Err(ParseError::InvalidValue {
                                message: format!("--scale must be in (0, 1], got '{v}'"),
                                usage: "screenshot --scale <0..1>",
                            });
                        }
                        scale = Some(s);
                    }
                    // `--clip x,y,w,h` captures a pixel region (issue #34).
                    "--clip" => {
                        let raw = rest
                            .get(i + 1)
                            .ok_or_else(|| ParseError::MissingArguments {
                                context: "screenshot --clip".to_string(),
                                usage: "screenshot --clip <x,y,w,h> [path]",
                            })?;
                        let nums: Vec<f64> = raw
                            .split(',')
                            .filter_map(|n| n.trim().parse::<f64>().ok())
                            .collect();
                        if nums.len() != 4 {
                            return Err(ParseError::InvalidValue {
                                message: format!(
                                    "--clip expects 'x,y,w,h' (4 numbers), got '{raw}'"
                                ),
                                usage: "screenshot --clip <x,y,w,h> [path]",
                            });
                        }
                        clip = Some(json!({
                            "x": nums[0], "y": nums[1], "width": nums[2], "height": nums[3]
                        }));
                        i += 1;
                    }
                    // `--selector <sel>` names the element explicitly, so a
                    // lone positional is unambiguously the path, in any order:
                    // `screenshot out.png --selector main` used to read the
                    // path as the selector and fail with "Element not found".
                    "--selector" | "-s" => {
                        let v =
                            rest.get(i + 1)
                                .filter(|v| !v.starts_with('-'))
                                .ok_or_else(|| ParseError::MissingArguments {
                                    context: "screenshot --selector".to_string(),
                                    usage: "screenshot [path] --selector <selector|@ref>",
                                })?;
                        if selector_flag.is_some() {
                            return Err(ParseError::InvalidValue {
                                message: "screenshot: --selector given twice".to_string(),
                                usage: "screenshot [path] --selector <selector|@ref>",
                            });
                        }
                        selector_flag = Some(*v);
                        i += 1;
                    }
                    // An option we do not know must not fall through as a
                    // selector or a path: that is how a typo becomes a
                    // confusing "Element not found".
                    other if other.starts_with('-') && other.len() > 1 => {
                        return Err(ParseError::InvalidValue {
                            message: format!("screenshot: unknown option '{other}'"),
                            usage: SCREENSHOT_USAGE,
                        });
                    }
                    other => positional.push(other),
                }
                i += 1;
            }
            if positional.len() > 2 {
                return Err(ParseError::InvalidValue {
                    message: format!(
                        "screenshot takes at most a selector and a path; got {}",
                        positional.join(" ")
                    ),
                    usage: SCREENSHOT_USAGE,
                });
            }
            let (selector, path) = match (selector_flag, positional.first(), positional.get(1)) {
                (Some(_), Some(_), Some(_)) => {
                    return Err(ParseError::InvalidValue {
                        message: format!(
                            "screenshot: with --selector, only one positional (the path) is \
                             allowed; got {}",
                            positional.join(" ")
                        ),
                        usage: SCREENSHOT_USAGE,
                    });
                }
                (Some(sel), first, None) => (Some(sel), first.copied()),
                (None, Some(first), Some(second)) => {
                    // Two args: selector then path, or a path given first
                    // (`screenshot out.png main`), which only an image path
                    // can be mistaken for.
                    if screenshot_arg_is_image_path(first) && !screenshot_arg_is_image_path(second)
                    {
                        (Some(*second), Some(*first))
                    } else {
                        (Some(*first), Some(*second))
                    }
                }
                (None, Some(first), None) => {
                    // One arg: determine if it's a selector or a path
                    let is_relative_path = first.starts_with("./") || first.starts_with("../");
                    let is_selector = !is_relative_path
                        && (first.starts_with('.')
                            || first.starts_with('#')
                            || first.starts_with('@'));
                    let has_path_extension = first.ends_with(".png")
                        || first.ends_with(".jpg")
                        || first.ends_with(".jpeg")
                        || first.ends_with(".webp");
                    let is_path = is_relative_path || first.contains('/') || has_path_extension;
                    if is_selector || !is_path {
                        (Some(*first), None)
                    } else {
                        (None, Some(*first))
                    }
                }
                _ => (None, None),
            };
            let mut cmd = json!({
                "id": id, "action": "screenshot",
                "path": path, "selector": selector,
                "fullPage": full_page, "annotate": flags.annotate
            });
            if allow_window_restore {
                cmd["allowWindowRestore"] = json!(true);
            }
            if full_res {
                cmd["fullRes"] = json!(true);
            }
            if base64 {
                cmd["base64"] = json!(true);
            }
            if let Some(c) = clip {
                cmd["clip"] = c;
            }
            if let Some(w) = max_width {
                cmd["maxWidth"] = json!(w);
            }
            if let Some(h) = max_height {
                cmd["maxHeight"] = json!(h);
            }
            if let Some(s) = scale {
                cmd["scale"] = json!(s);
            }
            if let Some(t) = tab {
                cmd["tab"] = json!(t);
            }
            if let Some(ref fmt) = flags.screenshot_format {
                cmd["format"] = json!(fmt);
            }
            if let Some(q) = flags.screenshot_quality {
                cmd["quality"] = json!(q);
                if flags.screenshot_format.as_deref() != Some("jpeg") {
                    eprintln!(
                        "{} --screenshot-quality is ignored for PNG; use --screenshot-format jpeg",
                        color::warning_indicator()
                    );
                }
            }
            if let Some(ref dir) = flags.screenshot_dir {
                cmd["screenshotDir"] = json!(dir);
            }
            Ok(cmd)
        }
        // Canvas/WebGL apps (Figma, games, maps, charts, drawing tools) render to a
        // <canvas> with no DOM/refs to read. `canvas` extracts what's actually
        // rendered: `list` enumerates canvases; `capture` saves a canvas to PNG via
        // toDataURL (full backing-store resolution) with a CDP-screenshot fallback
        // for WebGL contexts (no preserveDrawingBuffer) or cross-origin-tainted ones.
        "canvas" => {
            match rest.first().copied() {
                Some("list") => Ok(json!({ "id": id, "action": "canvas_list" })),
                Some("capture") => {
                    let force_screenshot = rest.contains(&"--screenshot");
                    let pos: Vec<&str> = rest[1..]
                        .iter()
                        .copied()
                        .filter(|a| !a.starts_with("--"))
                        .collect();
                    // `capture [selector] [path]`: a selector starts with . # @ or is
                    // a tag; a path contains / or ends in an image extension.
                    let is_path = |s: &str| {
                        s.contains('/')
                            || s.ends_with(".png")
                            || s.ends_with(".jpg")
                            || s.ends_with(".jpeg")
                            || s.ends_with(".webp")
                    };
                    let (selector, path) = match (pos.first(), pos.get(1)) {
                        (Some(a), Some(b)) => (Some(*a), Some(*b)),
                        (Some(a), None) if is_path(a) => (None, Some(*a)),
                        (Some(a), None) => (Some(*a), None),
                        _ => (None, None),
                    };
                    let mut cmd = json!({ "id": id, "action": "canvas_capture" });
                    if let Some(s) = selector {
                        cmd["selector"] = json!(s);
                    }
                    if let Some(p) = path {
                        cmd["path"] = json!(p);
                    }
                    if force_screenshot {
                        cmd["forceScreenshot"] = json!(true);
                    }
                    Ok(cmd)
                }
                _ => Err(ParseError::InvalidValue {
                    message: "canvas needs a subcommand".to_string(),
                    usage: "canvas list | canvas capture [selector] [path] [--screenshot]",
                }),
            }
        }
        "pdf" => {
            let path = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "pdf".to_string(),
                usage: "pdf <path>",
            })?;
            Ok(json!({ "id": id, "action": "pdf", "path": path }))
        }

        // === Accessibility actions ===
        // What an element supports beyond a click, read from its live
        // accessibility state — and performing one of exactly those.
        "actions" => {
            let sel = rest.first().ok_or(ParseError::MissingArguments {
                context: "actions".to_string(),
                usage: "actions <@ref>",
            })?;
            Ok(json!({ "id": id, "action": "actions", "selector": sel }))
        }
        "do" => {
            let sel = rest.first().ok_or(ParseError::MissingArguments {
                context: "do".to_string(),
                usage: "do <@ref> <action>",
            })?;
            let act = rest.get(1).ok_or(ParseError::MissingArguments {
                context: "do".to_string(),
                usage: "do <@ref> <action>   (run `actions <@ref>` to list them)",
            })?;
            Ok(json!({ "id": id, "action": "do", "selector": sel, "actionName": act }))
        }

        // Select a run of text inside an editable element, or place the caret
        // next to it (issue #226). `fill` replaces everything and `type`
        // appends; neither can touch one phrase inside a long field.
        "select-text" => {
            let sel = rest.first().ok_or(ParseError::MissingArguments {
                context: "select-text".to_string(),
                usage: "select-text <@ref|selector> <text> [--prefix <s>] [--suffix <s>] \
                        [--cursor-before|--cursor-after]",
            })?;
            let text = rest.get(1).ok_or(ParseError::MissingArguments {
                context: "select-text".to_string(),
                usage: "select-text <@ref|selector> <text>   (the text to select inside it)",
            })?;
            let mut cmd = json!({
                "id": id,
                "action": "select_text",
                "selector": sel,
                "text": text,
            });
            let obj = cmd.as_object_mut().unwrap();
            let mut i = 2;
            while i < rest.len() {
                match rest[i] {
                    "--prefix" => {
                        if let Some(v) = rest.get(i + 1) {
                            obj.insert("prefix".to_string(), json!(v));
                            i += 1;
                        }
                    }
                    "--suffix" => {
                        if let Some(v) = rest.get(i + 1) {
                            obj.insert("suffix".to_string(), json!(v));
                            i += 1;
                        }
                    }
                    "--cursor-before" => {
                        obj.insert("selectionType".to_string(), json!("cursor_before"));
                    }
                    "--cursor-after" => {
                        obj.insert("selectionType".to_string(), json!("cursor_after"));
                    }
                    // The text is ONE argument. An unquoted phrase arrives as
                    // several, and dropping the tail would select a shorter run
                    // than asked for while reporting success — say so instead.
                    extra => {
                        return Err(ParseError::InvalidValue {
                            message: format!(
                                "unexpected argument '{extra}' — select-text takes the text as a \
                                 single argument, so quote it: select-text {sel} \"{text} \
                                 {extra}\""
                            ),
                            usage: "select-text <@ref|selector> <text> [--prefix <s>] \
                                    [--suffix <s>] [--cursor-before|--cursor-after]",
                        });
                    }
                }
                i += 1;
            }
            Ok(cmd)
        }

        // Paste content with a MIME type instead of typing it (issue #227).
        // Never touches the user's real clipboard — the payload rides on a
        // synthetic ClipboardEvent.
        "paste" => {
            let mut text_parts: Vec<&str> = Vec::new();
            let mut cmd = json!({ "id": id, "action": "paste" });
            let obj = cmd.as_object_mut().unwrap();
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--format" | "-f" => {
                        if let Some(v) = rest.get(i + 1) {
                            obj.insert("format".to_string(), json!(v));
                            i += 1;
                        }
                    }
                    "--selector" | "--on" => {
                        if let Some(v) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(v));
                            i += 1;
                        }
                    }
                    other => text_parts.push(other),
                }
                i += 1;
            }
            if text_parts.is_empty() {
                return Err(ParseError::MissingArguments {
                    context: "paste".to_string(),
                    usage: "paste <text> [--format text|md|html] [--selector <sel>]",
                });
            }
            obj.insert("text".to_string(), json!(text_parts.join(" ")));
            Ok(cmd)
        }

        // === Snapshot ===
        "snapshot" => {
            let mut cmd = json!({ "id": id, "action": "snapshot" });
            let obj = cmd.as_object_mut().unwrap();
            // The daemon outlives the shell that started it, so an opt-out set
            // on this invocation has to travel with the command to count.
            if let Ok(v) = std::env::var("AGENT_BROWSER_SPARSE_SCREENSHOT") {
                obj.insert("sparseScreenshot".to_string(), json!(v));
            }
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "-i" | "--interactive" => {
                        obj.insert("interactive".to_string(), json!(true));
                    }
                    "-c" | "--compact" => {
                        obj.insert("compact".to_string(), json!(true));
                    }
                    "-C" | "--cursor" => {
                        obj.insert("cursor".to_string(), json!(true));
                    }
                    "-u" | "--urls" => {
                        obj.insert("urls".to_string(), json!(true));
                    }
                    "--reveal-values" => {
                        obj.insert("revealValues".to_string(), json!(true));
                    }
                    // Keep text a person can't see (#781); left out by default.
                    "--include-hidden" => {
                        obj.insert("includeHidden".to_string(), json!(true));
                    }
                    "--dom" => {
                        obj.insert("dom".to_string(), json!(true));
                    }
                    "-d" | "--depth" => {
                        if let Some(d) = rest.get(i + 1) {
                            if let Ok(n) = d.parse::<i32>() {
                                obj.insert("maxDepth".to_string(), json!(n));
                                i += 1;
                            }
                        }
                    }
                    "-s" | "--selector" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(s));
                            i += 1;
                        }
                    }
                    "-f" | "--filter" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("filter".to_string(), json!(s));
                            i += 1;
                        }
                    }
                    // Output budget: cap the tree at N bytes, cut between nodes,
                    // and report the cursor to read on from. `--from` resumes.
                    // Only what changed since this session's last snapshot of
                    // the same page, with the same options.
                    "--diff" => {
                        obj.insert("diff".to_string(), json!(true));
                    }
                    "--max-bytes" => {
                        if let Some(v) = rest.get(i + 1) {
                            if let Ok(n) = v.parse::<u64>() {
                                obj.insert("maxBytes".to_string(), json!(n));
                                i += 1;
                            }
                        }
                    }
                    "--from" => {
                        if let Some(v) = rest.get(i + 1) {
                            if let Ok(n) = v.parse::<u64>() {
                                obj.insert("from".to_string(), json!(n));
                                i += 1;
                            }
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            Ok(cmd)
        }

        // === Eval ===
        "eval" => {
            // Optional leading `--frame <selector|url|index>` (issue #58): run the
            // script in that frame's context instead of the main frame. Default
            // (no flag) stays the main frame. Leading-only so it never eats a token
            // from the script body.
            let mut frame: Option<String> = None;
            // Optional leading `--background`: start the expression in the page
            // and poll for its value, so it may run past the relay's ~8s limit on
            // one evaluation. Reuses the `site` adapter runner.
            let background = rest.first() == Some(&"--background");
            let rest: Vec<&str> = if background { rest[1..].to_vec() } else { rest };
            let rest: Vec<&str> = if rest.first() == Some(&"--frame") {
                let val = rest.get(1).copied().ok_or(ParseError::InvalidValue {
                    message: "eval --frame requires a value (CSS selector, @ref, url substring, \
                              or frame index)"
                        .to_string(),
                    usage: "eval --frame <selector|url|index> <js>",
                })?;
                frame = Some(val.to_string());
                rest[2..].to_vec()
            } else {
                rest.clone()
            };

            // Check for flags: -b/--base64, --stdin, or --file <path>
            let (is_base64, is_stdin, is_file, script_parts): (bool, bool, bool, &[&str]) =
                if rest.first() == Some(&"-b") || rest.first() == Some(&"--base64") {
                    (true, false, false, &rest[1..])
                } else if rest.first() == Some(&"--stdin") {
                    (false, true, false, &rest[1..])
                } else if rest.first() == Some(&"--file") {
                    (false, false, true, &rest[1..])
                } else {
                    (false, false, false, rest.as_slice())
                };

            let script = if is_file {
                // Read the script from a file. Avoids shell-mangling of inline JS
                // (non-ASCII identifiers/strings, quotes, large scripts) — the file
                // is read as UTF-8 and sent verbatim.
                let path = script_parts.first().ok_or(ParseError::InvalidValue {
                    message: "eval --file requires a path".to_string(),
                    usage: "eval --file <path>",
                })?;
                std::fs::read_to_string(path).map_err(|e| ParseError::InvalidValue {
                    message: format!("eval --file: cannot read {path}: {e}"),
                    usage: "eval --file <path>",
                })?
            } else if is_stdin {
                // Read script from stdin
                let stdin = io::stdin();
                let lines: Vec<String> = stdin
                    .lock()
                    .lines()
                    .map(|l| l.unwrap_or_default())
                    .collect();
                lines.join("\n")
            } else {
                let raw_script = script_parts.join(" ");
                if is_base64 {
                    let decoded =
                        STANDARD
                            .decode(&raw_script)
                            .map_err(|_| ParseError::InvalidValue {
                                message: "Invalid base64 encoding".to_string(),
                                usage: "eval -b <base64-encoded-script>",
                            })?;
                    String::from_utf8(decoded).map_err(|_| ParseError::InvalidValue {
                        message: "Base64 decoded to invalid UTF-8".to_string(),
                        usage: "eval -b <base64-encoded-script>",
                    })?
                } else {
                    raw_script
                }
            };
            if background {
                if frame.is_some() {
                    return Err(ParseError::InvalidValue {
                        message: "eval --background runs in the main frame; drop --frame"
                            .to_string(),
                        usage: "eval --background <js expression>",
                    });
                }
                let run_key = uuid::Uuid::new_v4().simple().to_string();
                let timeout = crate::site::DEFAULT_RUN_TIMEOUT_MS;
                return Ok(json!({
                    "id": id,
                    "action": "site",
                    // No domain: run on the page as it is, don't navigate.
                    "domain": "",
                    "script": crate::site::build_expr_start(&script),
                    "runKey": run_key,
                    "files": {},
                    "runTimeoutMs": timeout,
                    "timeout_ms": timeout + 10_000,
                    // A plain evaluation: its value is data, never an adapter error.
                    "rawEval": true,
                }));
            }
            let mut action = json!({ "id": id, "action": "evaluate", "script": script });
            if let Some(f) = frame {
                action["frame"] = Value::String(f);
            }
            Ok(action)
        }

        "site" => {
            // `site <name>/<command> [positional...] [--key value]`. The
            // `update`/`list`/`info` subcommands are handled CLI-side (main.rs)
            // and never reach here — by this point `rest[0]` is a `name/cmd`
            // adapter spec. Load it, map the args onto the adapter's declared
            // `args`, and emit a `site` action: the daemon navigates to the
            // adapter's @meta.domain (reusing the tab if already there) and evals
            // the adapter function in the site's own logged-in page.
            // `site analyze [url]`: scan the page for an adapter's data source.
            if rest.first() == Some(&"analyze") {
                let mut cmd = json!({ "id": id, "action": "site_analyze" });
                if let Some(url) = rest.get(1) {
                    cmd["url"] = json!(url);
                }
                return Ok(cmd);
            }
            // `site verify <name>/<cmd> [args] [--write-fixture]`: a normal run,
            // then main.rs compares the result's shape with the stored fixture.
            let (verify, rest): (Option<bool>, Vec<&str>) = if rest.first() == Some(&"verify") {
                let write = rest.contains(&"--write-fixture");
                let kept = rest[1..]
                    .iter()
                    .filter(|a| **a != "--write-fixture")
                    .copied()
                    .collect();
                (Some(write), kept)
            } else {
                (None, rest.to_vec())
            };
            let spec = rest.first().ok_or(ParseError::InvalidValue {
                message: "site requires <name>/<command> (run `chrome-use site list`)".to_string(),
                usage: "site <name>/<command> [args]",
            })?;
            let adapter =
                crate::site::load_adapter(spec).map_err(|e| ParseError::InvalidValue {
                    message: e,
                    usage: "site <name>/<command> [args]",
                })?;
            let domain = adapter
                .domain()
                .ok_or(ParseError::InvalidValue {
                    message: format!("site: adapter `{spec}` @meta is missing a \"domain\""),
                    usage: "site <name>/<command>",
                })?
                .to_string();
            // Split remaining args: `--key value` → named, everything else →
            // positional. `--until-done` takes no value (unless the adapter
            // declares an arg of that name).
            let mut positional: Vec<String> = Vec::new();
            let mut named: Vec<(String, String)> = Vec::new();
            let mut until_done = false;
            let mut it = rest[1..].iter();
            while let Some(a) = it.next() {
                if let Some(key) = a.strip_prefix("--") {
                    if key == "until-done" && crate::site::is_runner_flag(&adapter, key) {
                        until_done = true;
                        continue;
                    }
                    let val = it.next().map(|s| s.to_string()).unwrap_or_default();
                    named.push((key.to_string(), val));
                } else {
                    positional.push(a.to_string());
                }
            }
            let mut read_stdin = || {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
                    .map_err(|e| format!("site: read stdin: {e}"))?;
                if buf.is_empty() {
                    return Err("site: `@-` read an empty stdin".to_string());
                }
                Ok(buf)
            };
            let inv = crate::site::prepare_invocation(
                &adapter,
                &positional,
                &named,
                until_done,
                &mut read_stdin,
            )
            .map_err(|message| ParseError::InvalidValue {
                message,
                usage: "site <name>/<command> [args]",
            })?;
            // Ke's city sites are separate origins. Navigate to the selected
            // city before running the same-origin listing reader (#937).
            let domain = if *spec == "ke/ershoufang" && domain == "ke.com" {
                let city = inv.args["city"].as_str().unwrap_or("bj");
                if !(2..=16).contains(&city.len())
                    || !city
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                {
                    return Err(ParseError::InvalidValue {
                        message: "Expected a Ke city code such as dl".into(),
                        usage: "site ke/ershoufang --city dl",
                    });
                }
                format!("{city}.ke.com")
            } else {
                domain
            };
            // Inject the family's shared `_helper` (e.g. twitter/_helper's
            // findGraphQLQueryId) so adapters that call it don't ReferenceError (#99).
            let family = spec.split('/').next().unwrap_or("");
            let helper = crate::site::load_family_helper(family);
            let run_key = uuid::Uuid::new_v4().simple().to_string();
            let script =
                crate::site::build_start(&adapter, &inv.args, helper.as_deref(), &inv.files);
            let run_timeout_ms = inv.options.effective_timeout_ms(&adapter);
            Ok(json!({
                "id": id,
                "action": "site",
                "domain": domain,
                "script": script,
                "runKey": run_key,
                "files": inv.files,
                "untilDone": inv.options.until_done,
                "retryStatuses": crate::site::retry_statuses(&adapter),
                "isolated": adapter.isolated(),
                "runTimeoutMs": run_timeout_ms,
                // The CLI's socket read waits timeout_ms + a margin, so a long run
                // is not cut off client-side before the daemon answers.
                "timeout_ms": run_timeout_ms + 10_000,
                "verify": verify.map(|write| json!({ "spec": spec, "writeFixture": write })),
                // For main.rs: a failed read can retry through OpenCLI's
                // same-named command with the same arguments.
                "spec": spec,
                "siteArgs": inv.args.clone(),
                // For main.rs (#479): after an automatic sign-in, a read is
                // rerun; a write only when the adapter itself said it was not
                // signed in (so it wrote nothing).
                "readOnly": adapter.meta.get("readOnly").and_then(|v| v.as_bool()) == Some(true),
            }))
        }

        // `adopt <url|targetId>`: the adoption happens at daemon connect (driven by
        // the AGENT_BROWSER_ADOPT env main.rs set + a forced-fresh daemon), so by
        // the time this command runs the tab is already attached. Resolve to a
        // `url` read so the response confirms which tab got adopted.
        "adopt" => Ok(json!({ "id": id, "action": "url" })),

        // `keep`: leave the active tab for the user — exempt it from the daemon's
        // auto-close/idle cleanup and remove it from the session's tab group.
        //
        // `--as <reason>` records WHY it was left, because keeping works by
        // dropping ownership and that erases the only record: afterwards a kept
        // tab is indistinguishable from one we never touched, so `tab list`
        // cannot answer "why is this still open?". Two reasons, from the tab
        // model this mirrors: `deliverable` (the tab IS the result — an edited
        // doc, a checkout page) and `handoff` (next turn resumes here — waiting
        // on a login, an approval, a code). Bare `keep` stays `deliverable`, so
        // every existing caller keeps its current meaning.
        "keep" => {
            const REASONS: [&str; 2] = ["deliverable", "handoff"];
            const USAGE: &str = "keep [--as deliverable|handoff] | keep --release";
            match rest.first().copied() {
                None => Ok(json!({ "id": id, "action": "keep", "reason": "deliverable" })),
                Some("--release") => {
                    if let Some(extra) = rest.get(1) {
                        return Err(ParseError::InvalidValue {
                            message: format!("keep --release takes no arguments (got `{extra}`)"),
                            usage: USAGE,
                        });
                    }
                    Ok(json!({ "id": id, "action": "keep", "release": true }))
                }
                Some("--as") => {
                    let reason = rest.get(1).copied().ok_or(ParseError::InvalidValue {
                        message: "keep --as requires a reason".to_string(),
                        usage: USAGE,
                    })?;
                    if !REASONS.contains(&reason) {
                        return Err(ParseError::InvalidValue {
                            message: format!(
                                "`{reason}` is not a keep reason. Use `deliverable` (the tab is \
                                 the result) or `handoff` (next turn resumes here)."
                            ),
                            usage: USAGE,
                        });
                    }
                    Ok(json!({ "id": id, "action": "keep", "reason": reason }))
                }
                Some(other) => Err(ParseError::InvalidValue {
                    message: format!("unknown option `{other}` for keep"),
                    usage: USAGE,
                }),
            }
        }

        // `done [--keep [<tab>]]...`: the agent's task is over. Each `--keep`
        // leaves one tab for the user (bare: the active tab) the way `keep`
        // does; every other tab the session opened closes, as with `close`.
        "done" => {
            const USAGE: &str = "done [--keep [<tab>]]...";
            let mut keep: Vec<String> = Vec::new();
            let mut keep_active = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--keep" => match rest.get(i + 1).filter(|v| !v.starts_with("--")) {
                        Some(tab) => {
                            keep.push(tab.to_string());
                            i += 2;
                        }
                        None => {
                            keep_active = true;
                            i += 1;
                        }
                    },
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!(
                                "unknown argument `{other}` for done; name each tab to leave open \
                                 with --keep <tab>"
                            ),
                            usage: USAGE,
                        })
                    }
                }
            }
            Ok(json!({ "id": id, "action": "done", "keep": keep, "keepActive": keep_active }))
        }

        // === Stealth self-check ===
        "stealth" => {
            // `stealth [status]` — local stealth self-check: mode, live probes
            // (navigator.webdriver, window.chrome, plugins, UA), and the list of
            // active overrides. --json for a stable machine-readable shape.
            // (Distinct from `doctor`, which checks install/env/Chrome health.)
            Ok(json!({ "id": id, "action": "stealth_status" }))
        }

        // `cf-status` — Cloudflare challenge/clearance preflight: is the page
        // currently a CF challenge, and is there a still-valid cf_clearance (the
        // HttpOnly persistence cookie)? Lets an agent SKIP re-solving when already
        // cleared, and know when it must solve. Persistence optimization.
        "cf-status" | "cf" | "cloudflare-status" | "clearance" => {
            Ok(json!({ "id": id, "action": "cf_status" }))
        }

        // === Close ===
        "close" | "quit" | "exit" => {
            let forget = rest.contains(&"--forget-untracked");
            if forget && rest.iter().any(|a| !a.starts_with("--") || *a == "--all") {
                return Err(ParseError::InvalidValue {message: "--forget-untracked applies only to this session's close, not a tab or --all".to_string(), usage:"close --forget-untracked"});
            }
            // `close <tab>` closes only that tab (and the output says "Tab
            // closed"); bare `close` closes the browser/session. `close --all` is
            // intercepted earlier in the dispatcher. Previously `close t12` still
            // ran a browser close and alarmingly printed "Browser closed" (#26).
            if let Some(tab_ref) = rest.iter().find(|a| !a.starts_with("--")) {
                Ok(json!({ "id": id, "action": "tab_close", "tabId": tab_ref }))
            } else if forget {
                Ok(json!({ "id": id, "action": "close", "forgetUntracked": true }))
            } else {
                Ok(json!({ "id": id, "action": "close" }))
            }
        }

        // The active tab's stable handle — `targetId` survives cross-process
        // navigation and is reusable across sessions, so an agent can hold it
        // instead of re-deriving "which tab is live" from `tabs` each step (#26).
        "current" => Ok(json!({ "id": id, "action": "current" })),

        // === Inspect ===
        "inspect" => Ok(json!({ "id": id, "action": "inspect" })),

        // === Authentication Vault ===
        "auth" => {
            let sub = rest.first().map(|s| s.as_ref());
            match sub {
                Some("save") => {
                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "auth save".to_string(),
                        usage: "chrome-use auth save <name> --url <url> --username <user> --password <pass>",
                    })?;

                    let mut url = None;
                    let mut username = None;
                    let mut password = None;
                    let mut password_stdin = false;
                    let mut username_selector = None;
                    let mut password_selector = None;
                    let mut submit_selector = None;

                    let mut j = 2;
                    while j < rest.len() {
                        match rest[j] {
                            "--url" => {
                                url = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--username" => {
                                username = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--password" => {
                                password = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--password-stdin" => {
                                password_stdin = true;
                            }
                            "--username-selector" => {
                                username_selector = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--password-selector" => {
                                password_selector = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--submit-selector" => {
                                submit_selector = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            other => {
                                if other.starts_with("--") {
                                    return Err(ParseError::InvalidValue {
                                        message: format!("unknown flag '{}' for auth save", other),
                                        usage: "chrome-use auth save <name> --url <url> --username <user> --password <pass>",
                                    });
                                }
                            }
                        }
                        j += 1;
                    }

                    let url_val = url.ok_or_else(|| ParseError::MissingArguments {
                        context: "auth save".to_string(),
                        usage: "chrome-use auth save <name> --url <url> --username <user> --password <pass> [--password-stdin]",
                    })?;
                    let user_val = username.ok_or_else(|| ParseError::MissingArguments {
                        context: "auth save".to_string(),
                        usage: "chrome-use auth save <name> --url <url> --username <user> --password <pass> [--password-stdin]",
                    })?;

                    if !password_stdin && password.is_none() {
                        return Err(ParseError::MissingArguments {
                            context: "auth save".to_string(),
                            usage: "chrome-use auth save <name> --url <url> --username <user> --password <pass> [--password-stdin]",
                        });
                    }

                    let mut cmd = json!({
                        "id": id,
                        "action": "auth_save",
                        "name": name,
                        "url": url_val,
                        "username": user_val,
                    });
                    if password_stdin {
                        cmd["passwordStdin"] = json!(true);
                    }
                    if let Some(pass_val) = password {
                        cmd["password"] = json!(pass_val);
                    }
                    if let Some(us) = username_selector {
                        cmd["usernameSelector"] = json!(us);
                    }
                    if let Some(ps) = password_selector {
                        cmd["passwordSelector"] = json!(ps);
                    }
                    if let Some(ss) = submit_selector {
                        cmd["submitSelector"] = json!(ss);
                    }
                    Ok(cmd)
                }
                Some("login")
                    if ["--bwu", "--1password", "--keytomo"]
                        .iter()
                        .any(|m| rest.contains(m)) =>
                {
                    crate::bwu_login::parse(&rest[1..], &id)
                }
                Some("login") => {
                    // The flag may come before or after the name.
                    let name = rest
                        .iter()
                        .skip(1)
                        .find(|a| !a.starts_with("--"))
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: "auth login".to_string(),
                            usage: "chrome-use auth login <name> [--no-navigate] | auth login --bwu|--1password|--keytomo [--item <id>] [--passkey | --totp] [--no-submit]",
                        })?;
                    let no_navigate = rest.contains(&"--no-navigate");
                    Ok(
                        json!({ "id": id, "action": "auth_login", "name": name, "noNavigate": no_navigate }),
                    )
                }
                Some("list") => Ok(json!({ "id": id, "action": "auth_list" })),
                Some("delete") | Some("remove") => {
                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "auth delete".to_string(),
                        usage: "chrome-use auth delete <name>",
                    })?;
                    Ok(json!({ "id": id, "action": "auth_delete", "name": name }))
                }
                Some("show") => {
                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "auth show".to_string(),
                        usage: "chrome-use auth show <name>",
                    })?;
                    Ok(json!({ "id": id, "action": "auth_show", "name": name }))
                }
                _ => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.unwrap_or("(none)").to_string(),
                    valid_options: &["save", "login", "list", "delete", "show"],
                }),
            }
        }

        // === Action Confirmation ===
        "confirm" => {
            let cid = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "confirm".to_string(),
                usage: "chrome-use confirm <confirmation-id>",
            })?;
            Ok(json!({ "id": id, "action": "confirm", "confirmationId": cid }))
        }
        "deny" => {
            let cid = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "deny".to_string(),
                usage: "chrome-use deny <confirmation-id>",
            })?;
            Ok(json!({ "id": id, "action": "deny", "confirmationId": cid }))
        }

        // === Connect (CDP) ===
        "connect" => {
            let endpoint = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "connect".to_string(),
                usage: "connect <port|url>",
            })?;
            // Check if it's a URL (ws://, wss://, http://, https://)
            if endpoint.starts_with("ws://")
                || endpoint.starts_with("wss://")
                || endpoint.starts_with("http://")
                || endpoint.starts_with("https://")
            {
                Ok(json!({ "id": id, "action": "launch", "cdpUrl": endpoint }))
            } else {
                // It's a port number - validate and use cdpPort field
                let port: u16 = match endpoint.parse::<u32>() {
                    Ok(0) => {
                        return Err(ParseError::InvalidValue {
                            message: "Invalid port: port must be greater than 0".to_string(),
                            usage: "connect <port|url>",
                        });
                    }
                    Ok(p) if p > 65535 => {
                        return Err(ParseError::InvalidValue {
                            message: format!(
                                "Invalid port: {} is out of range (valid range: 1-65535)",
                                p
                            ),
                            usage: "connect <port|url>",
                        });
                    }
                    Ok(p) => p as u16,
                    Err(_) => {
                        return Err(ParseError::InvalidValue {
                            message: connect_endpoint_error(endpoint),
                            usage: "connect <port|url>",
                        });
                    }
                };
                Ok(json!({ "id": id, "action": "launch", "cdpPort": port }))
            }
        }

        // === Runtime stream control ===
        "stream" => match rest.first().copied() {
            Some("enable") => {
                let mut cmd = json!({ "id": id, "action": "stream_enable" });
                let mut i = 1;
                while i < rest.len() {
                    match rest[i] {
                        "--port" => {
                            let value =
                                rest.get(i + 1)
                                    .ok_or_else(|| ParseError::MissingArguments {
                                        context: "stream enable --port".to_string(),
                                        usage: "stream enable [--port <port>]",
                                    })?;
                            let port =
                                value.parse::<u32>().map_err(|_| ParseError::InvalidValue {
                                    message: format!(
                                        "Invalid port: '{}' is not a valid integer",
                                        value
                                    ),
                                    usage: "stream enable [--port <port>]",
                                })?;
                            if port > u16::MAX as u32 {
                                return Err(ParseError::InvalidValue {
                                    message: format!(
                                        "Invalid port: {} is out of range (valid range: 0-65535)",
                                        port
                                    ),
                                    usage: "stream enable [--port <port>]",
                                });
                            }
                            cmd["port"] = json!(port);
                            i += 2;
                        }
                        flag => {
                            return Err(ParseError::InvalidValue {
                                message: format!("Unknown flag for stream enable: {}", flag),
                                usage: "stream enable [--port <port>]",
                            });
                        }
                    }
                }
                Ok(cmd)
            }
            Some("disable") => Ok(json!({ "id": id, "action": "stream_disable" })),
            Some("status") => Ok(json!({ "id": id, "action": "stream_status" })),
            Some(sub) => Err(ParseError::UnknownSubcommand {
                subcommand: sub.to_string(),
                valid_options: &["enable", "disable", "status"],
            }),
            None => Err(ParseError::MissingArguments {
                context: "stream".to_string(),
                usage: "stream <enable|disable|status>",
            }),
        },

        // === Get ===
        "get" => parse_get(&rest, &id),

        // List every frame the session can reach (top + same-process child
        // frames + out-of-process iframes), with a text-length per frame so you
        // can see where a listing's description actually lives (issue #27).
        "frames" => Ok(json!({ "id": id, "action": "frames" })),

        // `diagnose` — why is this page blank? Fetches each script/stylesheet to
        // catch 404s + MIME mismatches (a .js served as text/html = wrong base
        // path), checks the app root mounted, flags console-capture-off (#90.5).
        "diagnose" => Ok(json!({ "id": id, "action": "diagnose" })),

        // Top-level shortcuts for `get <x>` status reads — users naturally type
        // `chrome-use url` / `cdp-url` / `title` without the `get` prefix
        // (and expect `cdp-url`/`cdp_url` to work interchangeably).
        "url" | "cdp-url" | "cdp_url" | "title" | "html" | "text" | "value" | "count" | "box"
        | "styles" | "attr" => {
            let sub = if cmd == "cdp_url" { "cdp-url" } else { cmd };
            let mut get_args: Vec<&str> = Vec::with_capacity(rest.len() + 1);
            get_args.push(sub);
            get_args.extend_from_slice(&rest);
            parse_get(&get_args, &id)
        }

        // Hyphen/underscore aliases for `get text <selector>` — agents naturally
        // guess `get-text` / `get_text` (issue #8.4).
        "get-text" | "get_text" => {
            let mut get_args: Vec<&str> = Vec::with_capacity(rest.len() + 1);
            get_args.push("text");
            get_args.extend_from_slice(&rest);
            parse_get(&get_args, &id)
        }

        // === Is (state checks) ===
        "is" => parse_is(&rest, &id),
        "expect" => parse_expect(&rest, &id),
        "extract" => parse_extract(&rest, &id),
        "form" => parse_form(&rest, &id),

        // === Find (locators) ===
        "find" => parse_find(&rest, &id),

        // === Read (agent-readable text extraction) ===
        "read" => parse_read(&rest, &id, flags),

        // === Mouse ===
        "mouse" => parse_mouse(&rest, &id),

        // === Viewport / window size ===
        // Top-level shortcut for `set viewport` — agents (and the author, in
        // issue #47) reach for `viewport`/`resize` first. Uses a CDP virtual
        // viewport, so it also works on the extension relay without yanking the
        // user's real window around.
        "viewport" | "resize" => parse_viewport(&rest, &id),

        // === Set (browser settings) ===
        "set" => parse_set(&rest, &id),

        // === Network ===
        "network" => parse_network(&rest, &id),

        // === Storage ===
        "storage" => parse_storage(&rest, &id),

        // === Cookies ===
        "cookies" => {
            let op = rest.first().unwrap_or(&"get");
            match *op {
                "transfer" => {
                    // Copy a logged-in session between Chrome profiles: decrypt
                    // the SOURCE profile's on-disk cookie store and inject the
                    // cookies into the active (connected) session — no CDP access
                    // to the source, no Chrome restart.
                    //   cookies transfer --from <profile> [--domain <d>[,<d>]]
                    // `--from` wins; otherwise the global `--profile` is used.
                    let from = rest
                        .iter()
                        .position(|a| *a == "--from")
                        .and_then(|i| rest.get(i + 1).copied())
                        .or(flags.profile.as_deref());
                    let from = from.ok_or_else(|| ParseError::MissingArguments {
                        context: "cookies transfer".to_string(),
                        usage: "cookies transfer --from <profile> [--domain <domain>[,<domain>]]",
                    })?;
                    let domain = rest
                        .iter()
                        .position(|a| *a == "--domain")
                        .and_then(|i| rest.get(i + 1).copied());
                    let cookies =
                        crate::cookie_export::export_cookies(from, domain).map_err(|e| {
                            ParseError::InvalidValue {
                                message: format!("cookies transfer: {}", e),
                                usage: "cookies transfer --from <profile> [--domain <domain>]",
                            }
                        })?;
                    if cookies.is_empty() {
                        return Err(ParseError::InvalidValue {
                            message: format!(
                                "cookies transfer: no cookies found in profile \"{}\"{}",
                                from,
                                domain
                                    .map(|d| format!(" for domain {}", d))
                                    .unwrap_or_default()
                            ),
                            usage: "cookies transfer --from <profile> [--domain <domain>]",
                        });
                    }
                    Ok(json!({
                        "id": id,
                        "action": "cookies_set",
                        "cookies": cookies,
                    }))
                }
                "set" => {
                    // --curl <file> mode: import cookies from a JSON array,
                    // raw cURL dump, or bare Cookie header. Scoped to the
                    // host of --domain if provided; otherwise the cookies
                    // have no scope (daemon falls back to current origin).
                    if let Some(curl_idx) = rest.iter().position(|a| *a == "--curl") {
                        let path =
                            rest.get(curl_idx + 1)
                                .ok_or_else(|| {
                                    ParseError::MissingArguments {
                            context: "cookies set --curl".to_string(),
                            usage: "cookies set --curl <file> [--domain <domain>] [--url <url>]",
                        }
                                })?;
                        let raw = std::fs::read_to_string(path).map_err(|e| {
                            ParseError::InvalidValue {
                                message: format!("cookies --curl: cannot read '{}': {}", path, e),
                                usage: "cookies set --curl <file>",
                            }
                        })?;
                        let mut cookies =
                            parse_curl_cookies(&raw).map_err(|e| ParseError::InvalidValue {
                                message: format!("cookies --curl: {}", e),
                                usage: "cookies set --curl <file>",
                            })?;

                        let domain_idx = rest.iter().position(|a| *a == "--domain");
                        let domain = domain_idx.and_then(|i| rest.get(i + 1).copied());
                        let url_idx = rest.iter().position(|a| *a == "--url");
                        let url = url_idx.and_then(|i| rest.get(i + 1).copied());

                        for cookie in cookies.iter_mut() {
                            if let Some(d) = domain {
                                cookie["domain"] = json!(d);
                                cookie["path"] = cookie.get("path").cloned().unwrap_or(json!("/"));
                            }
                            if let Some(u) = url {
                                cookie["url"] = json!(u);
                            }
                        }

                        return Ok(json!({
                            "id": id,
                            "action": "cookies_set",
                            "cookies": cookies,
                        }));
                    }

                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "cookies set".to_string(),
                        usage: "cookies set <name> <value> [--url <url>] [--domain <domain>] [--path <path>] [--httpOnly] [--secure] [--sameSite <Strict|Lax|None>] [--expires <timestamp>]\n  or:  cookies set --curl <file> [--domain <domain>] [--url <url>]",
                    })?;
                    let value = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                        context: "cookies set".to_string(),
                        usage: "cookies set <name> <value> [--url <url>] [--domain <domain>] [--path <path>] [--httpOnly] [--secure] [--sameSite <Strict|Lax|None>] [--expires <timestamp>]\n  or:  cookies set --curl <file> [--domain <domain>] [--url <url>]",
                    })?;

                    let mut cookie = json!({ "name": name, "value": value });

                    // Parse optional flags
                    let mut i = 3;
                    while i < rest.len() {
                        match rest[i] {
                            "--url" => {
                                if let Some(url) = rest.get(i + 1) {
                                    cookie["url"] = json!(url);
                                    i += 2;
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --url".to_string(),
                                        usage: "--url <url>",
                                    });
                                }
                            }
                            "--domain" => {
                                if let Some(domain) = rest.get(i + 1) {
                                    cookie["domain"] = json!(domain);
                                    i += 2;
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --domain".to_string(),
                                        usage: "--domain <domain>",
                                    });
                                }
                            }
                            "--path" => {
                                if let Some(path) = rest.get(i + 1) {
                                    cookie["path"] = json!(path);
                                    i += 2;
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --path".to_string(),
                                        usage: "--path <path>",
                                    });
                                }
                            }
                            "--httpOnly" => {
                                cookie["httpOnly"] = json!(true);
                                i += 1;
                            }
                            "--secure" => {
                                cookie["secure"] = json!(true);
                                i += 1;
                            }
                            "--sameSite" => {
                                if let Some(same_site) = rest.get(i + 1) {
                                    // Validate sameSite value
                                    if *same_site == "Strict"
                                        || *same_site == "Lax"
                                        || *same_site == "None"
                                    {
                                        cookie["sameSite"] = json!(same_site);
                                        i += 2;
                                    } else {
                                        return Err(ParseError::MissingArguments {
                                            context: "cookies set --sameSite".to_string(),
                                            usage: "--sameSite <Strict|Lax|None>",
                                        });
                                    }
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --sameSite".to_string(),
                                        usage: "--sameSite <Strict|Lax|None>",
                                    });
                                }
                            }
                            "--expires" => {
                                if let Some(expires_str) = rest.get(i + 1) {
                                    if let Ok(expires) = expires_str.parse::<i64>() {
                                        cookie["expires"] = json!(expires);
                                        i += 2;
                                    } else {
                                        return Err(ParseError::MissingArguments {
                                            context: "cookies set --expires".to_string(),
                                            usage: "--expires <timestamp>",
                                        });
                                    }
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --expires".to_string(),
                                        usage: "--expires <timestamp>",
                                    });
                                }
                            }
                            other => {
                                return Err(ParseError::InvalidValue {
                                    message: format!("cookies set: unknown argument `{other}`"),
                                    usage: "cookies set <name> <value> [--url <url>] [--domain <d>] [--path <p>] [--httpOnly] [--secure] [--sameSite <Strict|Lax|None>] [--expires <ts>]",
                                })
                            }
                        }
                    }

                    Ok(json!({ "id": id, "action": "cookies_set", "cookies": [cookie] }))
                }
                // `clear` used to ignore everything after it and wipe every
                // cookie in the browser: `cookies clear --domain x` on a real
                // profile signed the user out of every site. It now takes a
                // scope, and clearing everything has to be spelled out.
                "clear" => {
                    let usage = "cookies clear --domain <domain> | --url <url> [--name <cookie>] | --all --yes";
                    let mut cmd = json!({ "id": id, "action": "cookies_clear" });
                    let mut i = 1;
                    while i < rest.len() {
                        match rest[i] {
                            flag @ ("--domain" | "--url" | "--name") => {
                                if cmd.get(&flag[2..]).is_some() {
                                    return Err(ParseError::InvalidValue {
                                        message: format!("cookies clear: {flag} given twice"),
                                        usage,
                                    });
                                }
                                let v = rest.get(i + 1).filter(|v| !v.starts_with("--")).ok_or(
                                    ParseError::InvalidValue {
                                        message: format!("cookies clear {flag} needs a value"),
                                        usage,
                                    },
                                )?;
                                cmd[&flag[2..]] = json!(v);
                                i += 2;
                            }
                            "--all" => {
                                cmd["all"] = json!(true);
                                i += 1;
                            }
                            "--yes" | "-y" => {
                                cmd["yes"] = json!(true);
                                i += 1;
                            }
                            other => {
                                return Err(ParseError::InvalidValue {
                                    message: format!("cookies clear: unknown argument `{other}`"),
                                    usage,
                                })
                            }
                        }
                    }
                    let scoped = cmd.get("domain").is_some() || cmd.get("url").is_some();
                    if cmd.get("domain").is_some() && cmd.get("url").is_some() {
                        return Err(ParseError::InvalidValue {
                            message: "cookies clear: give --domain or --url, not both".to_string(),
                            usage,
                        });
                    }
                    if cmd.get("name").is_some() && !scoped {
                        return Err(ParseError::InvalidValue {
                            message: "cookies clear --name needs --domain or --url (with --all it \
                                      would be ignored and every cookie deleted)"
                                .to_string(),
                            usage,
                        });
                    }
                    if scoped && cmd.get("all").is_some() {
                        return Err(ParseError::InvalidValue {
                            message: "cookies clear: --all cannot be combined with --domain/--url"
                                .to_string(),
                            usage,
                        });
                    }
                    if !scoped && cmd.get("all").is_none() {
                        return Err(ParseError::InvalidValue {
                            message:
                                "cookies clear needs a scope: --domain <domain> or --url <url> \
                                      clears one site; --all --yes clears every cookie in the \
                                      browser (on a real profile that signs you out everywhere)"
                                    .to_string(),
                            usage,
                        });
                    }
                    Ok(cmd)
                }
                // `cookies get [--url <url>]...`; anything else is an error
                // rather than silently returning the current page's cookies.
                "get" | "list" | "--url" => {
                    let args = if *op == "--url" {
                        &rest[..]
                    } else {
                        rest.get(1..).unwrap_or(&[])
                    };
                    let usage = "cookies get [--url <url>]...";
                    let mut urls = Vec::new();
                    let mut i = 0;
                    while i < args.len() {
                        match args[i] {
                            "--url" => {
                                let v = args.get(i + 1).filter(|v| !v.starts_with("--")).ok_or(
                                    ParseError::InvalidValue {
                                        message: "cookies get --url needs a value".to_string(),
                                        usage,
                                    },
                                )?;
                                urls.push(v.to_string());
                                i += 2;
                            }
                            other => {
                                return Err(ParseError::InvalidValue {
                                    message: format!("cookies get: unknown argument `{other}`"),
                                    usage,
                                })
                            }
                        }
                    }
                    let mut cmd = json!({ "id": id, "action": "cookies_get" });
                    if !urls.is_empty() {
                        cmd["urls"] = json!(urls);
                    }
                    Ok(cmd)
                }
                other => Err(ParseError::UnknownSubcommand {
                    subcommand: other.to_string(),
                    valid_options: &["get", "set", "clear", "transfer"],
                }),
            }
        }

        // === Tabs ===
        // `tabs` (plural) is a natural guess for the `tab` subcommand tree —
        // alias it so `tabs` / `tabs list` / `tabs new` all work (issue #8.4).
        "tab" | "tabs" => {
            // A listing flag commits this to the list parser. Even a typo
            // followed by a value must never turn `tab --all` into a switch.
            let list = || tab_list_command(&id, &rest).map(|(cmd, _)| cmd);
            if rest.iter().any(|arg| {
                matches!(
                    arg.split('=').next(),
                    Some("--all" | "--limit" | "--match" | "--host" | "--owner")
                )
            }) {
                return list();
            }
            let subcommand = rest.iter().copied().find(|arg| !arg.starts_with("--"));
            match subcommand {
                Some("list") | None => list(),
                Some("new") => {
                    // Accepted forms:
                    //   tab new [url]
                    //   tab new --label <name> [url]
                    //   tab new [url] --label <name>
                    // `--activate` (alias `--front`) raises the tab before
                    // renderer initialization rather than after it responds.
                    let mut cmd = json!({ "id": id, "action": "tab_new" });
                    let subcommand_index = rest
                        .iter()
                        .position(|arg| *arg == "new")
                        .unwrap_or_default();
                    let mut i = 0;
                    while i < rest.len() {
                        if i == subcommand_index {
                            i += 1;
                            continue;
                        }
                        match rest[i] {
                            "--activate" | "--front" => {
                                cmd["activate"] = json!(true);
                                i += 1;
                            }
                            "--label" => {
                                let name = rest
                                    .get(i + 1)
                                    .filter(|name| !name.starts_with("--"))
                                    .ok_or(ParseError::MissingArguments {
                                    context: "tab new --label".to_string(),
                                    usage: "tab new --label <name> [url] [--activate]",
                                })?;
                                cmd["label"] = json!(name);
                                i += 2;
                            }
                            other if !other.starts_with("--") && cmd.get("url").is_none() => {
                                cmd["url"] = json!(with_scheme(other));
                                i += 1;
                            }
                            other => {
                                return Err(ParseError::UnknownSubcommand {
                                    subcommand: other.to_string(),
                                    valid_options: &["--label", "--activate", "--front", "<url>"],
                                });
                            }
                        }
                    }
                    Ok(cmd)
                }
                Some("duplicate") => {
                    // Accepted forms:
                    //   tab duplicate [ref]
                    //   tab duplicate --label <name> [ref]
                    //   tab duplicate [ref] --label <name>
                    let mut cmd = json!({ "id": id, "action": "tab_duplicate" });
                    let mut i = 1;
                    while i < rest.len() {
                        match rest[i] {
                            "--label" => {
                                let name = rest.get(i + 1).ok_or(ParseError::MissingArguments {
                                    context: "tab duplicate --label".to_string(),
                                    usage: "tab duplicate [ref] --label <name>",
                                })?;
                                cmd["label"] = json!(name);
                                i += 2;
                            }
                            other if !other.starts_with("--") && cmd.get("tabId").is_none() => {
                                cmd["tabId"] = json!(other);
                                i += 1;
                            }
                            other => {
                                return Err(ParseError::UnknownSubcommand {
                                    subcommand: other.to_string(),
                                    valid_options: &["--label", "<ref>"],
                                });
                            }
                        }
                    }
                    Ok(cmd)
                }
                Some("select") | Some("switch") => {
                    let sub = rest
                        .iter()
                        .find(|arg| **arg == "select" || **arg == "switch")
                        .copied()
                        .unwrap_or("select");
                    let subcommand_index =
                        rest.iter().position(|arg| *arg == sub).unwrap_or_default();
                    let tab_ref = rest
                        .iter()
                        .skip(subcommand_index + 1)
                        .find(|arg| !arg.starts_with("--"))
                        .ok_or(ParseError::MissingArguments {
                            context: format!("tab {sub}"),
                            usage: "tab select <ref> [--activate [--force]]",
                        })?;
                    let mut cmd = json!({ "id": id, "action": "tab_switch", "tabId": tab_ref });
                    if rest.iter().any(|a| *a == "--activate" || *a == "--front") {
                        cmd["activate"] = json!(true);
                    }
                    if rest.contains(&"--force") {
                        cmd["forceActivate"] = json!(true);
                    }
                    Ok(cmd)
                }
                Some("adopt") => {
                    let subcommand_index = rest
                        .iter()
                        .position(|arg| *arg == "adopt")
                        .unwrap_or_default();
                    let spec = rest
                        .iter()
                        .skip(subcommand_index + 1)
                        .find(|arg| !arg.starts_with("--"))
                        .ok_or(ParseError::MissingArguments {
                            context: "tab adopt".to_string(),
                            usage: "tab adopt <url-substring|targetId> [--activate [--force]]",
                        })?;
                    let mut cmd = json!({ "id": id, "action": "tab_adopt", "spec": spec });
                    // Activation is opt-in and must precede the liveness probe.
                    if rest.iter().any(|a| *a == "--activate" || *a == "--front") {
                        cmd["activate"] = json!(true);
                    }
                    if rest.contains(&"--force") {
                        cmd["forceActivate"] = json!(true);
                    }
                    Ok(cmd)
                }
                Some("inspect") => {
                    let subcommand_index = rest
                        .iter()
                        .position(|arg| *arg == "inspect")
                        .unwrap_or_default();
                    let tab_ref = rest
                        .iter()
                        .skip(subcommand_index + 1)
                        .find(|arg| !arg.starts_with("--"))
                        .ok_or(ParseError::MissingArguments {
                            context: "tab inspect".to_string(),
                            usage: "tab inspect <ref>",
                        })?;
                    Ok(json!({ "id": id, "action": "tab_inspect", "tabId": tab_ref }))
                }
                Some("close") => {
                    // `tab close [ref] [--force]`: `--force` closes a tab the
                    // session did not create (the user's own), only on the
                    // user's request.
                    let mut cmd = json!({ "id": id, "action": "tab_close" });
                    let close_index = rest.iter().position(|a| *a == "close").unwrap_or(0);
                    if let Some(tab_ref) = rest
                        .iter()
                        .skip(close_index + 1)
                        .find(|a| !a.starts_with("--"))
                    {
                        cmd["tabId"] = json!(tab_ref);
                    }
                    if rest.contains(&"--force") {
                        cmd["force"] = json!(true);
                    }
                    Ok(cmd)
                }
                Some(tab_ref) => {
                    // `tab <ref> --activate` (alias `--front`) switches to the tab
                    // AND raises it to the foreground — for handing a specific tab
                    // to the human (SMS code, captcha) (issue #24-C).
                    let mut cmd = json!({ "id": id, "action": "tab_switch", "tabId": tab_ref });
                    if rest.iter().any(|a| *a == "--activate" || *a == "--front") {
                        cmd["activate"] = json!(true);
                    }
                    if rest.contains(&"--force") {
                        cmd["forceActivate"] = json!(true);
                    }
                    Ok(cmd)
                }
            }
        }

        // === Window ===
        "window" => {
            const VALID: &[&str] = &["new"];
            match rest.first().copied() {
                Some("new") if rest.len() == 1 => Ok(json!({ "id": id, "action": "window_new" })),
                // This existing command creates a blank window. Never discard
                // an explicit URL and report a different operation as success.
                Some("new") => Err(ParseError::InvalidValue {
                    message: "window new only creates about:blank and takes no URL; use `chrome-use tab new <https-url>`".into(),
                    usage: "window new",
                }),
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "window".to_string(),
                    usage: "window <new>",
                }),
            }
        }

        // === Frame ===
        "frame" => {
            if rest.first().copied() == Some("main") {
                Ok(json!({ "id": id, "action": "mainframe" }))
            } else {
                let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                    context: "frame".to_string(),
                    usage: "frame <selector|main>",
                })?;
                Ok(json!({ "id": id, "action": "frame", "selector": sel }))
            }
        }

        // === Dialog ===
        "dialog" => {
            const VALID: &[&str] = &["accept", "dismiss", "status", "cert"];
            match rest.first().copied() {
                Some("accept") => {
                    let mut cmd = json!({ "id": id, "action": "dialog", "response": "accept" });
                    if let Some(prompt_text) = rest.get(1) {
                        cmd["promptText"] = json!(prompt_text);
                    }
                    Ok(cmd)
                }
                Some("dismiss") => {
                    let mut cmd = json!({ "id": id, "action": "dialog", "response": "dismiss" });
                    if let Some(prompt_text) = rest.get(1) {
                        cmd["promptText"] = json!(prompt_text);
                    }
                    Ok(cmd)
                }
                Some("status") => Ok(json!({ "id": id, "action": "dialog", "response": "status" })),
                // Native dialog family (the TLS certificate picker):
                // `dialog cert` lists the rows, `dialog cert select
                // <index|name>` answers it, `dialog cert dismiss` cancels.
                Some("cert") => {
                    const CERT_VALID: &[&str] = &["select", "dismiss"];
                    let mut cmd = json!({ "id": id, "action": "dialog", "response": "cert" });
                    match rest.get(1).copied() {
                        None => Ok(cmd),
                        Some("select") => {
                            if rest.len() > 3 {
                                return Err(ParseError::InvalidValue {
                                    message: format!(
                                        "Unexpected extra argument \"{}\": quote multi-word certificate names",
                                        rest[3]
                                    ),
                                    usage: "dialog cert select <index|name>",
                                });
                            }
                            cmd["response"] = json!("cert-select");
                            cmd["certTarget"] = json!(rest.get(2).copied().ok_or(
                                ParseError::MissingArguments {
                                    context: "dialog cert select".to_string(),
                                    usage: "dialog cert select <index|name>",
                                }
                            )?);
                            Ok(cmd)
                        }
                        Some("dismiss") => {
                            if rest.len() > 2 {
                                return Err(ParseError::InvalidValue {
                                    message: format!("Unexpected argument \"{}\"", rest[2]),
                                    usage: "dialog cert dismiss",
                                });
                            }
                            cmd["response"] = json!("cert-dismiss");
                            Ok(cmd)
                        }
                        Some(other) => Err(ParseError::UnknownSubcommand {
                            subcommand: other.to_string(),
                            valid_options: CERT_VALID,
                        }),
                    }
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "dialog".to_string(),
                    usage: "dialog <accept|dismiss|status|cert> [text]",
                }),
            }
        }

        // === Debug ===
        "trace" => {
            const VALID: &[&str] = &["start", "stop"];
            match rest.first().copied() {
                Some("start") => Ok(json!({ "id": id, "action": "trace_start" })),
                Some("stop") => {
                    let mut cmd = json!({ "id": id, "action": "trace_stop" });
                    if let Some(path) = rest.get(1) {
                        cmd["path"] = json!(path);
                    }
                    Ok(cmd)
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "trace".to_string(),
                    usage: "trace <start|stop> [path]",
                }),
            }
        }

        // === Profiler (CDP Tracing / Chromium profiling) ===
        "profiler" => {
            const VALID: &[&str] = &["start", "stop"];
            match rest.first().copied() {
                Some("start") => {
                    let mut cmd = json!({ "id": id, "action": "profiler_start" });
                    if let Some(idx) = rest.iter().position(|s| *s == "--categories") {
                        if let Some(cats) = rest.get(idx + 1) {
                            let categories: Vec<&str> = cats.split(',').collect();
                            cmd["categories"] = json!(categories);
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "profiler start --categories".to_string(),
                                usage: "--categories <list>",
                            });
                        }
                    }
                    Ok(cmd)
                }
                Some("stop") => {
                    let mut cmd = json!({ "id": id, "action": "profiler_stop" });
                    if let Some(path) = rest.get(1) {
                        cmd["path"] = json!(path);
                    }
                    Ok(cmd)
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "profiler".to_string(),
                    usage: "profiler <start|stop> [options]",
                }),
            }
        }

        // === Recording (browser video recording) ===
        "record" => {
            const VALID: &[&str] = &["start", "stop", "restart"];
            match rest.first().copied() {
                Some("start") => {
                    let (path, url) = record_path_and_url(&rest, "start")?;
                    let mut cmd = json!({ "id": id, "action": "recording_start", "path": path });
                    if let Some(u) = url {
                        // Add https:// prefix if needed (preserve special schemes)
                        let url_str = if u.starts_with("http") || u.contains("://") {
                            u.to_string()
                        } else {
                            format!("https://{}", u)
                        };
                        cmd["url"] = json!(url_str);
                    }
                    Ok(cmd)
                }
                Some("stop") => {
                    let mut cmd = json!({ "id": id, "action": "recording_stop" });
                    // `--expect-path <p>`: stop only the recording writing to
                    // `p`, so a late stop never ends a newer recording.
                    if let Some(i) = rest.iter().position(|a| *a == "--expect-path") {
                        let path = rest
                            .get(i + 1)
                            .ok_or_else(|| ParseError::MissingArguments {
                                context: "record stop --expect-path".to_string(),
                                usage: "record stop [--expect-path <path>]",
                            })?;
                        cmd["expectPath"] = json!(path);
                    }
                    Ok(cmd)
                }
                Some("restart") => {
                    let (path, url) = record_path_and_url(&rest, "restart")?;
                    let mut cmd = json!({ "id": id, "action": "recording_restart", "path": path });
                    if let Some(u) = url {
                        // Add https:// prefix if needed (preserve special schemes)
                        let url_str = if u.starts_with("http") || u.contains("://") {
                            u.to_string()
                        } else {
                            format!("https://{}", u)
                        };
                        cmd["url"] = json!(url_str);
                    }
                    Ok(cmd)
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "record".to_string(),
                    usage: "record <start|stop|restart> [path] [url]",
                }),
            }
        }
        "console" => {
            let clear = rest.contains(&"--clear");
            // `--limit N` tails the last N console entries (#110).
            let limit = rest
                .iter()
                .position(|a| *a == "--limit")
                .and_then(|i| rest.get(i + 1))
                .and_then(|v| v.parse::<usize>().ok());
            let mut cmd = json!({ "id": id, "action": "console", "clear": clear });
            if let Some(n) = limit {
                cmd["limit"] = json!(n);
            }
            // `--level error,warn` keeps only those levels; `--filter <text>`
            // keeps entries whose message contains the text. Both narrow the
            // buffer before `--limit` tails it, so "the last 5 errors" is
            // `--level error --limit 5`, not the errors among the last 5 lines.
            if let Some(levels) = rest
                .iter()
                .position(|a| *a == "--level")
                .and_then(|i| rest.get(i + 1))
            {
                let levels: Vec<String> = levels
                    .split(',')
                    .map(|l| l.trim().to_ascii_lowercase())
                    .filter(|l| !l.is_empty())
                    .collect();
                if levels.is_empty() {
                    return Err(ParseError::MissingArguments {
                        context: "console --level".to_string(),
                        usage: "console --level <log|info|warn|error|debug>[,...]",
                    });
                }
                cmd["levels"] = json!(levels);
            }
            if let Some(filter) = rest
                .iter()
                .position(|a| *a == "--filter")
                .and_then(|i| rest.get(i + 1))
            {
                cmd["filter"] = json!(filter);
            }
            Ok(cmd)
        }
        "errors" => {
            let clear = rest.contains(&"--clear");
            Ok(json!({ "id": id, "action": "errors", "clear": clear }))
        }
        // `extension call <namespace.method> [json-args]`: the generic,
        // allow-listed chrome.* door (ab-connect 0.5.25+). Args are one JSON
        // value: an array is positional, anything else is the single argument.
        "extension_call" => {
            let target = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "extension call".to_string(),
                usage: "extension call <namespace.method> [json-args]   e.g. extension call tabs.query '{\"active\":true}'",
            })?;
            let (namespace, method) = target.split_once('.').ok_or_else(|| ParseError::MissingArguments {
                context: "extension call".to_string(),
                usage: "extension call <namespace.method> [json-args]   (the target must be `namespace.method`)",
            })?;
            if rest.len() > 2 {
                return Err(ParseError::InvalidValue {
                    message: format!(
                        "extension call: unexpected extra argument '{}'; pass every argument inside one JSON value",
                        rest[2]
                    ),
                    usage: "extension call <namespace.method> [json-args]   e.g. extension call tabs.update '[12, {\"active\":true}]'",
                });
            }
            let args: Value = match rest.get(1) {
                None => json!([]),
                Some(raw) => {
                    let v: Value = serde_json::from_str(raw).map_err(|e| ParseError::InvalidValue {
                        message: format!("extension call: json-args must be valid JSON: {e}"),
                        usage: "extension call <namespace.method> [json-args]   e.g. extension call tabs.query '{\"active\":true}'",
                    })?;
                    if v.is_array() {
                        v
                    } else {
                        json!([v])
                    }
                }
            };
            Ok(json!({
                "id": id,
                "action": "extension_call",
                "namespace": namespace,
                "method": method,
                "args": args,
            }))
        }
        "extension_state" => Ok(json!({ "id": id, "action": "extension_state" })),
        "highlight" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "highlight".to_string(),
                usage: "highlight <selector>",
            })?;
            Ok(json!({ "id": id, "action": "highlight", "selector": sel }))
        }

        // === Clipboard ===
        "clipboard" => match rest.first().copied() {
            Some("read") | None => {
                Ok(json!({ "id": id, "action": "clipboard", "operation": "read" }))
            }
            Some("write") => {
                rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                    context: "clipboard write".to_string(),
                    usage: "clipboard write <text>",
                })?;
                let text = rest[1..].join(" ");
                Ok(json!({ "id": id, "action": "clipboard", "operation": "write", "text": text }))
            }
            Some("copy") => Ok(json!({ "id": id, "action": "clipboard", "operation": "copy" })),
            Some("paste") => Ok(json!({ "id": id, "action": "clipboard", "operation": "paste" })),
            Some(sub) => Err(ParseError::UnknownSubcommand {
                subcommand: sub.to_string(),
                valid_options: &["read", "write", "copy", "paste"],
            }),
        },

        // === State ===
        "state" => {
            const VALID: &[&str] = &["save", "load", "list", "clear", "show", "clean", "rename"];
            match rest.first().copied() {
                Some("save") => {
                    let path = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "state save".to_string(),
                        usage: "state save <path>",
                    })?;
                    Ok(json!({ "id": id, "action": "state_save", "path": path }))
                }
                Some("load") => {
                    let path = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "state load".to_string(),
                        usage: "state load <path>",
                    })?;
                    Ok(json!({ "id": id, "action": "state_load", "path": path }))
                }
                Some("list") => Ok(json!({ "id": id, "action": "state_list" })),
                Some("clear") => {
                    let mut session_name: Option<&str> = None;
                    let mut all = false;

                    let mut i = 1;
                    while i < rest.len() {
                        match rest[i] {
                            "--all" | "-a" => {
                                all = true;
                            }
                            arg if !arg.starts_with('-') => {
                                session_name = Some(arg);
                            }
                            _ => {}
                        }
                        i += 1;
                    }

                    if let Some(name) = session_name {
                        if !is_valid_session_name(name) {
                            return Err(ParseError::InvalidSessionName {
                                name: name.to_string(),
                            });
                        }
                    }

                    let mut cmd = json!({ "id": id, "action": "state_clear" });
                    if all {
                        cmd["all"] = json!(true);
                    }
                    if let Some(name) = session_name {
                        cmd["sessionName"] = json!(name);
                    }
                    Ok(cmd)
                }
                Some("show") => {
                    let filename = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "state show".to_string(),
                        usage: "state show <filename>",
                    })?;
                    Ok(json!({ "id": id, "action": "state_show", "path": filename }))
                }
                Some("clean") => {
                    let mut days: Option<i64> = None;

                    let mut i = 1;
                    while i < rest.len() {
                        if rest[i] == "--older-than" {
                            if let Some(d) = rest.get(i + 1) {
                                days = d.parse().ok();
                                i += 1;
                            }
                        }
                        i += 1;
                    }

                    let days = days.ok_or_else(|| ParseError::MissingArguments {
                        context: "state clean".to_string(),
                        usage: "state clean --older-than <days>",
                    })?;

                    Ok(json!({ "id": id, "action": "state_clean", "days": days }))
                }
                Some("rename") => {
                    let old_name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "state rename".to_string(),
                        usage: "state rename <old-name> <new-name>",
                    })?;
                    let new_name = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                        context: "state rename".to_string(),
                        usage: "state rename <old-name> <new-name>",
                    })?;
                    let old_name = old_name.trim_end_matches(".json");
                    let new_name = new_name.trim_end_matches(".json");

                    if !is_valid_session_name(old_name) {
                        return Err(ParseError::InvalidSessionName {
                            name: old_name.to_string(),
                        });
                    }
                    if !is_valid_session_name(new_name) {
                        return Err(ParseError::InvalidSessionName {
                            name: new_name.to_string(),
                        });
                    }

                    Ok(
                        json!({ "id": id, "action": "state_rename", "oldName": old_name, "newName": new_name }),
                    )
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "state".to_string(),
                    usage: "state <save|load|list|clear|show|clean|rename> ...",
                }),
            }
        }

        // === iOS-specific commands ===
        "tap" => {
            // Alias for click (semantic clarity for touch interfaces)
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "tap".to_string(),
                usage: "tap <selector>",
            })?;
            Ok(json!({ "id": id, "action": "tap", "selector": sel }))
        }
        "swipe" => {
            let direction = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "swipe".to_string(),
                usage: "swipe <up|down|left|right> [distance]",
            })?;
            let valid_directions = ["up", "down", "left", "right"];
            if !valid_directions.contains(direction) {
                return Err(ParseError::InvalidValue {
                    message: format!("Invalid swipe direction: {}", direction),
                    usage: "swipe <up|down|left|right> [distance]",
                });
            }
            let mut cmd = json!({ "id": id, "action": "swipe", "direction": direction });
            if let Some(distance) = rest.get(1) {
                if let Ok(d) = distance.parse::<u32>() {
                    cmd.as_object_mut()
                        .unwrap()
                        .insert("distance".to_string(), json!(d));
                }
            }
            Ok(cmd)
        }
        "device" => {
            match rest.first().copied() {
                Some("list") | None => {
                    // List available iOS simulators
                    Ok(json!({ "id": id, "action": "device_list" }))
                }
                Some("off" | "reset" | "none") => {
                    Ok(json!({ "id": id, "action": "device", "device": "off" }))
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: &["list", "off", "reset", "none"],
                }),
            }
        }

        "diff" => parse_diff(&rest, &id),

        // === Batch ===
        "jev" => {
            if rest.first() != Some(&"run") {
                return Err(ParseError::InvalidValue {
                    message:
                        "Usage: chrome-use jev run --goal <text> [--url <url>] [--terminal-shadow]"
                            .to_string(),
                    usage: "jev run --goal <text> [--url <url>] [--terminal-shadow]",
                });
            }
            let mut cmd = json!({ "id": id, "action": "jev" });
            let mut goal: Vec<&str> = Vec::new();
            let mut i = 1;
            while i < rest.len() {
                match rest[i] {
                    flag @ ("--goal" | "--url") => {
                        let value = rest
                            .get(i + 1)
                            .copied()
                            .filter(|v| !v.starts_with("--"))
                            .ok_or_else(|| ParseError::InvalidValue {
                                message: format!("jev run: {flag} needs a value"),
                                usage: "jev run --goal <text> [--url <url>] [--terminal-shadow]",
                            })?;
                        if flag == "--goal" {
                            goal.push(value);
                        } else {
                            cmd["url"] = json!(value);
                        }
                        i += 1;
                    }
                    // Measure-only: ask the model whether this action ends
                    // the goal and record whether a cheap local condition
                    // agreed. Changes no outcome; collects the evidence that
                    // skipping the closing decision would need.
                    "--terminal-shadow" => cmd["terminalShadow"] = json!(true),
                    other => goal.push(other),
                }
                i += 1;
            }
            if goal.is_empty() {
                return Err(ParseError::InvalidValue {
                    message: "jev run needs a goal: --goal <text>".to_string(),
                    usage: "jev run --goal <text> [--url <url>] [--terminal-shadow]",
                });
            }
            cmd["goal"] = json!(goal.join(" "));
            Ok(cmd)
        }

        "batch" => {
            let bail = rest.contains(&"--bail");
            let commands: Vec<&str> = rest.iter().filter(|a| **a != "--bail").copied().collect();
            let mut cmd = json!({ "id": id, "action": "batch", "bail": bail });
            if !commands.is_empty() {
                cmd["commands"] = json!(commands);
            }
            Ok(cmd)
        }

        // === Single-pass scripting: run a JSON op-list in one round-trip ===
        // `chrome-use script prog.json` | `chrome-use script - < prog.json` (stdin)
        // Flags: --timeout <ms> --dry-run --yes/--autoconfirm --arg k=v
        "script" => parse_script(&rest, &id),

        // === Teach by demonstration ===
        // `teach start [--name N]` / `teach stop [--out F] [--format script|adapter]`
        // / `teach status` / `teach cancel` / `teach replay <file> [script flags]`
        "teach" => parse_teach(&rest, &id),

        // === React (requires `open --enable react-devtools`) ===
        "react" => parse_react(&rest, &id),

        // === Core Web Vitals + hydration ===
        "vitals" | "web-vitals" => {
            let mut cmd = json!({ "id": id, "action": "vitals" });
            let json_out = rest.contains(&"--json");
            if json_out {
                cmd["json"] = json!(true);
            }
            if let Some(url) = rest.iter().find(|a| !a.starts_with("--")) {
                cmd["url"] = json!(url);
            }
            Ok(cmd)
        }

        // === Accessibility audit (axe-core) ===
        "a11y" => {
            const A11Y_USAGE: &str = "a11y [url] [--tags <tag1,tag2>] [--selector <css>] [--json]";
            let mut cmd = json!({ "id": id, "action": "a11y" });
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--tags" => {
                        i += 1;
                        let value = rest
                            .get(i)
                            .copied()
                            .filter(|value| {
                                !matches!(*value, "--tags" | "--selector" | "-s" | "--json")
                            })
                            .ok_or(ParseError::MissingArguments {
                                context: "a11y --tags".to_string(),
                                usage: A11Y_USAGE,
                            })?;
                        cmd["tags"] = json!(value);
                    }
                    "--selector" | "-s" => {
                        i += 1;
                        let value = rest
                            .get(i)
                            .copied()
                            .filter(|value| {
                                !matches!(*value, "--tags" | "--selector" | "-s" | "--json")
                            })
                            .ok_or(ParseError::MissingArguments {
                                context: "a11y --selector".to_string(),
                                usage: A11Y_USAGE,
                            })?;
                        cmd["selector"] = json!(value);
                    }
                    "--json" => cmd["json"] = json!(true),
                    other if !other.starts_with('-') => {
                        if cmd.get("url").is_some() {
                            return Err(ParseError::InvalidValue {
                                message: format!("Unexpected argument: {}", other),
                                usage: A11Y_USAGE,
                            });
                        }
                        let lower = other.to_lowercase();
                        let url = if lower.starts_with("http://")
                            || lower.starts_with("https://")
                            || lower.starts_with("about:")
                            || lower.starts_with("data:")
                            || lower.starts_with("file:")
                            || lower.starts_with("chrome-extension://")
                            || lower.starts_with("chrome://")
                        {
                            other.to_string()
                        } else {
                            format!("https://{}", other)
                        };
                        cmd["url"] = json!(url);
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag: {}", other),
                            usage: A11Y_USAGE,
                        });
                    }
                }
                i += 1;
            }
            Ok(cmd)
        }

        // === SPA client-side navigation ===
        "pushstate" => {
            let url = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "pushstate".to_string(),
                usage: "pushstate <url>",
            })?;
            Ok(json!({ "id": id, "action": "pushstate", "url": url }))
        }

        // === Add init script ===
        // The daemon had this action and `removeinitscript` had a CLI form,
        // but adding one was only reachable through `--init-script` at launch.
        "addinitscript" => {
            let usage = "addinitscript <js> | addinitscript --file <path>";
            let script = match rest.first().copied() {
                Some("--file") => {
                    let path = rest.get(1).ok_or(ParseError::InvalidValue {
                        message: "addinitscript --file requires a path".to_string(),
                        usage,
                    })?;
                    std::fs::read_to_string(path).map_err(|e| ParseError::InvalidValue {
                        message: format!("addinitscript --file: cannot read {path}: {e}"),
                        usage,
                    })?
                }
                Some(_) => rest.join(" "),
                None => {
                    return Err(ParseError::MissingArguments {
                        context: "addinitscript".to_string(),
                        usage,
                    })
                }
            };
            Ok(json!({ "id": id, "action": "addinitscript", "script": script }))
        }

        // === Remove init script ===
        "removeinitscript" => {
            let identifier = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "removeinitscript".to_string(),
                usage: "removeinitscript <identifier>",
            })?;
            Ok(json!({ "id": id, "action": "removeinitscript", "identifier": identifier }))
        }

        _ => Err(ParseError::UnknownCommand {
            command: cmd.to_string(),
        }),
    }
}

fn parse_react(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["tree", "inspect", "renders", "suspense"];
    let sub = rest.first().copied().ok_or(ParseError::MissingArguments {
        context: "react".to_string(),
        usage: "react <tree|inspect|renders|suspense>",
    })?;
    let json_out = rest.contains(&"--json");
    let flag = |key: &str| -> Value {
        if json_out {
            json!({ "id": id, "action": key, "json": true })
        } else {
            json!({ "id": id, "action": key })
        }
    };
    match sub {
        "tree" => Ok(flag("react_tree")),
        "inspect" => {
            let id_arg = rest
                .iter()
                .skip(1)
                .find(|a| !a.starts_with("--"))
                .copied()
                .ok_or(ParseError::MissingArguments {
                    context: "react inspect".to_string(),
                    usage: "react inspect <id>",
                })?;
            let numeric: i64 = id_arg.parse().map_err(|_| ParseError::InvalidValue {
                message: format!("react inspect id must be a number, got '{}'", id_arg),
                usage: "react inspect <id>",
            })?;
            let mut cmd = json!({ "id": id, "action": "react_inspect", "fiberId": numeric });
            if json_out {
                cmd["json"] = json!(true);
            }
            Ok(cmd)
        }
        "renders" => {
            let op = rest.get(1).copied().unwrap_or("start");
            match op {
                "start" => Ok(flag("react_renders_start")),
                "stop" => Ok(flag("react_renders_stop")),
                other => Err(ParseError::UnknownSubcommand {
                    subcommand: other.to_string(),
                    valid_options: &["start", "stop"],
                }),
            }
        }
        "suspense" => {
            let only_dynamic = rest.contains(&"--only-dynamic");
            let mut cmd = json!({ "id": id, "action": "react_suspense" });
            if json_out {
                cmd["json"] = json!(true);
            }
            if only_dynamic {
                cmd["onlyDynamic"] = json!(true);
            }
            Ok(cmd)
        }
        other => Err(ParseError::UnknownSubcommand {
            subcommand: other.to_string(),
            valid_options: VALID,
        }),
    }
}

fn parse_diff(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["snapshot", "screenshot", "url"];

    match rest.first().copied() {
        Some("snapshot") => {
            let mut cmd = json!({ "id": id, "action": "diff_snapshot" });
            let obj = cmd.as_object_mut().unwrap();
            let mut i = 1;
            while i < rest.len() {
                match rest[i] {
                    "-b" | "--baseline" => {
                        if let Some(path) = rest.get(i + 1) {
                            obj.insert("baseline".to_string(), json!(path));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff snapshot --baseline".to_string(),
                                usage: "diff snapshot --baseline <file>",
                            });
                        }
                    }
                    "-s" | "--selector" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(s));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff snapshot --selector".to_string(),
                                usage: "diff snapshot --selector <sel>",
                            });
                        }
                    }
                    "-c" | "--compact" => {
                        obj.insert("compact".to_string(), json!(true));
                    }
                    "-d" | "--depth" => {
                        if let Some(d) = rest.get(i + 1) {
                            match d.parse::<u32>() {
                                Ok(n) => {
                                    obj.insert("maxDepth".to_string(), json!(n));
                                    i += 1;
                                }
                                Err(_) => {
                                    return Err(ParseError::InvalidValue {
                                        message: format!(
                                            "Depth must be a non-negative integer, got: {}",
                                            d
                                        ),
                                        usage: "diff snapshot --depth <n>",
                                    });
                                }
                            }
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff snapshot --depth".to_string(),
                                usage: "diff snapshot --depth <n>",
                            });
                        }
                    }
                    other if other.starts_with('-') => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag: {}", other),
                            usage: "diff snapshot [--baseline <file>] [--selector <sel>] [--compact] [--depth <n>]",
                        });
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unexpected argument: {}", other),
                            usage: "diff snapshot [--baseline <file>] [--selector <sel>] [--compact] [--depth <n>]",
                        });
                    }
                }
                i += 1;
            }
            Ok(cmd)
        }
        Some("screenshot") => {
            let mut cmd = json!({ "id": id, "action": "diff_screenshot" });
            let obj = cmd.as_object_mut().unwrap();
            let mut i = 1;
            while i < rest.len() {
                match rest[i] {
                    "-b" | "--baseline" => {
                        if let Some(path) = rest.get(i + 1) {
                            obj.insert("baseline".to_string(), json!(path));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff screenshot --baseline".to_string(),
                                usage: "diff screenshot --baseline <file>",
                            });
                        }
                    }
                    "-o" | "--output" => {
                        if let Some(path) = rest.get(i + 1) {
                            obj.insert("output".to_string(), json!(path));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff screenshot --output".to_string(),
                                usage: "diff screenshot --output <file>",
                            });
                        }
                    }
                    "-t" | "--threshold" => {
                        if let Some(t) = rest.get(i + 1) {
                            match t.parse::<f64>() {
                                Ok(n) if (0.0..=1.0).contains(&n) => {
                                    obj.insert("threshold".to_string(), json!(n));
                                    i += 1;
                                }
                                Ok(n) => {
                                    return Err(ParseError::InvalidValue {
                                        message: format!(
                                            "Threshold must be between 0 and 1, got {}",
                                            n
                                        ),
                                        usage: "diff screenshot --threshold <0-1>",
                                    });
                                }
                                Err(_) => {
                                    return Err(ParseError::InvalidValue {
                                        message: format!("Invalid threshold value: {}", t),
                                        usage: "diff screenshot --threshold <0-1>",
                                    });
                                }
                            }
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff screenshot --threshold".to_string(),
                                usage: "diff screenshot --threshold <0-1>",
                            });
                        }
                    }
                    "-s" | "--selector" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(s));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff screenshot --selector".to_string(),
                                usage: "diff screenshot --selector <sel>",
                            });
                        }
                    }
                    "--full" | "-f" => {
                        obj.insert("fullPage".to_string(), json!(true));
                    }
                    other if other.starts_with('-') => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag: {}", other),
                            usage: "diff screenshot --baseline <file> [--output <file>] [--threshold <0-1>] [--selector <sel>] [--full/-f]",
                        });
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unexpected argument: {}", other),
                            usage: "diff screenshot --baseline <file> [--output <file>] [--threshold <0-1>] [--selector <sel>] [--full/-f]",
                        });
                    }
                }
                i += 1;
            }
            if !obj.contains_key("baseline") {
                return Err(ParseError::MissingArguments {
                    context: "diff screenshot".to_string(),
                    usage: "diff screenshot --baseline <file>",
                });
            }
            Ok(cmd)
        }
        Some("url") => {
            let url1 = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "diff url".to_string(),
                usage: "diff url <url1> <url2>",
            })?;
            let url2 = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "diff url".to_string(),
                usage: "diff url <url1> <url2>",
            })?;
            let mut cmd = json!({
                "id": id,
                "action": "diff_url",
                "url1": url1,
                "url2": url2,
            });
            let obj = cmd.as_object_mut().unwrap();
            let mut i = 3;
            while i < rest.len() {
                match rest[i] {
                    "--screenshot" => {
                        obj.insert("screenshot".to_string(), json!(true));
                    }
                    "--full" | "-f" => {
                        obj.insert("fullPage".to_string(), json!(true));
                    }
                    "--wait-until" => {
                        if let Some(val) = rest.get(i + 1) {
                            obj.insert("waitUntil".to_string(), json!(val));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff url --wait-until".to_string(),
                                usage: "diff url <url1> <url2> --wait-until <load|domcontentloaded|networkidle>",
                            });
                        }
                    }
                    "-s" | "--selector" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(s));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff url --selector".to_string(),
                                usage: "diff url <url1> <url2> --selector <sel>",
                            });
                        }
                    }
                    "-c" | "--compact" => {
                        obj.insert("compact".to_string(), json!(true));
                    }
                    "-d" | "--depth" => {
                        if let Some(d) = rest.get(i + 1) {
                            match d.parse::<u32>() {
                                Ok(n) => {
                                    obj.insert("maxDepth".to_string(), json!(n));
                                    i += 1;
                                }
                                Err(_) => {
                                    return Err(ParseError::InvalidValue {
                                        message: format!(
                                            "Depth must be a non-negative integer, got: {}",
                                            d
                                        ),
                                        usage: "diff url <url1> <url2> --depth <n>",
                                    });
                                }
                            }
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff url --depth".to_string(),
                                usage: "diff url <url1> <url2> --depth <n>",
                            });
                        }
                    }
                    other if other.starts_with('-') => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag: {}", other),
                            usage: "diff url <url1> <url2> [--screenshot] [--full/-f] [--wait-until <strategy>] [--selector <sel>] [--compact] [--depth <n>]",
                        });
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unexpected argument: {}", other),
                            usage: "diff url <url1> <url2> [--screenshot] [--full/-f] [--wait-until <strategy>] [--selector <sel>] [--compact] [--depth <n>]",
                        });
                    }
                }
                i += 1;
            }
            Ok(cmd)
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "diff".to_string(),
            usage: "diff <snapshot|screenshot|url>",
        }),
    }
}

/// `get text` and its modes (`--all-frames`, `--pierce`, `--main`, or a
/// selector), before the flags every mode shares.
fn parse_get_text(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    // `get text --all-frames` aggregates visible text across every
    // frame, including out-of-process iframes invisible to the top
    // document (issue #27). The selector is ignored in this mode.
    let all_frames = rest[1..]
        .iter()
        .any(|a| matches!(*a, "--all-frames" | "--frames" | "-a"));
    if all_frames {
        return Ok(json!({ "id": id, "action": "gettext", "allFrames": true }));
    }
    // `get text --pierce` reads through CLOSED shadow DOM / child docs
    // via the CDP DOM tree — content eval/innerText can't reach, e.g. an
    // extension's injected panel in a closed shadow root (issue #30).
    let pierce = rest[1..]
        .iter()
        .any(|a| matches!(*a, "--pierce" | "--shadow" | "--deep"));
    if pierce {
        return Ok(json!({ "id": id, "action": "gettext", "pierce": true }));
    }
    // `get text --main` returns the main-content region (readability),
    // skipping header/nav/footer/sidebar boilerplate (issue #27).
    let main = rest[1..]
        .iter()
        .any(|a| matches!(*a, "--main" | "--readable" | "-m"));
    if main {
        return Ok(json!({ "id": id, "action": "gettext", "main": true }));
    }
    // `get text` with no selector reads the WHOLE PAGE and now defaults
    // to cross-frame aggregation, so an agent gets a page's iframed
    // content (listing descriptions etc.) without having to know about
    // `--all-frames` (#27). On a single-frame page this is identical to
    // the old body read; multi-frame pages get the child frames too —
    // a strict superset. An explicit selector stays element-scoped.
    match rest.iter().skip(1).find(|a| !a.starts_with("--")).copied() {
        Some(sel) => Ok(json!({ "id": id, "action": "gettext", "selector": sel })),
        None => Ok(json!({ "id": id, "action": "gettext", "allFrames": true })),
    }
}

fn parse_get(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &[
        "text", "html", "value", "attr", "url", "title", "count", "box", "styles", "cdp-url",
    ];

    match rest.first().copied() {
        Some("text") => {
            // Text a person can't see is left out unless `--include-hidden` (#781).
            let mut cmd = parse_get_text(rest, id)?;
            if rest[1..].contains(&"--include-hidden") {
                cmd["includeHidden"] = json!(true);
            }
            Ok(cmd)
        }
        Some("html") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get html".to_string(),
                usage: "get html <selector>",
            })?;
            Ok(json!({ "id": id, "action": "innerhtml", "selector": sel }))
        }
        Some("value") => {
            let (editor_args, allow_clipboard) = editor_clipboard_args(&rest[1..], 1)?;
            let sel = editor_args
                .first()
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "get value".to_string(),
                    usage: "get value <selector>",
                })?;
            let reveal = editor_args.contains(&"--reveal-values");
            let mut cmd = json!({ "id": id, "action": "inputvalue", "selector": sel, "revealValues": reveal });
            if allow_clipboard {
                cmd["allowClipboardFallback"] = json!(true);
            }
            Ok(cmd)
        }
        Some("attr") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get attr".to_string(),
                usage: "get attr <selector> <attribute>",
            })?;
            let attr = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "get attr".to_string(),
                usage: "get attr <selector> <attribute>",
            })?;
            Ok(json!({ "id": id, "action": "getattribute", "selector": sel, "attribute": attr }))
        }
        Some("url") => Ok(json!({ "id": id, "action": "url" })),
        Some("cdp-url") => Ok(json!({ "id": id, "action": "cdp_url" })),
        Some("title") => Ok(json!({ "id": id, "action": "title" })),
        Some("count") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get count".to_string(),
                usage: "get count <selector>",
            })?;
            Ok(json!({ "id": id, "action": "count", "selector": sel }))
        }
        Some("box") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get box".to_string(),
                usage: "get box <selector>",
            })?;
            Ok(json!({ "id": id, "action": "boundingbox", "selector": sel }))
        }
        Some("styles") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get styles".to_string(),
                usage: "get styles <selector>",
            })?;
            Ok(json!({ "id": id, "action": "styles", "selector": sel }))
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "get".to_string(),
            usage: "get <text|html|value|attr|url|title|count|box|styles|cdp-url> [args...]",
        }),
    }
}

fn parse_is(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["visible", "enabled", "checked"];

    match rest.first().copied() {
        Some("visible") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "is visible".to_string(),
                usage: "is visible <selector>",
            })?;
            Ok(json!({ "id": id, "action": "isvisible", "selector": sel }))
        }
        Some("enabled") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "is enabled".to_string(),
                usage: "is enabled <selector>",
            })?;
            Ok(json!({ "id": id, "action": "isenabled", "selector": sel }))
        }
        Some("checked") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "is checked".to_string(),
                usage: "is checked <selector>",
            })?;
            Ok(json!({ "id": id, "action": "ischecked", "selector": sel }))
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "is".to_string(),
            usage: "is <visible|enabled|checked> <selector>",
        }),
    }
}

/// `form fill --map <json>` — fill a whole form from a {label|selector: value}
/// map in one call, then optionally submit, returning per-field status + any
/// inline validation errors. Values: string → text/select/radio, bool → checkbox.
fn parse_form(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    let usage =
        "form fill --map <json> [--submit <selector|text>]  (also --map-file <path> / --stdin)";
    if rest.first().copied() != Some("fill") {
        return Err(ParseError::UnknownSubcommand {
            subcommand: rest.first().copied().unwrap_or("").to_string(),
            valid_options: &["fill"],
        });
    }
    let rest = &rest[1..];
    let mut submit: Option<String> = None;
    let mut map_str: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--map" => {
                map_str = rest.get(i + 1).map(|s| s.to_string());
                i += 1;
            }
            "--map-file" => {
                let p = rest.get(i + 1).ok_or(ParseError::MissingArguments {
                    context: "form fill --map-file".to_string(),
                    usage,
                })?;
                map_str =
                    Some(
                        std::fs::read_to_string(p).map_err(|e| ParseError::InvalidValue {
                            message: format!("form fill --map-file: cannot read {p}: {e}"),
                            usage,
                        })?,
                    );
                i += 1;
            }
            "--stdin" => {
                use std::io::BufRead;
                let s = std::io::stdin();
                map_str = Some(
                    s.lock()
                        .lines()
                        .map(|l| l.unwrap_or_default())
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            "--submit" => {
                submit = rest.get(i + 1).map(|s| s.to_string());
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    let map_str = map_str.ok_or(ParseError::MissingArguments {
        context: "form fill".to_string(),
        usage,
    })?;
    let map: Value =
        serde_json::from_str(map_str.trim()).map_err(|e| ParseError::InvalidValue {
            message: format!("form fill --map is not valid JSON: {e}"),
            usage,
        })?;
    if !map.is_object() || map.as_object().map(|m| m.is_empty()).unwrap_or(true) {
        return Err(ParseError::InvalidValue {
            message: "form fill --map must be a non-empty JSON object".to_string(),
            usage,
        });
    }
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(id));
    obj.insert("action".into(), json!("form_fill"));
    obj.insert("map".into(), map);
    if let Some(s) = submit {
        obj.insert("submit".into(), json!(s));
    }
    Ok(Value::Object(obj))
}

/// `extract --schema <json>` — declarative structured scrape → JSON. Schema:
/// `{ "rows"?: "<css>", "fields": { "k": "<css>" | {"sel","get","all"} } }`.
/// `get` = text (default) | @attr | html | value. Compiled to one eval (see
/// handle_extract). `--frame` is leading-only, mirroring `eval`.
/// Accept the canonical `{rows?, fields}` extract schema, or an array-shaped
/// one like `{"items":[{"title":"…","url":"…"}]}` — the array element's object
/// is the field map, the outer key is just a human label, and `rows` is
/// auto-detected at extraction time (#96). Returns the canonical form.
/// `record start|restart [--gif] <path> [url]`. A `.gif` path records an
/// animated GIF (#781); `--gif` says so explicitly, defaults the path to
/// `recording.gif`, and refuses a path with another extension rather than
/// writing a GIF under a video's name.
fn record_path_and_url<'a>(
    rest: &[&'a str],
    sub: &str,
) -> Result<(String, Option<&'a str>), ParseError> {
    let usage: &'static str = if sub == "start" {
        "record start [--gif] <output.webm|output.gif> [url]"
    } else {
        "record restart [--gif] <output.webm|output.gif> [url]"
    };
    let gif = rest.iter().skip(1).any(|a| *a == "--gif");
    let mut positional = rest.iter().skip(1).copied().filter(|a| *a != "--gif");
    let path = match positional.next() {
        Some(path) => path.to_string(),
        None if gif => "recording.gif".to_string(),
        None => {
            return Err(ParseError::MissingArguments {
                context: format!("record {sub}"),
                usage,
            })
        }
    };
    if gif && !crate::native::recording::is_gif_path(&path) {
        return Err(ParseError::InvalidValue {
            message: format!("record {sub} --gif: the output path must end in .gif, got {path}"),
            usage,
        });
    }
    Ok((path, positional.next()))
}

fn normalize_extract_schema(schema: Value) -> Result<Value, String> {
    if schema.get("fields").map(|f| f.is_object()).unwrap_or(false) {
        return Ok(schema);
    }
    if let Value::Object(map) = &schema {
        for v in map.values() {
            if let Value::Array(arr) = v {
                if let Some(Value::Object(fields)) = arr.first() {
                    if !fields.is_empty() {
                        return Ok(json!({ "fields": Value::Object(fields.clone()) }));
                    }
                }
            }
        }
    }
    Err(
        "extract schema needs a \"fields\" object, or an array-shaped schema like \
         {\"items\":[{\"title\":\"…\",\"url\":\"…\"}]}"
            .to_string(),
    )
}

fn parse_extract(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    let usage = "extract --schema <json> | --schema-file <path> | --stdin  [--frame <f>]";
    // Leading-only --frame (copy eval's pattern so it never eats a schema token).
    let mut frame: Option<String> = None;
    let rest: Vec<&str> = if rest.first() == Some(&"--frame") {
        let v = rest.get(1).copied().ok_or(ParseError::InvalidValue {
            message: "extract --frame requires a value".to_string(),
            usage,
        })?;
        frame = Some(v.to_string());
        rest[2..].to_vec()
    } else {
        rest.to_vec()
    };

    let schema_str = match rest.first().copied() {
        Some("--schema") => {
            rest.get(1)
                .map(|s| s.to_string())
                .ok_or(ParseError::MissingArguments {
                    context: "extract --schema".to_string(),
                    usage,
                })?
        }
        Some("--schema-file") => {
            let path = rest.get(1).ok_or(ParseError::MissingArguments {
                context: "extract --schema-file".to_string(),
                usage,
            })?;
            std::fs::read_to_string(path).map_err(|e| ParseError::InvalidValue {
                message: format!("extract --schema-file: cannot read {path}: {e}"),
                usage,
            })?
        }
        Some("--stdin") => {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            stdin
                .lock()
                .lines()
                .map(|l| l.unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => {
            return Err(ParseError::MissingArguments {
                context: "extract".to_string(),
                usage,
            })
        }
    };

    let schema: Value =
        serde_json::from_str(schema_str.trim()).map_err(|e| ParseError::InvalidValue {
            message: format!("extract schema is not valid JSON: {e}"),
            usage,
        })?;
    let schema = normalize_extract_schema(schema)
        .map_err(|message| ParseError::InvalidValue { message, usage })?;

    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(id));
    obj.insert("action".into(), json!("extract"));
    obj.insert("schema".into(), schema);
    if let Some(f) = frame {
        obj.insert("frame".into(), json!(f));
    }
    Ok(Value::Object(obj))
}

/// `expect <condition>` — pass/fail assertion verb. Subject-first for element
/// state (`expect <sel> visible`), keyword-first for the rest (count/text/value/
/// attr/url/request/no-errors). Waits up to --timeout by default. See the help
/// text in output.rs for the full grammar.
fn parse_expect(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    // Split out boolean/value flags first; the positional grammar is parsed from
    // what's left, so flags may appear anywhere after the subject.
    let mut pos: Vec<&str> = Vec::new();
    let mut timeout: Option<u64> = None;
    let mut no_wait = false;
    let mut regex = false;
    let mut not = false;
    let mut method: Option<String> = None;
    let mut status: Option<String> = None;
    let mut rtype: Option<String> = None;
    let mut req_count: Option<u64> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--no-wait" => no_wait = true,
            "--regex" => regex = true,
            "--not" => not = true,
            "--timeout" => {
                timeout = rest.get(i + 1).and_then(|v| v.parse().ok());
                i += 1;
            }
            "--method" => {
                method = rest.get(i + 1).map(|s| s.to_string());
                i += 1;
            }
            "--status" => {
                status = rest.get(i + 1).map(|s| s.to_string());
                i += 1;
            }
            "--type" => {
                rtype = rest.get(i + 1).map(|s| s.to_string());
                i += 1;
            }
            "--count" => {
                req_count = rest.get(i + 1).and_then(|v| v.parse().ok());
                i += 1;
            }
            other => pos.push(other),
        }
        i += 1;
    }

    let usage = "expect <sel> <visible|hidden|gone|present>  |  expect count <sel> <op> <n>  |  expect text|value <sel> <equals|contains|matches> <str>  |  expect attr <sel> <name> <pred> <str>  |  expect url <pred> <str>  |  expect request <url-substr> [--method M --status S]  |  expect no-errors";
    let miss = |ctx: &str| ParseError::MissingArguments {
        context: ctx.to_string(),
        usage,
    };
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(id));
    obj.insert("action".into(), json!("expect"));
    if let Some(t) = timeout {
        obj.insert("timeout".into(), json!(t));
    }
    obj.insert("noWait".into(), json!(no_wait));
    obj.insert("not".into(), json!(not));

    let first = *pos.first().ok_or_else(|| miss("expect"))?;
    match first {
        "count" => {
            let sel = pos.get(1).ok_or_else(|| miss("expect count"))?;
            if sel.starts_with('@') {
                return Err(ParseError::InvalidValue {
                    message: "expect count takes a CSS selector, not an @ref".to_string(),
                    usage,
                });
            }
            let op_raw = *pos
                .get(2)
                .ok_or_else(|| miss("expect count <sel> <op> <n>"))?;
            let op = canon_count_op(op_raw).ok_or_else(|| ParseError::InvalidValue {
                message: format!("bad count op '{op_raw}' (use ==,!=,>,<,>=,<= or eq/ne/gt/lt/ge/le; quote > and <)"),
                usage,
            })?;
            let n: u64 = pos.get(3).and_then(|v| v.parse().ok()).ok_or_else(|| {
                ParseError::InvalidValue {
                    message: "expect count needs a numeric <n>".to_string(),
                    usage,
                }
            })?;
            obj.insert("kind".into(), json!("count"));
            obj.insert("selector".into(), json!(sel));
            obj.insert("op".into(), json!(op));
            obj.insert("value".into(), json!(n));
        }
        "text" | "value" => {
            let sel = pos.get(1).ok_or_else(|| miss("expect text/value"))?;
            let pred = *pos
                .get(2)
                .ok_or_else(|| miss("expect text <sel> <equals|contains|matches> <str>"))?;
            canon_predicate(pred).ok_or_else(|| ParseError::InvalidValue {
                message: format!("bad predicate '{pred}' (use equals|contains|matches)"),
                usage,
            })?;
            let expected = pos.get(3..).map(|s| s.join(" ")).unwrap_or_default();
            if pos.len() < 4 {
                return Err(miss("expect text <sel> <pred> <str>"));
            }
            obj.insert("kind".into(), json!(first));
            obj.insert("selector".into(), json!(sel));
            obj.insert("predicate".into(), json!(pred));
            obj.insert("expected".into(), json!(expected));
            obj.insert("regex".into(), json!(regex || pred == "matches"));
        }
        "attr" => {
            let sel = pos.get(1).ok_or_else(|| miss("expect attr"))?;
            let name = pos
                .get(2)
                .ok_or_else(|| miss("expect attr <sel> <name> <pred> <str>"))?;
            let pred = *pos
                .get(3)
                .ok_or_else(|| miss("expect attr <sel> <name> <pred> <str>"))?;
            canon_predicate(pred).ok_or_else(|| ParseError::InvalidValue {
                message: format!("bad predicate '{pred}' (use equals|contains|matches)"),
                usage,
            })?;
            if pos.len() < 5 {
                return Err(miss("expect attr <sel> <name> <pred> <str>"));
            }
            let expected = pos[4..].join(" ");
            obj.insert("kind".into(), json!("attr"));
            obj.insert("selector".into(), json!(sel));
            obj.insert("attr".into(), json!(name));
            obj.insert("predicate".into(), json!(pred));
            obj.insert("expected".into(), json!(expected));
            obj.insert("regex".into(), json!(regex || pred == "matches"));
        }
        "url" => {
            let pred = *pos
                .get(1)
                .ok_or_else(|| miss("expect url <equals|contains|matches> <str>"))?;
            canon_predicate(pred).ok_or_else(|| ParseError::InvalidValue {
                message: format!("bad predicate '{pred}' (use equals|contains|matches)"),
                usage,
            })?;
            let expected = pos.get(2..).map(|s| s.join(" ")).unwrap_or_default();
            if pos.len() < 3 {
                return Err(miss("expect url <pred> <str>"));
            }
            obj.insert("kind".into(), json!("url"));
            obj.insert("predicate".into(), json!(pred));
            obj.insert("expected".into(), json!(expected));
            obj.insert("regex".into(), json!(regex));
        }
        "request" => {
            let filter = pos
                .get(1)
                .ok_or_else(|| miss("expect request <url-substr>"))?;
            obj.insert("kind".into(), json!("request"));
            obj.insert("filter".into(), json!(filter));
            if let Some(m) = method {
                obj.insert("method".into(), json!(m));
            }
            if let Some(s) = status {
                obj.insert("status".into(), json!(s));
            }
            if let Some(t) = rtype {
                obj.insert("type".into(), json!(t));
            }
            if let Some(c) = req_count {
                obj.insert("count".into(), json!(c));
            }
        }
        "no-errors" => {
            obj.insert("kind".into(), json!("errors"));
            obj.insert("max".into(), json!(0));
        }
        // Subject-first element-state assertion: `expect <sel> <state>`.
        sel => {
            let state_raw = *pos
                .get(1)
                .ok_or_else(|| miss("expect <sel> <visible|hidden|gone|present>"))?;
            let state = canon_element_state(state_raw).ok_or_else(|| ParseError::InvalidValue {
                message: format!("unknown state '{state_raw}' (use visible|hidden|gone|present|attached|detached)"),
                usage,
            })?;
            obj.insert("kind".into(), json!("element"));
            obj.insert("selector".into(), json!(sel));
            obj.insert("state".into(), json!(state));
        }
    }
    Ok(Value::Object(obj))
}

/// Map a count operator token (symbolic or word) to canonical eq/ne/gt/lt/ge/le.
fn canon_count_op(op: &str) -> Option<&'static str> {
    match op {
        "==" | "eq" => Some("eq"),
        "!=" | "ne" => Some("ne"),
        ">" | "gt" => Some("gt"),
        "<" | "lt" => Some("lt"),
        ">=" | "ge" => Some("ge"),
        "<=" | "le" => Some("le"),
        _ => None,
    }
}

fn canon_predicate(p: &str) -> Option<&'static str> {
    match p {
        "equals" => Some("equals"),
        "contains" => Some("contains"),
        "matches" => Some("matches"),
        _ => None,
    }
}

/// Canonicalize an `expect` element state to what the wait helpers understand:
/// `gone`→`detached`, `present`→`attached`; visible/hidden/attached/detached
/// pass through. (Review fix: the helpers don't understand gone/present.)
fn canon_element_state(s: &str) -> Option<&'static str> {
    match s {
        "visible" => Some("visible"),
        "hidden" => Some("hidden"),
        "gone" | "detached" => Some("detached"),
        "present" | "attached" => Some("attached"),
        _ => None,
    }
}

fn parse_read(rest: &[&str], id: &str, flags: &Flags) -> Result<Value, ParseError> {
    const READ_USAGE: &str =
        "read [url] [--raw] [--require-md] [--llms <index|full>] [--outline] [--filter <text>] [--timeout <ms>] [--links] [--max-links <n>] [--include-hidden]";
    let mut cmd = json!({
        "id": id,
        "action": "read",
        "timeout": crate::read::default_timeout_ms(),
    });
    let mut url: Option<&str> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--raw" => {
                cmd["raw"] = json!(true);
            }
            "--require-md" => {
                cmd["requireMd"] = json!(true);
            }
            "--llms" => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "read --llms".to_string(),
                        usage: READ_USAGE,
                    })?;
                crate::read::parse_llms_mode(value).map_err(|message| {
                    ParseError::InvalidValue {
                        message,
                        usage: READ_USAGE,
                    }
                })?;
                cmd["llms"] = json!(value);
                i += 1;
            }
            "--outline" => {
                cmd["outline"] = json!(true);
            }
            // Keep text a person can't see on the active tab (#781).
            "--include-hidden" => {
                cmd["includeHidden"] = json!(true);
            }
            // #503: the page's links as absolute URLs, bounded.
            "--links" => {
                if cmd.get("links").is_none() {
                    cmd["links"] = json!(crate::read::DEFAULT_MAX_LINKS);
                }
            }
            "--max-links" => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "read --max-links".to_string(),
                        usage: READ_USAGE,
                    })?;
                let n = crate::read::parse_max_links(value).map_err(|message| {
                    ParseError::InvalidValue {
                        message,
                        usage: READ_USAGE,
                    }
                })?;
                cmd["links"] = json!(n);
                i += 1;
            }
            "--filter" => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "read --filter".to_string(),
                        usage: READ_USAGE,
                    })?;
                cmd["filter"] = json!(value);
                i += 1;
            }
            "--timeout" => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "read --timeout".to_string(),
                        usage: READ_USAGE,
                    })?;
                let timeout = crate::read::parse_timeout_ms(value).map_err(|message| {
                    ParseError::InvalidValue {
                        message,
                        usage: READ_USAGE,
                    }
                })?;
                cmd["timeout"] = json!(timeout);
                i += 1;
            }
            "--json" => {
                cmd["json"] = json!(true);
            }
            arg if arg.starts_with("--") => {
                return Err(ParseError::UnknownSubcommand {
                    subcommand: arg.to_string(),
                    valid_options: &[
                        "--raw",
                        "--require-md",
                        "--llms",
                        "--outline",
                        "--filter",
                        "--timeout",
                        "--links",
                        "--max-links",
                        "--include-hidden",
                        "--json",
                    ],
                });
            }
            arg => {
                if url.is_some() {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unexpected read argument: {}", arg),
                        usage: READ_USAGE,
                    });
                }
                url = Some(arg);
            }
        }
        i += 1;
    }
    if cmd.get("llms").is_some()
        && cmd
            .get("outline")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return Err(ParseError::InvalidValue {
            message: "read --llms and --outline cannot be used together".to_string(),
            usage: READ_USAGE,
        });
    }
    if cmd.get("links").is_some()
        && (cmd.get("llms").is_some() || cmd.get("raw").and_then(|v| v.as_bool()).unwrap_or(false))
    {
        return Err(ParseError::InvalidValue {
            message: "read --links lists the links of an HTML page; it cannot be combined with \
                      --llms or --raw"
                .to_string(),
            usage: READ_USAGE,
        });
    }
    if let Some(url) = url {
        cmd["url"] = json!(url);
    }
    if let Some(ref headers_json) = flags.headers {
        let headers = serde_json::from_str::<serde_json::Value>(headers_json).map_err(|_| {
            ParseError::InvalidValue {
                message: format!("Invalid JSON for --headers: {}", headers_json),
                usage: READ_USAGE,
            }
        })?;
        if !headers.is_object() {
            return Err(ParseError::InvalidValue {
                message: format!("Invalid JSON object for --headers: {}", headers_json),
                usage: READ_USAGE,
            });
        }
        cmd["headers"] = headers;
    }
    if let Some(ref allowed_domains) = flags.allowed_domains {
        cmd["allowedDomains"] = json!(allowed_domains);
    }
    Ok(cmd)
}

/// Semantic queries are unique before any action; scoped queries keep their
/// boundary in the command rather than relying on a transient snapshot.
fn parse_find(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    let Some(strategy) = rest.first().copied() else {
        return parse_find_legacy(rest, id);
    };
    if ![
        "role",
        "text",
        "label",
        "placeholder",
        "alt",
        "title",
        "testid",
    ]
    .contains(&strategy)
    {
        return parse_find_legacy(rest, id);
    }
    let usage = "find <role|text|label|placeholder|alt|title|testid> <value> [action] [text] [--name <name>] [--exact] [--within <CSS|@ref>]";
    let invalid = |message: &str| ParseError::InvalidValue {
        message: message.to_string(),
        usage,
    };
    let value = rest.get(1).ok_or(ParseError::MissingArguments {
        context: "find".into(),
        usage,
    })?;
    let mut within = None;
    let mut name = None;
    let mut exact = false;
    let mut positionals = Vec::new();
    let mut i = 2;
    while i < rest.len() {
        match rest[i] {
            "--" => {
                positionals.extend_from_slice(&rest[i + 1..]);
                break;
            }
            "--within" | "--name" => {
                let opt = rest[i];
                let v = rest
                    .get(i + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| invalid("find option needs a nonempty value"))?;
                if opt == "--within" {
                    if within.replace(*v).is_some() {
                        return Err(invalid("find --within given twice"));
                    }
                } else {
                    if strategy != "role" {
                        return Err(invalid("find --name applies only to role"));
                    }
                    if name.replace(*v).is_some() {
                        return Err(invalid("find --name given twice"));
                    }
                }
                i += 2;
            }
            "--exact" => {
                exact = true;
                if let Some(v) = rest.get(i + 1).filter(|v| matches!(**v, "true" | "false")) {
                    exact = *v == "true";
                    i += 1;
                }
                i += 1;
            }
            opt if opt.starts_with('-') => {
                return Err(invalid(
                    "unknown find option; use --within, --name, --exact, or -- before literal text",
                ))
            }
            arg => {
                positionals.push(arg);
                i += 1;
            }
        }
    }
    let action = positionals.first().copied().unwrap_or("locate");
    if ![
        "locate", "click", "fill", "type", "focus", "check", "uncheck", "hover", "text",
    ]
    .contains(&action)
    {
        return Err(invalid("unsupported find action"));
    }
    let text = positionals.get(1..).unwrap_or_default();
    if matches!(action, "fill" | "type") && text.is_empty() {
        return Err(invalid("find fill/type needs text"));
    }
    if !matches!(action, "fill" | "type") && !text.is_empty() {
        return Err(invalid("unexpected find positional arguments"));
    }
    let daemon_action = match strategy {
        "role" => "getbyrole",
        "text" => "getbytext",
        "label" => "getbylabel",
        "placeholder" => "getbyplaceholder",
        "alt" => "getbyalttext",
        "title" => "getbytitle",
        _ => "getbytestid",
    };
    let parameter = match strategy {
        "alt" | "title" => "text",
        "testid" => "testId",
        other => other,
    };
    let mut cmd = json!({ "id": id, "action": daemon_action, "subaction": action, "exact": exact });
    cmd[parameter] = json!(value);
    if let Some(scope) = within {
        cmd["within"] = json!(scope);
    }
    if let Some(n) = name {
        cmd["name"] = json!(n);
    }
    if !text.is_empty() {
        cmd["value"] = json!(text.join(" "));
    }
    Ok(cmd)
}

fn parse_find_legacy(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    let locator = rest.first().ok_or_else(|| ParseError::MissingArguments {
        context: "find".to_string(),
        usage: "find <locator> <value> [action] [text]",
    })?;

    match *locator {
        "query" => {
            if rest.get(1).is_none() {
                return Err(ParseError::MissingArguments {
                    context: "find query".to_string(),
                    usage: "find query <natural-language description>",
                });
            }
            let query = rest[1..].join(" ");
            Ok(json!({ "id": id, "action": "findfuzzy", "query": query }))
        }
        "role" | "text" | "label" | "placeholder" | "alt" | "title" | "testid" | "first"
        | "last" => {
            let value = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: format!("find {}", locator),
                usage: match *locator {
                    "role" => "find role <role> [action] [--name <name>] [--exact]",
                    "text" => "find text <text> [action] [--exact]",
                    "label" => "find label <label> [action] [text] [--exact]",
                    "placeholder" => "find placeholder <text> [action] [text] [--exact]",
                    "alt" => "find alt <text> [action] [--exact]",
                    "title" => "find title <text> [action] [--exact]",
                    "testid" => "find testid <id> [action] [text]",
                    "first" => "find first <selector> [action] [text]",
                    "last" => "find last <selector> [action] [text]",
                    _ => "find <locator> <value> [action] [text]",
                },
            })?;
            // No action verb means locate only: report what matched, act on
            // nothing. It used to mean click, and "find it" silently became
            // "click whatever matched first" (#354). A flag in the verb slot
            // (`find role button --name Submit`) is the same bare locate.
            let raw_subaction = rest.get(2).copied().filter(|s| !s.starts_with("--"));
            let subaction = raw_subaction.unwrap_or("locate");
            let mut name: Option<&str> = None;
            let mut exact = false;
            let mut fill_parts: Vec<&str> = Vec::new();

            let first_opt = if raw_subaction.is_some() { 3 } else { 2 };
            if rest.len() > first_opt {
                let mut i = first_opt;
                while i < rest.len() {
                    match rest[i] {
                        "--exact" => {
                            exact = true;
                            i += 1;
                        }
                        "--name" => {
                            let n =
                                rest.get(i + 1)
                                    .ok_or_else(|| ParseError::MissingArguments {
                                        context: format!("find {}", locator),
                                        usage:
                                            "find role <role> [action] [--name <name>] [--exact]",
                                    })?;
                            name = Some(*n);
                            i += 2;
                        }
                        token => {
                            fill_parts.push(token);
                            i += 1;
                        }
                    }
                }
            }

            let fill_value = if fill_parts.is_empty() {
                None
            } else {
                Some(fill_parts.join(" "))
            };

            match *locator {
                "role" => {
                    let mut cmd = json!({ "id": id, "action": "getbyrole", "role": value, "subaction": subaction, "name": name, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "text" => Ok(
                    json!({ "id": id, "action": "getbytext", "text": value, "subaction": subaction, "exact": exact }),
                ),
                "label" => {
                    let mut cmd = json!({ "id": id, "action": "getbylabel", "label": value, "subaction": subaction, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "placeholder" => {
                    let mut cmd = json!({ "id": id, "action": "getbyplaceholder", "placeholder": value, "subaction": subaction, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "alt" => Ok(
                    json!({ "id": id, "action": "getbyalttext", "text": value, "subaction": subaction, "exact": exact }),
                ),
                "title" => Ok(
                    json!({ "id": id, "action": "getbytitle", "text": value, "subaction": subaction, "exact": exact }),
                ),
                "testid" => {
                    let mut cmd = json!({ "id": id, "action": "getbytestid", "testId": value, "subaction": subaction });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "first" => {
                    let mut cmd = json!({ "id": id, "action": "nth", "selector": value, "index": 0, "subaction": subaction });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "last" => {
                    let mut cmd = json!({ "id": id, "action": "nth", "selector": value, "index": -1, "subaction": subaction });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                _ => unreachable!(),
            }
        }
        "nth" => {
            let idx_str = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "find nth".to_string(),
                usage: "find nth <index> <selector> [action] [text]",
            })?;
            let idx = idx_str
                .parse::<i32>()
                .map_err(|_| ParseError::MissingArguments {
                    context: "find nth".to_string(),
                    usage: "find nth <index> <selector> [action] [text]",
                })?;
            let sel = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "find nth".to_string(),
                usage: "find nth <index> <selector> [action] [text]",
            })?;
            let sub = rest.get(3).unwrap_or(&"locate");
            let fv = if rest.len() > 4 {
                Some(rest[4..].join(" "))
            } else {
                None
            };
            let mut cmd = json!({ "id": id, "action": "nth", "selector": sel, "index": idx, "subaction": sub });
            if let Some(v) = fv {
                cmd["value"] = json!(v);
            }
            Ok(cmd)
        }
        _ => Ok(json!({
            "id": id,
            "action": "findfuzzy",
            "query": rest.join(" "),
        })),
    }
}

/// Parse a coordinate pair from `["449","320"]`, `["449,320"]`, or `["449, 320"]`.
/// Returns None if the args aren't a clean numeric pair (so callers fall back to
/// treating the argument as a selector). Used by first-class coordinate `click`.
fn parse_coords(args: &[&str]) -> Option<(f64, f64)> {
    let (a, b) = match args {
        [one] => one.split_once(',')?,
        [a, b] => (*a, *b),
        _ => return None,
    };
    // `x=50 y=50` (or `x=50,y=50`) is read as the same pair.
    let a = a.trim();
    let b = b.trim();
    let (a, b) = match (a.strip_prefix("x="), b.strip_prefix("y=")) {
        (Some(x), Some(y)) => (x, y),
        (None, None) => (a, b),
        _ => return None,
    };
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Whether the arguments carry a coordinate that did not parse as a pair: a
/// purely numeric token (never a valid CSS selector or @ref) or an `x=`/`y=`
/// one, e.g. an odd token count when a stray value slipped into the args.
fn looks_like_coordinate(args: &[&str]) -> bool {
    args.iter().any(|a| {
        !a.is_empty() && a.chars().all(|c| c.is_ascii_digit())
            || a.starts_with("x=")
            || a.starts_with("y=")
    }) && parse_coords(args).is_none()
}

fn parse_mouse(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["move", "down", "up", "wheel"];

    match rest.first().copied() {
        Some("move") => {
            let x_str = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "mouse move".to_string(),
                usage: "mouse move <x> <y>",
            })?;
            let y_str = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "mouse move".to_string(),
                usage: "mouse move <x> <y>",
            })?;
            let x = x_str
                .parse::<i32>()
                .map_err(|_| ParseError::MissingArguments {
                    context: "mouse move".to_string(),
                    usage: "mouse move <x> <y>",
                })?;
            let y = y_str
                .parse::<i32>()
                .map_err(|_| ParseError::MissingArguments {
                    context: "mouse move".to_string(),
                    usage: "mouse move <x> <y>",
                })?;
            Ok(json!({ "id": id, "action": "mousemove", "x": x, "y": y }))
        }
        Some("down") => {
            Ok(json!({ "id": id, "action": "mousedown", "button": rest.get(1).unwrap_or(&"left") }))
        }
        Some("up") => {
            Ok(json!({ "id": id, "action": "mouseup", "button": rest.get(1).unwrap_or(&"left") }))
        }
        Some("wheel") => {
            let dy = rest
                .get(1)
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(100);
            let dx = rest.get(2).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
            Ok(json!({ "id": id, "action": "wheel", "deltaX": dx, "deltaY": dy }))
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "mouse".to_string(),
            usage: "mouse <move|down|up|wheel> [args...]",
        }),
    }
}

/// Parse a viewport / resize spec, shared by the top-level `viewport` / `resize`
/// commands and `set viewport`. Sets a CDP device-metrics override
/// (`Emulation.setDeviceMetricsOverride`) — a *virtual* viewport for the tab, so
/// it works headless AND on the extension relay without physically resizing the
/// user's real Chrome window (issue #47). Forms:
///   viewport <width> <height> [scale] [--dpr N] [--mobile]
///   viewport <width>x<height>        (e.g. 1280x800)
///   viewport reset | clear           (drop the override, restore real size)
fn parse_viewport(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const USAGE: &str = "viewport <width> <height> [scale] [--dpr N] [--mobile] | viewport reset";

    if matches!(
        rest.first().copied(),
        Some("reset") | Some("clear") | Some("off")
    ) {
        return Ok(json!({ "id": id, "action": "viewport", "reset": true }));
    }

    // Positional (non-flag) tokens. A `WxH` token counts as one positional.
    let positionals: Vec<&str> = rest
        .iter()
        .copied()
        .filter(|a| !a.starts_with("--"))
        .collect();

    let (w, h, scale_tok): (i32, i32, Option<&str>) = match positionals.first() {
        Some(first) if first.contains('x') || first.contains('X') => {
            let mut parts = first.split(['x', 'X']);
            let w = parts.next().and_then(|s| s.parse::<i32>().ok());
            let h = parts.next().and_then(|s| s.parse::<i32>().ok());
            match (w, h) {
                (Some(w), Some(h)) => (w, h, positionals.get(1).copied()),
                _ => {
                    return Err(ParseError::InvalidValue {
                        message: format!("Invalid viewport size: {}", first),
                        usage: USAGE,
                    })
                }
            }
        }
        Some(w_str) => {
            let h_str = positionals.get(1).ok_or(ParseError::MissingArguments {
                context: "viewport".to_string(),
                usage: USAGE,
            })?;
            let w = w_str.parse::<i32>().map_err(|_| ParseError::InvalidValue {
                message: format!("Invalid width: {}", w_str),
                usage: USAGE,
            })?;
            let h = h_str.parse::<i32>().map_err(|_| ParseError::InvalidValue {
                message: format!("Invalid height: {}", h_str),
                usage: USAGE,
            })?;
            (w, h, positionals.get(2).copied())
        }
        None => {
            return Err(ParseError::MissingArguments {
                context: "viewport".to_string(),
                usage: USAGE,
            })
        }
    };

    // CDP reads a 0 width or height as "no override", so `viewport 0 0` would
    // quietly leave the page at its own size.
    if w <= 0 || h <= 0 {
        return Err(ParseError::InvalidValue {
            message: format!(
                "Invalid viewport size: {w}x{h}; width and height must be above 0 \
                 (to drop the override, use `viewport reset`)"
            ),
            usage: USAGE,
        });
    }

    let mut cmd = json!({ "id": id, "action": "viewport", "width": w, "height": h });

    // Device-scale-factor: positional, overridden by --dpr / --scale.
    let mut scale: Option<f64> = match scale_tok {
        Some(s) => Some(s.parse::<f64>().map_err(|_| ParseError::InvalidValue {
            message: format!("Invalid scale: {}", s),
            usage: USAGE,
        })?),
        None => None,
    };
    if let Some(i) = rest.iter().position(|a| *a == "--dpr" || *a == "--scale") {
        let v = rest.get(i + 1).and_then(|s| s.parse::<f64>().ok()).ok_or(
            ParseError::InvalidValue {
                message: "--dpr/--scale needs a number".to_string(),
                usage: USAGE,
            },
        )?;
        scale = Some(v);
    }
    if let Some(s) = scale {
        cmd["deviceScaleFactor"] = json!(s);
    }
    if rest.contains(&"--mobile") {
        cmd["mobile"] = json!(true);
    }
    Ok(cmd)
}

fn parse_set(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &[
        "viewport",
        "device",
        "geo",
        "geolocation",
        "offline",
        "headers",
        "credentials",
        "auth",
        "media",
    ];

    match rest.first().copied() {
        // `set viewport ...` is an alias for the top-level `viewport` command.
        Some("viewport") => parse_viewport(&rest[1..], id),
        Some("device") => {
            let dev = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set device".to_string(),
                usage: "set device <name>",
            })?;
            Ok(json!({ "id": id, "action": "device", "device": dev }))
        }
        Some("geo") | Some("geolocation") => {
            let lat_str = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set geo".to_string(),
                usage: "set geo <latitude> <longitude>",
            })?;
            let lng_str = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "set geo".to_string(),
                usage: "set geo <latitude> <longitude>",
            })?;
            let lat = lat_str
                .parse::<f64>()
                .map_err(|_| ParseError::MissingArguments {
                    context: "set geo".to_string(),
                    usage: "set geo <latitude> <longitude>",
                })?;
            let lng = lng_str
                .parse::<f64>()
                .map_err(|_| ParseError::MissingArguments {
                    context: "set geo".to_string(),
                    usage: "set geo <latitude> <longitude>",
                })?;
            Ok(json!({ "id": id, "action": "geolocation", "latitude": lat, "longitude": lng }))
        }
        Some("offline") => {
            let off = rest
                .get(1)
                .map(|s| *s != "off" && *s != "false")
                .unwrap_or(true);
            Ok(json!({ "id": id, "action": "offline", "offline": off }))
        }
        Some("headers") => {
            let headers_json = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set headers".to_string(),
                usage: "set headers <json>",
            })?;
            // Parse the JSON string into an object
            let headers: serde_json::Value =
                serde_json::from_str(headers_json).map_err(|_| ParseError::MissingArguments {
                    context: "set headers".to_string(),
                    usage: "set headers <json> (must be valid JSON object)",
                })?;
            Ok(json!({ "id": id, "action": "headers", "headers": headers }))
        }
        Some("credentials") | Some("auth") => {
            let user = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set credentials".to_string(),
                usage: "set credentials <username> <password>",
            })?;
            let pass = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "set credentials".to_string(),
                usage: "set credentials <username> <password>",
            })?;
            Ok(json!({ "id": id, "action": "credentials", "username": user, "password": pass }))
        }
        Some("media") => {
            let color = if rest.contains(&"dark") {
                "dark"
            } else if rest.contains(&"light") {
                "light"
            } else {
                "no-preference"
            };
            let reduced = if rest.contains(&"reduced-motion") {
                "reduce"
            } else {
                "no-preference"
            };
            Ok(
                json!({ "id": id, "action": "emulatemedia", "colorScheme": color, "reducedMotion": reduced }),
            )
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "set".to_string(),
            usage: "set <viewport|device|geo|offline|headers|credentials|media> [args...]",
        }),
    }
}

/// Parse network interception, request inspection, and HAR recording commands.
fn parse_network(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &[
        "route", "unroute", "requests", "request", "har", "ws", "sse",
    ];

    match rest.first().copied() {
        Some("route") => {
            let url = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "network route".to_string(),
                usage: "network route <url> [--abort] [--body <s> --status <n> --header K=V --content-type <ct>] [--method <M> --set-body <s> --set-header K=V --rewrite-url <u>] [--resource-type <csv>]",
            })?;
            // Single-value flag → its following token.
            let val = |name: &str| -> Option<&str> {
                rest.iter()
                    .position(|&s| s == name)
                    .and_then(|i| rest.get(i + 1).copied())
            };
            // Repeatable `--flag K=V` → object (split on the first '=').
            let kv_map = |name: &str| -> serde_json::Map<String, Value> {
                let mut m = serde_json::Map::new();
                for (i, &s) in rest.iter().enumerate() {
                    if s == name {
                        if let Some(&pair) = rest.get(i + 1) {
                            if let Some((k, v)) = pair.split_once('=') {
                                m.insert(k.to_string(), json!(v));
                            }
                        }
                    }
                }
                m
            };

            let abort = rest.contains(&"--abort");

            // Response side (Fetch.fulfillRequest — mock/replace the response).
            let body = val("--body");
            let status = val("--status").and_then(|s| s.parse::<u64>().ok());
            let content_type = val("--content-type");
            let resp_headers = kv_map("--header");
            let has_response = body.is_some()
                || status.is_some()
                || content_type.is_some()
                || !resp_headers.is_empty();

            // Request side (Fetch.continueRequest — rewrite the outgoing request).
            let set_body = val("--set-body");
            let method = val("--method");
            let rewrite_url = val("--rewrite-url");
            let req_headers = kv_map("--set-header");
            let has_request = set_body.is_some()
                || method.is_some()
                || rewrite_url.is_some()
                || !req_headers.is_empty();

            // Response-edit side (Fetch response stage — tweak the REAL response).
            let edit_status = val("--edit-status").and_then(|s| s.parse::<u64>().ok());
            let edit_headers = kv_map("--edit-header");
            // `--replace from=>to`, repeatable.
            let mut replacements: Vec<Value> = Vec::new();
            // `--set-json <dot.path>=<value>`, repeatable (structured JSON edit).
            let mut json_sets: Vec<Value> = Vec::new();
            for (i, &s) in rest.iter().enumerate() {
                if s == "--replace" {
                    if let Some(&pair) = rest.get(i + 1) {
                        if let Some((from, to)) = pair.split_once("=>") {
                            replacements.push(json!([from, to]));
                        }
                    }
                } else if s == "--set-json" {
                    if let Some(&pair) = rest.get(i + 1) {
                        if let Some((path, value)) = pair.split_once('=') {
                            json_sets.push(json!([path, value]));
                        }
                    }
                }
            }
            let has_edit = edit_status.is_some()
                || !edit_headers.is_empty()
                || !replacements.is_empty()
                || !json_sets.is_empty();

            let rt_idx = rest
                .iter()
                .position(|&s| s == "--resource-type" || s == "--resource-types");
            let resource_type = rt_idx.and_then(|i| rest.get(i + 1).copied());

            let mut cmd = json!({ "id": id, "action": "route", "url": url, "abort": abort });
            if has_response {
                let mut resp = serde_json::Map::new();
                if let Some(b) = body {
                    resp.insert("body".into(), json!(b));
                }
                if let Some(st) = status {
                    resp.insert("status".into(), json!(st));
                }
                if let Some(ct) = content_type {
                    resp.insert("contentType".into(), json!(ct));
                }
                if !resp_headers.is_empty() {
                    resp.insert("headers".into(), Value::Object(resp_headers));
                }
                cmd["response"] = Value::Object(resp);
            }
            if has_request {
                let mut req = serde_json::Map::new();
                if let Some(b) = set_body {
                    req.insert("postData".into(), json!(b));
                }
                if let Some(m) = method {
                    req.insert("method".into(), json!(m));
                }
                if let Some(u) = rewrite_url {
                    req.insert("url".into(), json!(u));
                }
                if !req_headers.is_empty() {
                    req.insert("headers".into(), Value::Object(req_headers));
                }
                cmd["requestOverride"] = Value::Object(req);
            }
            if has_edit {
                let mut ed = serde_json::Map::new();
                if let Some(st) = edit_status {
                    ed.insert("status".into(), json!(st));
                }
                if !edit_headers.is_empty() {
                    ed.insert("headers".into(), Value::Object(edit_headers));
                }
                if !replacements.is_empty() {
                    ed.insert("replacements".into(), Value::Array(replacements));
                }
                if !json_sets.is_empty() {
                    ed.insert("jsonSets".into(), Value::Array(json_sets));
                }
                cmd["responseEdit"] = Value::Object(ed);
            }
            if let Some(rt) = resource_type {
                cmd["resourceType"] = json!(rt);
            }
            Ok(cmd)
        }
        Some("unroute") => {
            let mut cmd = json!({ "id": id, "action": "unroute" });
            if let Some(url) = rest.get(1) {
                cmd["url"] = json!(url);
            }
            Ok(cmd)
        }
        Some("requests") => {
            let clear = rest.contains(&"--clear");
            let filter_idx = rest.iter().position(|&s| s == "--filter");
            let filter = filter_idx.and_then(|i| rest.get(i + 1).copied());
            let type_idx = rest.iter().position(|&s| s == "--type");
            let rtype = type_idx.and_then(|i| rest.get(i + 1).copied());
            let method_idx = rest.iter().position(|&s| s == "--method");
            let method = method_idx.and_then(|i| rest.get(i + 1).copied());
            let status_idx = rest.iter().position(|&s| s == "--status");
            let status = status_idx.and_then(|i| rest.get(i + 1).copied());
            let mut cmd = json!({ "id": id, "action": "requests", "clear": clear });
            if let Some(f) = filter {
                cmd["filter"] = json!(f);
            }
            if let Some(t) = rtype {
                cmd["type"] = json!(t);
            }
            if let Some(m) = method {
                cmd["method"] = json!(m);
            }
            if let Some(s) = status {
                cmd["status"] = json!(s);
            }
            Ok(cmd)
        }
        Some("request") => {
            let request_id = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "network request".to_string(),
                usage: "network request <requestId>",
            })?;
            Ok(json!({ "id": id, "action": "request_detail", "requestId": request_id }))
        }
        Some("har") => {
            const HAR_VALID: &[&str] = &["start", "stop"];
            match rest.get(1).copied() {
                Some("start") => Ok(json!({ "id": id, "action": "har_start" })),
                Some("stop") => {
                    let mut cmd = json!({ "id": id, "action": "har_stop" });
                    if let Some(path) = rest.get(2) {
                        cmd["path"] = json!(path);
                    }
                    Ok(cmd)
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: HAR_VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "network har".to_string(),
                    usage: "network har <start|stop> [path]",
                }),
            }
        }
        Some("ws") => parse_network_stream("ws", &rest[1..], id),
        Some("sse") => parse_network_stream("sse", &rest[1..], id),
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "network".to_string(),
            usage: "network <route|unroute|requests|request|har|ws|sse> [args...]",
        }),
    }
}

fn parse_network_stream(kind: &str, rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const STREAM_VALID: &[&str] = &["start", "read", "stop"];
    let usage_start = if kind == "ws" {
        "network ws start [--url <pattern>]"
    } else {
        "network sse start [--url <pattern>]"
    };
    let usage_read = if kind == "ws" {
        "network ws read [--cursor <n>] [--limit <n>] [--url <pattern>]"
    } else {
        "network sse read [--cursor <n>] [--limit <n>] [--url <pattern>]"
    };
    let usage_stop = if kind == "ws" {
        "network ws stop [--cursor <n>]"
    } else {
        "network sse stop [--cursor <n>]"
    };

    let parse_u64 = |flag: &str, val: &str, usage: &'static str| -> Result<u64, ParseError> {
        val.parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| ParseError::InvalidValue {
                message: format!("Invalid {} '{}': expected a positive integer", flag, val),
                usage,
            })
    };

    match rest.first().copied() {
        Some("start") => {
            let mut cmd = json!({ "id": id, "action": format!("{kind}_start") });
            let mut i = 1;
            while i < rest.len() {
                if rest[i] == "--url" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: format!("network {kind} start --url"),
                            usage: usage_start,
                        })?;
                    cmd["url"] = json!(val);
                    i += 2;
                } else if let Some(val) = rest[i].strip_prefix("--url=") {
                    cmd["url"] = json!(val);
                    i += 1;
                } else {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unknown argument for network {kind} start: {}", rest[i]),
                        usage: usage_start,
                    });
                }
            }
            Ok(cmd)
        }
        Some("read") => {
            let mut cmd = json!({ "id": id, "action": format!("{kind}_read") });
            let mut i = 1;
            while i < rest.len() {
                if rest[i] == "--cursor" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: format!("network {kind} read --cursor"),
                            usage: usage_read,
                        })?;
                    cmd["cursor"] = json!(parse_u64("--cursor", val, usage_read)?);
                    i += 2;
                } else if let Some(val) = rest[i].strip_prefix("--cursor=") {
                    cmd["cursor"] = json!(parse_u64("--cursor", val, usage_read)?);
                    i += 1;
                } else if rest[i] == "--limit" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: format!("network {kind} read --limit"),
                            usage: usage_read,
                        })?;
                    cmd["limit"] = json!(parse_u64("--limit", val, usage_read)?);
                    i += 2;
                } else if let Some(val) = rest[i].strip_prefix("--limit=") {
                    cmd["limit"] = json!(parse_u64("--limit", val, usage_read)?);
                    i += 1;
                } else if rest[i] == "--url" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: format!("network {kind} read --url"),
                            usage: usage_read,
                        })?;
                    cmd["url"] = json!(val);
                    i += 2;
                } else if let Some(val) = rest[i].strip_prefix("--url=") {
                    cmd["url"] = json!(val);
                    i += 1;
                } else {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unknown argument for network {kind} read: {}", rest[i]),
                        usage: usage_read,
                    });
                }
            }
            Ok(cmd)
        }
        Some("stop") => {
            let mut cmd = json!({ "id": id, "action": format!("{kind}_stop") });
            let mut i = 1;
            while i < rest.len() {
                if rest[i] == "--cursor" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: format!("network {kind} stop --cursor"),
                            usage: usage_stop,
                        })?;
                    cmd["cursor"] = json!(parse_u64("--cursor", val, usage_stop)?);
                    i += 2;
                } else if let Some(val) = rest[i].strip_prefix("--cursor=") {
                    cmd["cursor"] = json!(parse_u64("--cursor", val, usage_stop)?);
                    i += 1;
                } else {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unknown argument for network {kind} stop: {}", rest[i]),
                        usage: usage_stop,
                    });
                }
            }
            Ok(cmd)
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: STREAM_VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: format!("network {kind}"),
            usage: if kind == "ws" {
                "network ws <start|read|stop> [options]"
            } else {
                "network sse <start|read|stop> [options]"
            },
        }),
    }
}

fn parse_storage(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["local", "session"];

    match rest.first().copied() {
        Some("local") | Some("session") => {
            let storage_type = rest.first().unwrap();
            let (op, key, value) = match rest.get(1) {
                Some(&"get") => ("get", rest.get(2), rest.get(3)),
                Some(&"set") => ("set", rest.get(2), rest.get(3)),
                Some(&"clear") => ("clear", rest.get(2), rest.get(3)),
                Some(_) => ("get", rest.get(1), rest.get(2)),
                None => ("get", None, None),
            };
            match op {
                "set" => {
                    let k = key.ok_or_else(|| ParseError::MissingArguments {
                        context: format!("storage {} set", storage_type),
                        usage: "storage <local|session> set <key> <value>",
                    })?;
                    let v = value.ok_or_else(|| ParseError::MissingArguments {
                        context: format!("storage {} set", storage_type),
                        usage: "storage <local|session> set <key> <value>",
                    })?;
                    Ok(
                        json!({ "id": id, "action": "storage_set", "type": storage_type, "key": k, "value": v }),
                    )
                }
                "clear" => Ok(json!({ "id": id, "action": "storage_clear", "type": storage_type })),
                _ => {
                    let mut cmd =
                        json!({ "id": id, "action": "storage_get", "type": storage_type });
                    if let Some(k) = key {
                        cmd.as_object_mut()
                            .unwrap()
                            .insert("key".to_string(), json!(k));
                    }
                    Ok(cmd)
                }
            }
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "storage".to_string(),
            usage: "storage <local|session> [get|set|clear] [key] [value]",
        }),
    }
}

/// Split a string into arguments respecting shell quoting (double/single quotes, backslash escapes).
pub fn shell_words_split(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                if let Some(&next) = chars.peek() {
                    chars.next();
                    current.push(next);
                }
            }
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            ' ' if !in_double && !in_single => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// `script [file|-] [--timeout ms] [--dry-run] [--yes] [--arg k=v] [--arg-env k=VAR]
/// [--keep|--in|--drop name] [--contexts]`: a JSON op-list or a JS program.
fn parse_script(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    let mut cmd = json!({ "id": id, "action": "script" });
    let mut script_args = serde_json::Map::new();
    let mut timeout_ms: Option<u64> = None;
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i];
        match a {
            "--dry-run" => cmd["dryRun"] = json!(true),
            "--yes" | "--autoconfirm" => cmd["autoConfirm"] = json!(true),
            "--json" => {}
            "--timeout" => {
                i += 1;
                if i < rest.len() {
                    timeout_ms = rest[i].parse().ok();
                }
            }
            "--arg" => {
                i += 1;
                if i < rest.len() {
                    if let Some((k, v)) = rest[i].split_once('=') {
                        script_args.insert(k.to_string(), json!(v));
                    }
                }
            }
            // `--arg-env name=VAR`: the value of an environment variable, so a
            // secret never appears on the command line (or in `ps`).
            "--arg-env" => {
                i += 1;
                let spec = rest.get(i).copied().unwrap_or("");
                let (k, var) = spec.split_once('=').unwrap_or((spec, spec));
                if k.is_empty() || var.is_empty() {
                    return Err(ParseError::MissingArguments {
                        context: "script --arg-env".to_string(),
                        usage: "script <file> --arg-env <name>=<ENV_VAR>",
                    });
                }
                let value = std::env::var(var).map_err(|_| ParseError::InvalidValue {
                    message: format!("--arg-env {k}={var}: environment variable {var} is not set"),
                    usage: "script <file> --arg-env <name>=<ENV_VAR>",
                })?;
                script_args.insert(k.to_string(), json!(value));
            }
            // Named persistent JS contexts (#289): `--keep` runs in one
            // and creates it on demand, `--in` requires it to exist, and
            // `--drop` releases it.
            "--keep" => {
                i += 1;
                if i < rest.len() {
                    cmd["keepContext"] = json!(rest[i]);
                }
            }
            "--in" => {
                i += 1;
                if i < rest.len() {
                    cmd["inContext"] = json!(rest[i]);
                }
            }
            "--drop" => {
                i += 1;
                if i < rest.len() {
                    cmd["dropContext"] = json!(rest[i]);
                }
            }
            "--contexts" => cmd["listContexts"] = json!(true),
            s if !s.starts_with("--") => cmd["file"] = json!(s),
            _ => {}
        }
        i += 1;
    }
    cmd["timeout_ms"] = json!(timeout_ms.unwrap_or(60_000));
    if !script_args.is_empty() {
        cmd["scriptArgs"] = json!(script_args);
    }
    Ok(cmd)
}

const TEACH_USAGE: &str = "teach start [--name <flow>] | teach stop [--out <file>] [--format script|adapter] [--force] | teach status | teach cancel | teach replay <file> [--arg k=v] [--arg-env k=VAR]";

/// `teach start|stop|status|cancel|replay` (teach by demonstration).
fn parse_teach(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    let sub = rest.first().copied().ok_or(ParseError::MissingArguments {
        context: "teach".to_string(),
        usage: TEACH_USAGE,
    })?;
    let opts = &rest[1..];
    let value_of = |flag: &str| -> Result<Option<String>, ParseError> {
        match opts.iter().position(|a| *a == flag) {
            None => Ok(None),
            Some(i) => opts
                .get(i + 1)
                .filter(|v| !v.starts_with("--"))
                .map(|v| Some(v.to_string()))
                .ok_or(ParseError::MissingArguments {
                    context: format!("teach {sub} {flag}"),
                    usage: TEACH_USAGE,
                }),
        }
    };
    let known = |allowed: &[&str], with_value: &[&str]| -> Result<(), ParseError> {
        let mut i = 0;
        while i < opts.len() {
            let a = opts[i];
            if with_value.contains(&a) {
                i += 2;
                continue;
            }
            if !allowed.contains(&a) {
                return Err(ParseError::InvalidValue {
                    message: format!("teach {sub}: unexpected argument `{a}`"),
                    usage: TEACH_USAGE,
                });
            }
            i += 1;
        }
        Ok(())
    };
    match sub {
        "start" => {
            known(&["--json"], &["--name"])?;
            let mut cmd = json!({ "id": id, "action": "teach_start" });
            if let Some(n) = value_of("--name")? {
                cmd["name"] = json!(n);
            }
            Ok(cmd)
        }
        "stop" => {
            // `--format`, not `--as`: `--as` is the global account flag.
            known(
                &["--json", "--force", "--print", "--adapter"],
                &["--out", "--format", "--name"],
            )?;
            let mut cmd = json!({ "id": id, "action": "teach_stop" });
            if let Some(out) = value_of("--out")? {
                cmd["out"] = json!(out);
            }
            let format = if opts.contains(&"--adapter") {
                "adapter".to_string()
            } else {
                value_of("--format")?.unwrap_or_else(|| "script".to_string())
            };
            if !matches!(format.as_str(), "script" | "json" | "adapter" | "site") {
                return Err(ParseError::InvalidValue {
                    message: format!("teach stop --format {format}: use script or adapter"),
                    usage: TEACH_USAGE,
                });
            }
            cmd["as"] = json!(format);
            if let Some(n) = value_of("--name")? {
                cmd["name"] = json!(n);
            }
            if opts.contains(&"--force") {
                cmd["force"] = json!(true);
            }
            if opts.contains(&"--print") {
                cmd["print"] = json!(true);
            }
            Ok(cmd)
        }
        "cancel" => {
            known(&["--json"], &[])?;
            Ok(json!({ "id": id, "action": "teach_stop", "discard": true }))
        }
        "status" => {
            known(&["--json"], &[])?;
            Ok(json!({ "id": id, "action": "teach_status" }))
        }
        "replay" | "run" => {
            if opts.first().is_none_or(|f| f.starts_with("--")) {
                return Err(ParseError::MissingArguments {
                    context: "teach replay".to_string(),
                    usage: "teach replay <file> [--arg k=v] [--arg-env k=VAR] [--timeout ms]",
                });
            }
            parse_script(opts, id)
        }
        other => Err(ParseError::InvalidValue {
            message: format!("unknown teach subcommand `{other}`"),
            usage: TEACH_USAGE,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_expect_origin_is_a_bare_site_and_never_a_file() {
        let words = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let parse = |s: &str| parse_command(&words(s), &default_flags());
        // Windows puts the current drive in front: D:/tmp/a.png.
        let file = std::env::current_dir().unwrap().join("/tmp/a.png");
        let file = file.to_string_lossy();
        for line in [
            "upload @e1 /tmp/a.png --expect-origin https://Example.com:443",
            "upload @e1 /tmp/a.png --expect-origin=https://example.com",
            "upload @e1 --expect-origin https://example.com/ /tmp/a.png",
        ] {
            let cmd = parse(line).unwrap();
            assert_eq!(cmd["expectOrigin"], "https://example.com", "{line}");
            assert_eq!(cmd["files"], json!([file]), "{line}");
        }
        assert_eq!(
            parse("upload @e1 a --expect-origin http://127.0.0.1:8080").unwrap()["expectOrigin"],
            "http://127.0.0.1:8080"
        );
        assert!(parse("upload @e1 /tmp/a.png")
            .unwrap()
            .get("expectOrigin")
            .is_none());
        for line in [
            "upload @e1 -- --expect-origin",
            "upload -- @e1 --expect-origin",
            "upload @e1 --expect-origin=https://example.com -- --expect-origin",
        ] {
            let cmd =
                parse_command(&crate::flags::clean_args(&words(line)), &default_flags()).unwrap();
            assert_eq!(cmd["selector"], "@e1");
            assert_eq!(cmd["files"].as_array().unwrap().len(), 1);
            assert!(cmd["files"][0]
                .as_str()
                .unwrap()
                .ends_with("--expect-origin"));
            assert_eq!(cmd.get("expectOrigin").is_some(), line.contains("https://"));
        }
        for bad in [
            "upload @e1 a --expect-origin",
            "upload @e1 a --expect-origin=null",
            "upload @e1 a --expect-origin=https://a.com/..",
            "upload @e1 a --expect-origin=https://a.com --expect-origin https://b.com",
            "upload @e1 a --expect-origin example.com",
            "upload @e1 a --expect-origin https://example.com/console",
            "upload @e1 a --expect-origin https://u@example.com",
            "upload @e1 a --expect-origin https://example.com?x",
            "upload @e1 a --expect-origin file:///tmp",
            "upload @e1 a --expect-origin https://a.com --expect-origin https://b.com",
        ] {
            assert!(
                matches!(parse(bad), Err(ParseError::InvalidValue { .. })),
                "{bad}"
            );
        }
    }

    #[test]
    fn upload_resolves_a_relative_path_against_the_callers_directory() {
        let cwd = std::env::current_dir().unwrap();
        let abs = cwd.join("a.pdf").to_string_lossy().into_owned();
        let line = vec![
            "upload".to_string(),
            "#doc".to_string(),
            "report.txt".to_string(),
            abs.clone(),
        ];
        let cmd = parse_command(&line, &default_flags()).unwrap();
        assert_eq!(
            cmd["files"],
            json!([cwd.join("report.txt").to_string_lossy(), abs])
        );
        assert_eq!(resolve_upload_path(&abs, Some(&cwd.join("w"))), abs);
        assert_eq!(resolve_upload_path("r.txt", None), "r.txt");
    }

    #[test]
    fn dialog_cert_parses_list_select_and_dismiss() {
        let parse = |a: &[&str]| {
            let a: Vec<String> = a.iter().map(|s| s.to_string()).collect();
            parse_command(&a, &default_flags())
        };
        let list = parse(&["dialog", "cert"]).unwrap();
        assert_eq!(list["action"], "dialog");
        assert_eq!(list["response"], "cert");
        assert!(list.get("certTarget").is_none());

        let by_index = parse(&["dialog", "cert", "select", "0"]).unwrap();
        assert_eq!(by_index["response"], "cert-select");
        assert_eq!(by_index["certTarget"], "0");

        let by_name = parse(&["dialog", "cert", "select", "MY CERT"]).unwrap();
        assert_eq!(by_name["response"], "cert-select");
        assert_eq!(by_name["certTarget"], "MY CERT");

        let dismiss = parse(&["dialog", "cert", "dismiss"]).unwrap();
        assert_eq!(dismiss["response"], "cert-dismiss");

        // Refused, not guessed: select without a target, extra args, unknown verb.
        assert!(parse(&["dialog", "cert", "select"]).is_err());
        assert!(parse(&["dialog", "cert", "select", "Work", "2026"]).is_err());
        assert!(parse(&["dialog", "cert", "dismiss", "extra"]).is_err());
        assert!(parse(&["dialog", "cert", "press"]).is_err());
    }

    #[test]
    fn pick_accepts_option_flag_and_positional_sugar() {
        let parse = |a: &[&str]| {
            let a: Vec<String> = a.iter().map(|s| s.to_string()).collect();
            parse_command(&a, &default_flags())
        };
        let flag = parse(&["pick", "@e6", "--option", "Kyoto"]).unwrap();
        assert_eq!(flag["action"], "pick");
        assert_eq!(flag["selector"], "@e6");
        assert_eq!(flag["option"], "Kyoto");
        let short = parse(&["pick", "@e6", "-o", "New", "York"]).unwrap();
        assert_eq!(short["option"], "New York");
        // The positional form agents reach for first.
        let sugar = parse(&["pick", "@e6", "Kyoto"]).unwrap();
        assert_eq!(sugar["selector"], "@e6");
        assert_eq!(sugar["option"], "Kyoto");
        let multi = parse(&["pick", "#city", "San Francisco"]).unwrap();
        assert_eq!(multi["option"], "San Francisco");

        // Ambiguous or incomplete forms are refused, not guessed.
        assert!(parse(&["pick", "@e6"]).is_err());
        assert!(parse(&["pick"]).is_err());
        assert!(parse(&["pick", "--option", "Kyoto"]).is_err());
        assert!(parse(&["pick", "@e6", "--option"]).is_err());
        assert!(parse(&["pick", "@e6", "--option", " "]).is_err());
        assert!(parse(&["pick", "@e6", "stray", "--option", "Kyoto"]).is_err());
        assert!(parse(&["pick", "@e6", "Kyoto", "--force"]).is_err());
    }

    #[test]
    fn done_parses_tabs_to_keep() {
        let parse = |args: &[&str]| {
            parse_command(
                &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                &default_flags(),
            )
        };
        let bare = parse(&["done"]).expect("bare done parses");
        assert_eq!(bare["action"], "done");
        assert_eq!(bare["keep"], json!([]));
        assert_eq!(bare["keepActive"], false);
        let some = parse(&["done", "--keep", "t2", "--keep", "chrome-tab:9"]).unwrap();
        assert_eq!(some["keep"], json!(["t2", "chrome-tab:9"]));
        assert_eq!(some["keepActive"], false);
        let active = parse(&["done", "--keep"]).unwrap();
        assert_eq!(active["keepActive"], true);
        let mixed = parse(&["done", "--keep", "--keep", "t3"]).unwrap();
        assert_eq!(mixed["keepActive"], true);
        assert_eq!(mixed["keep"], json!(["t3"]));
        assert!(parse(&["done", "t2"]).is_err());
    }

    #[test]
    fn keep_defaults_to_deliverable_and_validates_its_reason() {
        let flags = default_flags();
        let parse = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            parse_command(&owned, &flags)
        };

        // Bare `keep` must keep meaning exactly what it meant before the flags
        // existed, or every existing caller changes behaviour on upgrade.
        let bare = parse(&["keep"]).expect("bare keep parses");
        assert_eq!(bare["action"], "keep");
        assert_eq!(bare["reason"], "deliverable");
        assert!(bare.get("release").is_none());

        let handoff = parse(&["keep", "--as", "handoff"]).expect("--as handoff parses");
        assert_eq!(handoff["reason"], "handoff");

        let released = parse(&["keep", "--release"]).expect("--release parses");
        assert_eq!(released["release"], true);
        // `--release` carries no reason: it is the undo, not another way to keep.
        assert!(released.get("reason").is_none());

        // An unknown reason is refused rather than silently recorded, otherwise
        // `tab list` would show a label nothing else understands.
        assert!(parse(&["keep", "--as", "important"]).is_err());
        assert!(parse(&["keep", "--as"]).is_err());
        assert!(parse(&["keep", "--unknown"]).is_err());
        assert!(parse(&["keep", "--release", "extra"]).is_err());
    }

    #[test]
    fn jev_run_requires_a_goal_and_flag_values() {
        let parse = |a: &[&str]| {
            let a: Vec<String> = a.iter().map(|s| s.to_string()).collect();
            parse_command(&a, &default_flags())
        };
        let cmd = parse(&[
            "jev",
            "run",
            "--url",
            "https://x.test",
            "--goal",
            "find",
            "flights",
        ])
        .expect("jev run parses");
        assert_eq!(cmd["action"], "jev");
        assert_eq!(cmd["url"], "https://x.test");
        assert_eq!(cmd["goal"], "find flights");

        // A flag without its value is a usage error, not part of the goal.
        assert!(parse(&["jev", "run", "--goal"]).is_err());
        assert!(parse(&["jev", "run", "--goal", "x", "--url"]).is_err());
        assert!(parse(&["jev", "run", "--goal", "--url", "https://x.test"]).is_err());
        assert!(parse(&["jev", "run"]).is_err());
        assert!(parse(&["jev"]).is_err());
    }

    #[test]
    fn desktop_reset_aliases_are_available_with_and_without_set() {
        for alias in ["off", "reset", "none"] {
            for input in [vec!["device", alias], vec!["set", "device", alias]] {
                let args: Vec<String> = input.iter().map(|s| s.to_string()).collect();
                let cmd = parse_command(&args, &default_flags()).unwrap();
                assert_eq!(cmd["action"], "device");
                assert_eq!(cmd["device"], if input[0] == "set" { alias } else { "off" });
            }
        }
        let args = vec!["device".into(), "list".into()];
        assert_eq!(
            parse_command(&args, &default_flags()).unwrap()["action"],
            "device_list"
        );
    }

    fn default_flags() -> Flags {
        Flags {
            no_choosebrowser: false,
            remember: false,
            new_tab: false,
            tab: None,
            tab_force: false,
            tab_label: None,
            session: "test".to_string(),
            session_explicit: true,
            json: false,
            headed: false,
            debug: false,
            headers: None,
            executable_path: None,
            extensions: Vec::new(),
            init_scripts: Vec::new(),
            enable: Vec::new(),
            cdp: None,
            as_account: None,
            as_strict: false,
            browser: None,
            if_present: false,
            observe: false,
            settle_ms: None,
            with_screenshot: None,
            profile: None,
            state: None,
            proxy: None,
            proxy_bypass: None,
            args: None,
            user_agent: None,
            provider: None,
            ignore_https_errors: false,
            allow_file_access: false,
            allow_focus_recovery: false,
            hide_scrollbars: true,
            device: None,
            auto_connect: false,
            force_launch: false,
            session_name: None,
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
            annotate: false,
            color_scheme: None,
            download_path: None,
            content_boundaries: false,
            max_output: None,
            allowed_domains: None,
            action_policy: None,
            confirm_actions: None,
            confirm_interactive: false,
            engine: None,
            screenshot_dir: None,
            screenshot_quality: None,
            screenshot_format: None,
            idle_timeout: None,
            default_timeout: None,
            no_auto_dialog: false,
            model: None,
            verbose: false,
            quiet: false,
        }
    }

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    // === Cookies Tests ===

    #[test]
    fn test_drag_offset_mode() {
        // Numeric / dx,dy second arg → offset drag (slider).
        let cmd = parse_command(&args("drag @e5 60"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "drag");
        assert_eq!(cmd["offset_dx"], 60.0);
        assert_eq!(cmd["offset_dy"], 0.0);
        assert!(cmd.get("target").is_none());

        let cmd = parse_command(&args("drag @e5 +60,-3"), &default_flags()).unwrap();
        assert_eq!(cmd["offset_dx"], 60.0);
        assert_eq!(cmd["offset_dy"], -3.0);

        // A real selector/ref target stays a ref-to-ref drag.
        let cmd = parse_command(&args("drag @e5 @e9"), &default_flags()).unwrap();
        assert_eq!(cmd["target"], "@e9");
        assert!(cmd.get("offset_dx").is_none());
    }

    #[test]
    fn test_parse_drag_offset_unit() {
        assert_eq!(parse_drag_offset("60"), Some((60.0, 0.0)));
        assert_eq!(parse_drag_offset("+60"), Some((60.0, 0.0)));
        assert_eq!(parse_drag_offset("-12"), Some((-12.0, 0.0)));
        assert_eq!(parse_drag_offset("60,-3"), Some((60.0, -3.0)));
        assert_eq!(parse_drag_offset(" 60 , 4 "), Some((60.0, 4.0)));
        // Not offsets — fall through to target path.
        assert_eq!(parse_drag_offset("@e5"), None);
        assert_eq!(parse_drag_offset(".foo"), None);
        assert_eq!(parse_drag_offset("+"), None);
        assert_eq!(parse_drag_offset(""), None);
        assert_eq!(parse_drag_offset("60px"), None);
    }

    #[test]
    fn test_cookies_get() {
        let cmd = parse_command(&args("cookies"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "cookies_get");
    }

    #[test]
    fn test_cookies_get_explicit() {
        let cmd = parse_command(&args("cookies get"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "cookies_get");
    }

    #[test]
    fn test_cookies_set() {
        let cmd = parse_command(&args("cookies set mycookie myvalue"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
    }

    #[test]
    fn test_cookies_set_missing_value() {
        let result = parse_command(&args("cookies set mycookie"), &default_flags());
        assert!(result.is_err());
    }

    #[test]
    fn test_cookies_clear() {
        // No scope is refused, never a silent full wipe.
        assert!(parse_command(&args("cookies clear"), &default_flags()).is_err());
        let cmd = parse_command(
            &args("cookies clear --domain platform.openai.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "cookies_clear");
        assert_eq!(cmd["domain"], "platform.openai.com");
        let cmd = parse_command(&args("cookies clear --all --yes"), &default_flags()).unwrap();
        assert_eq!(cmd["all"], true);
        assert_eq!(cmd["yes"], true);
        assert!(parse_command(&args("cookies clear --domian x.com"), &default_flags()).is_err());
        assert!(parse_command(
            &args("cookies clear --all --domain x.com"),
            &default_flags()
        )
        .is_err());
        assert!(parse_command(&args("cookies delete"), &default_flags()).is_err());
        assert!(parse_command(&args("cookies set a b --bogus"), &default_flags()).is_err());
        // --name never rides along with a full clear.
        assert!(parse_command(
            &args("cookies clear --all --yes --name sid"),
            &default_flags()
        )
        .is_err());
        assert!(parse_command(&args("cookies clear --name sid"), &default_flags()).is_err());
        assert!(parse_command(
            &args("cookies clear --domain a.com --domain b.com"),
            &default_flags()
        )
        .is_err());
        assert!(parse_command(
            &args("cookies clear --domain a.com --url https://b.com"),
            &default_flags()
        )
        .is_err());
        let cmd =
            parse_command(&args("cookies get --url https://a.com"), &default_flags()).unwrap();
        assert_eq!(cmd["urls"], json!(["https://a.com"]));
        assert!(parse_command(&args("cookies get --domian x"), &default_flags()).is_err());
    }

    #[test]
    fn test_parse_curl_cookies_json_preserves_attributes() {
        // A full cookie export (httpOnly session token, per-domain, secure,
        // sameSite, expiry) must round-trip — not get flattened to name/value.
        let input = r#"[
            {"name":"__Secure-next-auth.session-token","value":"eyJ.tok","domain":".chatgpt.com","path":"/","secure":true,"httpOnly":true,"sameSite":"Lax","expires":1893456000},
            {"name":"cf_clearance","value":"abc","domain":".openai.com","path":"/","secure":true,"http_only":true,"same_site":"no_restriction"}
        ]"#;
        let out = parse_curl_cookies(input).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["domain"], ".chatgpt.com");
        assert_eq!(out[0]["secure"], true);
        assert_eq!(out[0]["httpOnly"], true);
        assert_eq!(out[0]["sameSite"], "Lax");
        assert_eq!(out[0]["expires"], 1893456000.0);
        // alias keys (http_only, same_site=no_restriction) normalize to CDP shape
        assert_eq!(out[1]["domain"], ".openai.com");
        assert_eq!(out[1]["httpOnly"], true);
        assert_eq!(out[1]["sameSite"], "None");
    }

    #[test]
    fn test_parse_curl_cookies_json_array() {
        let input = r#"[{"name":"a","value":"1"},{"name":"b","value":"2"}]"#;
        let out = parse_curl_cookies(input).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["name"], "a");
        assert_eq!(out[0]["value"], "1");
        // bare {name,value} stays minimal — no spurious attribute keys
        assert!(out[0].get("domain").is_none());
        assert!(out[0].get("secure").is_none());
        assert_eq!(out[1]["name"], "b");
        assert_eq!(out[1]["value"], "2");
    }

    #[test]
    fn test_parse_curl_cookies_bare_header() {
        let input = "sid=abc; token=xyz; other=";
        let out = parse_curl_cookies(input).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["name"], "sid");
        assert_eq!(out[0]["value"], "abc");
        assert_eq!(out[2]["name"], "other");
        assert_eq!(out[2]["value"], "");
    }

    #[test]
    fn test_parse_curl_cookies_from_curl_bash() {
        let input = "curl 'https://example.com/api' \\\n  -H 'accept: application/json' \\\n  -H 'cookie: sid=abc; token=xyz'";
        let out = parse_curl_cookies(input).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["name"], "sid");
        assert_eq!(out[1]["name"], "token");
    }

    #[test]
    fn test_parse_curl_cookies_from_curl_b_flag() {
        let input = "curl 'https://example.com/api' -b 'sid=abc; token=xyz'";
        let out = parse_curl_cookies(input).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["name"], "sid");
    }

    #[test]
    fn test_parse_curl_cookies_empty_error() {
        assert!(parse_curl_cookies("").is_err());
        assert!(parse_curl_cookies("   ").is_err());
    }

    #[test]
    fn test_parse_curl_cookies_never_echoes_values_in_errors() {
        // Error messages must never echo cookie values or any bytes from the
        // input that could be a secret. Use a distinct recognizable token per
        // case so a regression surfaces the leaking code path clearly.

        // JSON array with a missing `name` field.
        let name_secret = "LEAK_VIA_MISSING_NAME_xY9zQ";
        let input = format!(r#"[{{"value":"{}"}}]"#, name_secret);
        let err = parse_curl_cookies(&input).unwrap_err();
        assert!(
            !err.contains(name_secret),
            "missing-name error leaked secret value: {}",
            err
        );

        // Truncated / malformed JSON containing a secret. Depends on
        // serde_json's Display impl to report position only, not payload.
        let parse_secret = "LEAK_VIA_JSON_PARSE_aA1bB2";
        let input = format!(r#"[{{"name":"sid","value":"{}"#, parse_secret);
        let err = parse_curl_cookies(&input).unwrap_err();
        assert!(
            !err.contains(parse_secret),
            "malformed-JSON error leaked secret value: {}",
            err
        );

        // Valid cURL dump with no Cookie header but a secret in another
        // header. Should error on "no Cookie header found" without echoing.
        let curl_secret = "LEAK_VIA_CURL_NO_COOKIE_pP7qQ";
        let input = format!("curl 'https://example.com/' -H 'x-token: {}'", curl_secret);
        let err = parse_curl_cookies(&input).unwrap_err();
        assert!(
            !err.contains(curl_secret),
            "cURL-without-cookie error leaked secret value: {}",
            err
        );
    }

    #[test]
    fn test_react_tree_command() {
        let cmd = parse_command(&args("react tree"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "react_tree");
    }

    #[test]
    fn test_react_tree_json() {
        let cmd = parse_command(&args("react tree --json"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "react_tree");
        assert_eq!(cmd["json"], true);
    }

    #[test]
    fn test_react_inspect_command() {
        let cmd = parse_command(&args("react inspect 12345"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "react_inspect");
        assert_eq!(cmd["fiberId"], 12345);
    }

    #[test]
    fn test_react_inspect_requires_numeric_id() {
        let err = parse_command(&args("react inspect not-a-number"), &default_flags());
        assert!(err.is_err());
    }

    #[test]
    fn test_react_renders_start_stop() {
        let start = parse_command(&args("react renders start"), &default_flags()).unwrap();
        assert_eq!(start["action"], "react_renders_start");
        let stop = parse_command(&args("react renders stop"), &default_flags()).unwrap();
        assert_eq!(stop["action"], "react_renders_stop");
        let stop_json =
            parse_command(&args("react renders stop --json"), &default_flags()).unwrap();
        assert_eq!(stop_json["json"], true);
    }

    #[test]
    fn test_react_suspense() {
        let cmd = parse_command(&args("react suspense"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "react_suspense");
        // onlyDynamic defaults to unset; absence means the full report
        assert!(cmd.get("onlyDynamic").is_none());
    }

    #[test]
    fn test_react_suspense_only_dynamic() {
        let cmd = parse_command(&args("react suspense --only-dynamic"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "react_suspense");
        assert_eq!(cmd["onlyDynamic"], true);
    }

    #[test]
    fn test_react_suspense_only_dynamic_with_json() {
        let cmd = parse_command(
            &args("react suspense --only-dynamic --json"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "react_suspense");
        assert_eq!(cmd["onlyDynamic"], true);
        assert_eq!(cmd["json"], true);
    }

    #[test]
    fn test_vitals_command() {
        let cmd = parse_command(&args("vitals"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "vitals");
        let cmd = parse_command(
            &args("vitals http://localhost:3000/dashboard"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["url"], "http://localhost:3000/dashboard");
    }

    #[test]
    fn test_a11y_command() {
        let cmd = parse_command(&args("a11y"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "a11y");
        assert!(cmd.get("url").is_none());

        let cmd = parse_command(
            &args("a11y http://localhost:3000 --tags wcag2a,wcag2aa --selector #main --json"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["url"], "http://localhost:3000");
        assert_eq!(cmd["tags"], "wcag2a,wcag2aa");
        assert_eq!(cmd["selector"], "#main");
        assert_eq!(cmd["json"], true);

        let cmd = parse_command(&args("a11y example.com"), &default_flags()).unwrap();
        assert_eq!(cmd["url"], "https://example.com");

        assert!(parse_command(&args("a11y --tags"), &default_flags()).is_err());
        assert!(parse_command(&args("a11y --bogus"), &default_flags()).is_err());
        assert!(parse_command(
            &args("a11y https://first.example https://second.example"),
            &default_flags()
        )
        .is_err());
    }

    #[test]
    fn test_pushstate_command() {
        let cmd = parse_command(&args("pushstate /foo"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "pushstate");
        assert_eq!(cmd["url"], "/foo");
    }

    #[test]
    fn test_removeinitscript_command() {
        let cmd = parse_command(&args("removeinitscript abc123"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "removeinitscript");
        assert_eq!(cmd["identifier"], "abc123");
    }

    #[test]
    fn test_network_route_resource_type() {
        let cmd = parse_command(
            &args("network route * --abort --resource-type script"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "route");
        assert_eq!(cmd["resourceType"], "script");
        assert_eq!(cmd["abort"], true);
    }

    #[test]
    fn test_network_route_fulfill_response() {
        let cmd = parse_command(
            &args("network route **/api/* --body {\"ok\":1} --status 201 --header X-Test=yes"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "route");
        assert_eq!(cmd["response"]["body"], "{\"ok\":1}");
        assert_eq!(cmd["response"]["status"], 201);
        assert_eq!(cmd["response"]["headers"]["X-Test"], "yes");
        // No request-side override was given.
        assert!(cmd.get("requestOverride").is_none());
    }

    #[test]
    fn test_network_route_request_override() {
        let cmd = parse_command(
            &args("network route **/api/* --method POST --set-body hello --set-header A=B --rewrite-url https://x.test/y"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "route");
        assert_eq!(cmd["requestOverride"]["method"], "POST");
        assert_eq!(cmd["requestOverride"]["postData"], "hello");
        assert_eq!(cmd["requestOverride"]["headers"]["A"], "B");
        assert_eq!(cmd["requestOverride"]["url"], "https://x.test/y");
        // No response-side mock was given.
        assert!(cmd.get("response").is_none());
    }

    #[test]
    fn test_network_route_response_edit() {
        let cmd = parse_command(
            &args("network route **/api/* --edit-status 503 --edit-header X-Edited=1 --replace foo=>bar"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "route");
        assert_eq!(cmd["responseEdit"]["status"], 503);
        assert_eq!(cmd["responseEdit"]["headers"]["X-Edited"], "1");
        assert_eq!(cmd["responseEdit"]["replacements"][0][0], "foo");
        assert_eq!(cmd["responseEdit"]["replacements"][0][1], "bar");
        // Response-edit is distinct from full mock and request override.
        assert!(cmd.get("response").is_none());
        assert!(cmd.get("requestOverride").is_none());
    }

    #[test]
    fn test_network_route_set_json() {
        let cmd = parse_command(
            &args("network route **/api/me --set-json data.vip=true --set-json items.0.price=9.99"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "route");
        let sets = cmd["responseEdit"]["jsonSets"].as_array().unwrap();
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[0][0], "data.vip");
        assert_eq!(sets[0][1], "true");
        assert_eq!(sets[1][0], "items.0.price");
        assert_eq!(sets[1][1], "9.99");
    }

    #[test]
    fn test_cookies_set_with_url() {
        let cmd = parse_command(
            &args("cookies set mycookie myvalue --url https://example.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["url"], "https://example.com");
    }

    #[test]
    fn test_cookies_set_with_domain() {
        let cmd = parse_command(
            &args("cookies set mycookie myvalue --domain example.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["domain"], "example.com");
    }

    #[test]
    fn test_cookies_set_with_path() {
        let cmd = parse_command(
            &args("cookies set mycookie myvalue --path /api"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["path"], "/api");
    }

    #[test]
    fn test_cookies_set_with_httponly() {
        let cmd = parse_command(
            &args("cookies set mycookie myvalue --httpOnly"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["httpOnly"], true);
    }

    #[test]
    fn test_cookies_set_with_secure() {
        let cmd = parse_command(
            &args("cookies set mycookie myvalue --secure"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["secure"], true);
    }

    #[test]
    fn test_cookies_set_with_samesite() {
        let cmd = parse_command(
            &args("cookies set mycookie myvalue --sameSite Strict"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["sameSite"], "Strict");
    }

    #[test]
    fn test_cookies_set_with_expires() {
        let cmd = parse_command(
            &args("cookies set mycookie myvalue --expires 1234567890"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["expires"], 1234567890);
    }

    #[test]
    fn test_cookies_set_with_multiple_flags() {
        let cmd = parse_command(&args("cookies set mycookie myvalue --url https://example.com --httpOnly --secure --sameSite Lax"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["url"], "https://example.com");
        assert_eq!(cmd["cookies"][0]["httpOnly"], true);
        assert_eq!(cmd["cookies"][0]["secure"], true);
        assert_eq!(cmd["cookies"][0]["sameSite"], "Lax");
    }

    #[test]
    fn test_cookies_set_with_all_flags() {
        let cmd = parse_command(&args("cookies set mycookie myvalue --url https://example.com --domain example.com --path /api --httpOnly --secure --sameSite None --expires 9999999999"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"][0]["name"], "mycookie");
        assert_eq!(cmd["cookies"][0]["value"], "myvalue");
        assert_eq!(cmd["cookies"][0]["url"], "https://example.com");
        assert_eq!(cmd["cookies"][0]["domain"], "example.com");
        assert_eq!(cmd["cookies"][0]["path"], "/api");
        assert_eq!(cmd["cookies"][0]["httpOnly"], true);
        assert_eq!(cmd["cookies"][0]["secure"], true);
        assert_eq!(cmd["cookies"][0]["sameSite"], "None");
        assert_eq!(cmd["cookies"][0]["expires"], 9999999999i64);
    }

    #[test]
    fn test_cookies_set_invalid_samesite() {
        let result = parse_command(
            &args("cookies set mycookie myvalue --sameSite Invalid"),
            &default_flags(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn keyboard_inserttext_reads_whole_payload_from_a_file() {
        // #301: chunking a large insert corrupts the boundary; --file sends the
        // whole payload in one Input.insertText.
        let dir = std::env::temp_dir();
        let path = dir.join(format!("cu-inserttext-{}.txt", std::process::id()));
        let payload = "line one\nline two with `backticks` and \"quotes\"\n中文尾部";
        std::fs::write(&path, payload).unwrap();
        let cmd = parse_command(
            &args(&format!("keyboard inserttext --file {}", path.display())),
            &default_flags(),
        )
        .unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(cmd["action"], "keyboard");
        assert_eq!(cmd["subaction"], "insertText");
        assert_eq!(cmd["text"], payload);
    }

    #[test]
    fn keyboard_inserttext_missing_file_is_an_error_not_a_literal() {
        let result = parse_command(
            &args("keyboard inserttext --file /no/such/cu-path-xyz.txt"),
            &default_flags(),
        );
        assert!(
            result.is_err(),
            "a missing --file path must error, not insert the flag text"
        );
    }

    #[test]
    fn keyboard_inserttext_inline_text_still_works() {
        let cmd = parse_command(
            &args("keyboard inserttext pasted content"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["subaction"], "insertText");
        assert_eq!(cmd["text"], "pasted content");
    }

    // === Storage Tests ===

    #[test]
    fn test_storage_local_get() {
        let cmd = parse_command(&args("storage local"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_get");
        assert_eq!(cmd["type"], "local");
        assert!(cmd.get("key").is_none());
    }

    #[test]
    fn test_storage_local_get_key() {
        let cmd = parse_command(&args("storage local get mykey"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_get");
        assert_eq!(cmd["type"], "local");
        assert_eq!(cmd["key"], "mykey");
    }

    #[test]
    fn test_storage_local_get_implicit_key() {
        let cmd = parse_command(&args("storage local mykey"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_get");
        assert_eq!(cmd["type"], "local");
        assert_eq!(cmd["key"], "mykey");
    }

    #[test]
    fn test_storage_session_get() {
        let cmd = parse_command(&args("storage session"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_get");
        assert_eq!(cmd["type"], "session");
    }

    #[test]
    fn test_storage_session_get_implicit_key() {
        let cmd = parse_command(&args("storage session mykey"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_get");
        assert_eq!(cmd["type"], "session");
        assert_eq!(cmd["key"], "mykey");
    }

    #[test]
    fn test_storage_local_set() {
        let cmd =
            parse_command(&args("storage local set mykey myvalue"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_set");
        assert_eq!(cmd["type"], "local");
        assert_eq!(cmd["key"], "mykey");
        assert_eq!(cmd["value"], "myvalue");
    }

    #[test]
    fn test_storage_session_set() {
        let cmd =
            parse_command(&args("storage session set skey svalue"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_set");
        assert_eq!(cmd["type"], "session");
        assert_eq!(cmd["key"], "skey");
        assert_eq!(cmd["value"], "svalue");
    }

    #[test]
    fn test_storage_set_missing_value() {
        let result = parse_command(&args("storage local set mykey"), &default_flags());
        assert!(result.is_err());
    }

    #[test]
    fn test_storage_local_clear() {
        let cmd = parse_command(&args("storage local clear"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_clear");
        assert_eq!(cmd["type"], "local");
    }

    #[test]
    fn test_storage_session_clear() {
        let cmd = parse_command(&args("storage session clear"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_clear");
        assert_eq!(cmd["type"], "session");
    }

    #[test]
    fn test_storage_invalid_type() {
        let result = parse_command(&args("storage invalid"), &default_flags());
        assert!(result.is_err());
    }

    // === Navigation Tests ===

    #[test]
    fn test_open_without_url_launches() {
        let cmd = parse_command(&args("open"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["headless"], true);
    }

    #[test]
    fn test_open_without_url_headed() {
        let mut flags = default_flags();
        flags.headed = true;
        let cmd = parse_command(&args("open"), &flags).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["headless"], false);
    }

    #[test]
    fn test_goto_still_requires_url() {
        assert!(parse_command(&args("goto"), &default_flags()).is_err());
        assert!(parse_command(&args("navigate"), &default_flags()).is_err());
    }

    #[test]
    fn test_navigate_with_https() {
        let cmd = parse_command(&args("open https://example.com"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "https://example.com");
    }

    #[test]
    fn test_navigate_without_protocol() {
        let cmd = parse_command(&args("open example.com"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "https://example.com");
    }

    #[test]
    fn test_press_plain_and_hold() {
        let cmd = parse_command(&args("press d"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "press");
        assert_eq!(cmd["key"], "d");
        assert!(cmd.get("hold").is_none());

        let held = parse_command(&args("press d --hold 800"), &default_flags()).unwrap();
        assert_eq!(held["key"], "d");
        assert_eq!(held["hold"], 800);

        // Missing/invalid duration is an error, not a silent no-hold.
        assert!(parse_command(&args("press d --hold"), &default_flags()).is_err());
        assert!(parse_command(&args("press d --hold abc"), &default_flags()).is_err());
    }

    #[test]
    fn test_press_selector_focuses_a_target() {
        let cmd = parse_command(
            &args("press Enter --selector textarea[name=q]"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["key"], "Enter");
        assert_eq!(cmd["selector"], "textarea[name=q]");

        // --on is the shorthand alias.
        let aliased = parse_command(&args("press Enter --on @e12"), &default_flags()).unwrap();
        assert_eq!(aliased["selector"], "@e12");

        // A flag's value must never be mistaken for the key, whatever the order.
        let leading = parse_command(
            &args("press --selector textarea[name=q] Enter"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(leading["key"], "Enter");
        assert_eq!(leading["selector"], "textarea[name=q]");

        // Missing selector value is an error, not a silent no-focus press —
        // including when the next token is another flag.
        assert!(parse_command(&args("press Enter --selector"), &default_flags()).is_err());
        assert!(
            parse_command(&args("press Enter --selector --hold 100"), &default_flags()).is_err()
        );
    }

    #[test]
    fn test_navigate_reuse_tab_flag() {
        let cmd = parse_command(
            &args("open https://example.com --reuse-tab"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["reuseTab"], true);
        // Alias.
        let cmd2 =
            parse_command(&args("open https://example.com --reuse"), &default_flags()).unwrap();
        assert_eq!(cmd2["reuseTab"], true);
        // Absent by default.
        let cmd3 = parse_command(&args("open https://example.com"), &default_flags()).unwrap();
        assert!(cmd3.get("reuseTab").is_none());
    }

    #[test]
    fn test_navigate_with_headers() {
        let mut flags = default_flags();
        flags.headers = Some(r#"{"Authorization": "Bearer token"}"#.to_string());
        let cmd = parse_command(&args("open api.example.com"), &flags).unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "https://api.example.com");
        assert_eq!(cmd["headers"]["Authorization"], "Bearer token");
    }

    #[test]
    fn test_navigate_with_multiple_headers() {
        let mut flags = default_flags();
        flags.headers =
            Some(r#"{"Authorization": "Bearer token", "X-Custom": "value"}"#.to_string());
        let cmd = parse_command(&args("open api.example.com"), &flags).unwrap();
        assert_eq!(cmd["headers"]["Authorization"], "Bearer token");
        assert_eq!(cmd["headers"]["X-Custom"], "value");
    }

    #[test]
    fn test_navigate_without_headers_flag() {
        let cmd = parse_command(&args("open example.com"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "navigate");
        // headers should not be present when flag is not set
        assert!(cmd.get("headers").is_none());
    }

    #[test]
    fn test_navigate_with_invalid_headers_json() {
        let mut flags = default_flags();
        flags.headers = Some("not valid json".to_string());
        let result = parse_command(&args("open api.example.com"), &flags);
        // Invalid JSON should return a ParseError, not silently drop headers
        assert!(result.is_err());
        let err = result.unwrap_err();
        let msg = err.format();
        assert!(msg.contains("Invalid JSON for --headers"));
    }

    #[test]
    fn test_navigate_chrome_extension_url() {
        let cmd = parse_command(
            &args("open chrome-extension://abcdefghijklmnop/popup.html"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "chrome-extension://abcdefghijklmnop/popup.html");
    }

    #[test]
    fn test_navigate_new_tab() {
        let cmd = parse_command(&args("open example.com --new-tab"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "https://example.com");
        assert_eq!(cmd["newTab"], true);
    }

    #[test]
    fn test_navigate_new_tab_shorthand() {
        let cmd = parse_command(&args("open example.com -t"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "https://example.com");
        assert_eq!(cmd["newTab"], true);
    }

    #[test]
    fn test_navigate_new_tab_with_label() {
        let cmd = parse_command(
            &args("open example.com --new-tab --label research"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "https://example.com");
        assert_eq!(cmd["newTab"], true);
        assert_eq!(cmd["label"], "research");
    }

    #[test]
    fn test_command_with_tab_flag() {
        let mut flags = default_flags();
        flags.tab = Some("t2".to_string());
        let cmd = parse_command(&args("click @e1"), &flags).unwrap();
        assert_eq!(cmd["action"], "click");
        assert_eq!(cmd["tabId"], "t2");

        let snap_cmd = parse_command(&args("snapshot -i"), &flags).unwrap();
        assert_eq!(snap_cmd["action"], "snapshot");
        assert_eq!(snap_cmd["tabId"], "t2");

        // #781: the read-only commands an agent uses on a second tab.
        for line in [
            "read",
            r#"extract --schema {"rows":"tr","fields":{"a":"td"}}"#,
            "get text h1",
            "get url",
        ] {
            let cmd = parse_command(&args(line), &flags).unwrap();
            assert_eq!(cmd["tabId"], "t2", "{line}: {cmd}");
        }
    }

    #[test]
    fn test_navigate_chrome_url() {
        let cmd = parse_command(&args("open chrome://extensions"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "chrome://extensions");
    }

    // === Set Headers Tests ===

    #[test]
    fn test_set_headers_parses_json() {
        let input: Vec<String> = vec![
            "set".to_string(),
            "headers".to_string(),
            r#"{"Authorization":"Bearer token"}"#.to_string(),
        ];
        let cmd = parse_command(&input, &default_flags()).unwrap();
        assert_eq!(cmd["action"], "headers");
        // Headers should be an object, not a string
        assert!(cmd["headers"].is_object());
        assert_eq!(cmd["headers"]["Authorization"], "Bearer token");
    }

    #[test]
    fn test_set_headers_with_multiple_values() {
        let input: Vec<String> = vec![
            "set".to_string(),
            "headers".to_string(),
            r#"{"Authorization": "Bearer token", "X-Custom": "value"}"#.to_string(),
        ];
        let cmd = parse_command(&input, &default_flags()).unwrap();
        assert_eq!(cmd["headers"]["Authorization"], "Bearer token");
        assert_eq!(cmd["headers"]["X-Custom"], "value");
    }

    #[test]
    fn test_set_headers_invalid_json_error() {
        let input: Vec<String> = vec![
            "set".to_string(),
            "headers".to_string(),
            "not-valid-json".to_string(),
        ];
        let result = parse_command(&input, &default_flags());
        assert!(result.is_err());
    }

    #[test]
    fn test_back() {
        let cmd = parse_command(&args("back"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "back");
    }

    #[test]
    fn test_forward() {
        let cmd = parse_command(&args("forward"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "forward");
    }

    #[test]
    fn test_reload() {
        let cmd = parse_command(&args("reload"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "reload");
    }

    // === issue #8.4: CLI ergonomics ===

    #[test]
    fn test_click_coords_two_args() {
        let cmd = parse_command(&args("click 449 320"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "click");
        assert_eq!(cmd["x"], 449.0);
        assert_eq!(cmd["y"], 320.0);
        assert!(cmd.get("selector").is_none());
    }

    #[test]
    fn background_link_is_per_selector_and_keeps_follow() {
        let c = parse_command(
            &args("click @e1 --background-link --follow"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["backgroundLink"], true);
        assert_eq!(c["follow"], true);
        for raw in [
            "click 15 42 --background-link",
            "click @e1 --background-link --new-tab",
        ] {
            assert!(parse_command(&args(raw), &default_flags()).is_err());
        }
    }

    #[test]
    fn test_click_coords_keep_follow() {
        let cmd = parse_command(&args("click 449 320 --follow"), &default_flags()).unwrap();
        assert_eq!(cmd["x"], 449.0);
        assert_eq!(cmd["follow"], true);
        let cmd = parse_command(&args("click 449 320"), &default_flags()).unwrap();
        assert!(cmd.get("follow").is_none());
    }

    #[test]
    fn test_click_coords_comma() {
        let cmd = parse_command(&args("click 449,320"), &default_flags()).unwrap();
        assert_eq!(cmd["x"], 449.0);
        assert_eq!(cmd["y"], 320.0);
    }

    #[test]
    fn test_click_coords_flag() {
        let cmd = parse_command(&args("click --coords 449,320"), &default_flags()).unwrap();
        assert_eq!(cmd["x"], 449.0);
        assert_eq!(cmd["y"], 320.0);
    }

    #[test]
    fn test_hover_takes_coordinates_like_click() {
        for form in [
            "hover 767 340",
            "hover 767,340",
            "hover --coords 767,340",
            "hover x=767 y=340",
        ] {
            let cmd = parse_command(&args(form), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "hover", "{form}");
            assert_eq!(cmd["x"], 767.0, "{form}");
            assert_eq!(cmd["y"], 340.0, "{form}");
            assert!(cmd.get("selector").is_none(), "{form}");
        }
        let cmd = parse_command(&args("hover @e3"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "@e3");
        assert!(cmd.get("x").is_none());
        let cmd = parse_command(&args("click x=50 y=50"), &default_flags()).unwrap();
        assert_eq!(cmd["x"], 50.0);
    }

    #[test]
    fn test_hover_lone_number_names_the_coordinate_form() {
        for form in ["hover 767", "hover 100 100 100", "hover x=50"] {
            match parse_command(&args(form), &default_flags()) {
                Err(ParseError::InvalidValue { message, .. }) => {
                    assert!(message.contains("hover 767 340"), "{form}: {message}")
                }
                other => panic!("{form}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_click_selector_not_coords() {
        let cmd = parse_command(&args("click button.submit"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "click");
        assert_eq!(cmd["selector"], "button.submit");
        assert!(cmd.get("x").is_none());
    }

    #[test]
    fn click_two_numbers_through_the_full_pipeline_is_a_coordinate() {
        // The chatgpt-use report: `click 1155 467 --session mp`. clean_args must
        // strip the global flag so parse sees exactly two numbers.
        let raw: Vec<String> = "click 1155 467 --session mp"
            .split_whitespace()
            .map(String::from)
            .collect();
        let clean = crate::flags::clean_args(&raw);
        let cmd = parse_command(&clean, &default_flags()).unwrap();
        assert_eq!(cmd["x"], 1155.0, "clean args were {clean:?}");
        assert_eq!(cmd["y"], 467.0);
        assert!(cmd.get("selector").is_none());
    }

    #[test]
    fn click_a_bare_number_that_is_not_a_pair_errors_instead_of_becoming_a_selector() {
        // A stray token making an odd count must not silently send `1155` to the
        // DOM as a selector (which then reports "selector matched nothing").
        let err = parse_command(&args("click 1155 467 890"), &default_flags());
        assert!(
            err.is_err(),
            "three numbers should be a loud error, not a selector click"
        );
        // A real numeric-looking selector is still not valid; a genuine CSS
        // selector with letters is unaffected.
        let ok = parse_command(&args("click #main"), &default_flags()).unwrap();
        assert_eq!(ok["selector"], "#main");
    }

    #[test]
    fn test_click_follow_flag() {
        // `--follow` sets the flag; the selector is still found even with the flag
        // before it (issue #24-A).
        let cmd = parse_command(&args("click @e5 --follow"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "@e5");
        assert_eq!(cmd["follow"], true);
        let cmd2 = parse_command(&args("click --follow @e5"), &default_flags()).unwrap();
        assert_eq!(cmd2["selector"], "@e5");
        assert_eq!(cmd2["follow"], true);
        // Absent by default.
        let plain = parse_command(&args("click @e5"), &default_flags()).unwrap();
        assert!(plain.get("follow").is_none());
    }

    #[test]
    fn test_tabs_alias_lists() {
        assert_eq!(
            parse_command(&args("tabs"), &default_flags()).unwrap()["action"],
            "tab_list"
        );
        assert_eq!(
            parse_command(&args("tabs list"), &default_flags()).unwrap()["action"],
            "tab_list"
        );
        assert_eq!(
            parse_command(&args("tabs new"), &default_flags()).unwrap()["action"],
            "tab_new"
        );
    }

    #[test]
    fn test_tab_list_full_flag() {
        // issue #19: `--full` → untruncated URLs; works as `tab list --full`,
        // `tab --full`, and `tabs --full`. Plain list has no `full`.
        for inv in ["tab list --full", "tab --full", "tabs --full"] {
            let cmd = parse_command(&args(inv), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "tab_list", "{inv}");
            assert_eq!(cmd["full"], true, "{inv}");
        }
        let plain = parse_command(&args("tab list"), &default_flags()).unwrap();
        assert_eq!(plain["action"], "tab_list");
        assert!(plain.get("full").is_none());
    }

    #[test]
    fn tab_list_all_takes_a_limit_and_nothing_else_does() {
        for inv in ["tab list --all", "tab --all", "tabs --all --full"] {
            let cmd = parse_command(&args(inv), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "tab_list", "{inv}");
            assert_eq!(cmd["all"], true, "{inv}");
            assert!(cmd.get("limit").is_none(), "{inv}");
        }
        // The value after --limit is not a subcommand (no `tab 50` switch).
        for inv in ["tab --all --limit 50", "tab list --all --limit 50"] {
            let cmd = parse_command(&args(inv), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "tab_list", "{inv}");
            assert_eq!(cmd["limit"], 50, "{inv}");
        }
        assert!(parse_command(&args("tab list --limit 5"), &default_flags()).is_err());
        assert!(parse_command(&args("tab list --all --limit 0"), &default_flags()).is_err());
        assert!(parse_command(&args("tab list --all --limit x"), &default_flags()).is_err());
        let plain = parse_command(&args("tab list"), &default_flags()).unwrap();
        assert!(plain.get("all").is_none());
    }

    #[test]
    fn tab_list_all_filters_parse_and_filter_tokens_are_not_dropped() {
        for inv in [
            "tab list --all --match Mail --host Example.COM --owner user",
            "tab --all --match Mail --host Example.COM --owner user",
            "tabs --match Mail --all --host Example.COM --owner user",
            "tab list --no-choosebrowser --all --match Mail --host Example.COM --owner user",
        ] {
            let cmd = parse_command(&args(inv), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "tab_list", "{inv}");
            assert_eq!(cmd["all"], true, "{inv}");
            assert_eq!(cmd["match"], json!(["Mail"]), "{inv}");
            assert_eq!(cmd["host"], json!(["Example.COM"]), "{inv}");
            assert_eq!(cmd["owner"], json!(["user"]), "{inv}");
        }
        // Filters need --all, values are required, and an unknown flag is an
        // error rather than an unfiltered list.
        for inv in [
            "tab list --match Mail",
            "tab list --all --match",
            "tab list --all --host https://example.com/x",
            "tab list --all --owner everyone",
            "tab list --all --match=Mail",
            "tab list --all --unknown",
            "tab list --all --limit=5",
            "tab list --all --limit 1 --limit nope",
            "tab list --all --limit 1 --limit 2",
            "tab list list --all",
            "tab --all --hots example.com",
            "tab list --all --lang en",
            "tab list --all --match --host example.com",
        ] {
            assert!(
                parse_command(&args(inv), &default_flags()).is_err(),
                "{inv}"
            );
        }
        let repeated = parse_batch_step(
            &args("tab --all --match list --match Report --host example.com --limit 2"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(repeated["match"], json!(["list", "Report"]));
        assert_eq!(repeated["host"], json!(["example.com"]));
        assert_eq!(repeated["limit"], 2);
        // A filter token on another tab operation is refused, not ignored.
        for inv in [
            "tab select t1 --match Mail",
            "tab new https://example.com --host example.com",
            "tab close t1 --owner user",
        ] {
            assert!(
                parse_command(&args(inv), &default_flags()).is_err(),
                "{inv}"
            );
        }
    }

    #[test]
    fn tab_list_accepts_the_command_flags_added_after_parsing() {
        let flags = Flags {
            allow_focus_recovery: true,
            if_present: true,
            observe: true,
            settle_ms: Some(20),
            with_screenshot: Some("test.png".into()),
            new_tab: true,
            tab: Some("t2".into()),
            tab_force: true,
            tab_label: Some("docs".into()),
            ..default_flags()
        };
        let mut cmd = parse_command(
            &args("tab list --full --all --limit 3 --owner user"),
            &flags,
        )
        .unwrap();
        cmd["_timing"] = json!(false);
        cmd["_internal"] = json!(true);
        let filter = crate::native::browser::TabListFilter::from_command(&cmd).unwrap();
        assert_eq!(filter.to_json(), json!({"owner":["user"]}));
    }

    #[test]
    fn tab_close_force_is_explicit_and_keeps_the_ref() {
        let cmd =
            parse_command(&args("tab close chrome-tab:42 --force"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_close");
        assert_eq!(cmd["tabId"], "chrome-tab:42");
        assert_eq!(cmd["force"], true);
        // Flag first: the ref is still the ref, never `--force`.
        let cmd = parse_command(&args("tab close --force t3"), &default_flags()).unwrap();
        assert_eq!(cmd["tabId"], "t3");
        assert_eq!(cmd["force"], true);
        let cmd = parse_command(&args("tab close --force"), &default_flags()).unwrap();
        assert!(cmd.get("tabId").is_none());
        let plain = parse_command(&args("tab close t2"), &default_flags()).unwrap();
        assert_eq!(plain["tabId"], "t2");
        assert!(plain.get("force").is_none());
    }

    #[test]
    fn tab_force_flag_reaches_the_daemon_only_with_tab() {
        let mut flags = default_flags();
        flags.tab = Some("chrome-tab:7".to_string());
        flags.tab_force = true;
        let cmd = parse_command(&args("snapshot"), &flags).unwrap();
        assert_eq!(cmd["tabId"], "chrome-tab:7");
        assert_eq!(cmd["forceTab"], true);
        flags.tab_force = false;
        let cmd = parse_command(&args("snapshot"), &flags).unwrap();
        assert!(cmd.get("forceTab").is_none());
    }

    #[test]
    fn test_bring_to_front_aliases() {
        // issue #19: the documented `bringToFront` (+ kebab/lowercase) maps to
        // the existing daemon action.
        for inv in ["bringToFront", "bring-to-front", "bringtofront"] {
            let cmd = parse_command(&args(inv), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "bringtofront", "{inv}");
        }
    }

    #[test]
    fn test_get_text_hyphen_and_underscore_aliases() {
        for verb in ["get-text", "get_text"] {
            let cmd = parse_command(&args(&format!("{verb} .price")), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "gettext", "{verb}");
            assert_eq!(cmd["selector"], ".price", "{verb}");
        }
    }

    #[test]
    fn test_open_wait_until_after_url() {
        let cmd = parse_command(
            &args("open https://x.com --wait-until domcontentloaded"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "navigate");
        assert_eq!(cmd["url"], "https://x.com");
        assert_eq!(cmd["waitUntil"], "domcontentloaded");
    }

    #[test]
    fn test_open_wait_until_before_url_not_mistaken_for_url() {
        // The --wait-until value must not be picked up as the URL.
        let cmd = parse_command(
            &args("open --wait-until domcontentloaded https://x.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["url"], "https://x.com");
        assert_eq!(cmd["waitUntil"], "domcontentloaded");
    }

    #[test]
    fn test_open_wait_until_rejects_bogus_value() {
        let err = parse_command(
            &args("open https://x.com --wait-until wat"),
            &default_flags(),
        )
        .unwrap_err();
        assert!(
            err.format().contains("--wait-until"),
            "got: {}",
            err.format()
        );
    }

    #[test]
    fn test_find_bare_value_becomes_fuzzy_query() {
        let input: Vec<String> = vec!["find".to_string(), "编辑 Web服务规则 设置按钮".to_string()];
        let cmd = parse_command(&input, &default_flags()).unwrap();
        assert_eq!(cmd["action"], "findfuzzy");
        assert_eq!(cmd["query"], "编辑 Web服务规则 设置按钮");
    }

    #[test]
    fn test_find_query_explicit_syntax_joins_description() {
        let cmd = parse_command(
            &args("find query edit web service settings button"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "findfuzzy");
        assert_eq!(cmd["query"], "edit web service settings button");
    }

    // === Core Actions ===

    #[test]
    fn test_click() {
        let cmd = parse_command(&args("click #button"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "click");
        assert_eq!(cmd["selector"], "#button");
    }

    #[test]
    fn test_fill() {
        let cmd = parse_command(&args("fill #input hello world"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "fill");
        assert_eq!(cmd["selector"], "#input");
        assert_eq!(cmd["value"], "hello world");
    }

    #[test]
    fn test_read_command() {
        let cmd = parse_command(&args("read example.com/docs"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "read");
        assert_eq!(cmd["url"], "example.com/docs");
        assert_eq!(cmd["timeout"], crate::read::default_timeout_ms());
    }

    #[test]
    fn test_read_without_url_uses_active_tab() {
        let cmd = parse_command(&args("read"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "read");
        assert!(cmd.get("url").is_none());
    }

    #[test]
    fn test_read_flags() {
        let cmd = parse_command(
            &args("read https://example.com --raw --require-md --timeout 2500"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "read");
        assert_eq!(cmd["url"], "https://example.com");
        assert_eq!(cmd["raw"], true);
        assert_eq!(cmd["requireMd"], true);
        assert_eq!(cmd["timeout"], 2500);
    }

    #[test]
    fn test_read_includes_global_headers_and_allowed_domains() {
        let mut flags = default_flags();
        flags.headers = Some(r#"{"Authorization":"Bearer token","X-Trace":"abc"}"#.to_string());
        flags.allowed_domains = Some(vec!["example.com".to_string(), "*.example.org".to_string()]);

        let cmd = parse_command(&args("read https://example.com/docs"), &flags).unwrap();

        assert_eq!(cmd["action"], "read");
        assert_eq!(cmd["headers"]["Authorization"], "Bearer token");
        assert_eq!(cmd["headers"]["X-Trace"], "abc");
        assert_eq!(
            cmd["allowedDomains"],
            json!(["example.com", "*.example.org"])
        );
    }

    #[test]
    fn test_read_rejects_invalid_headers_json() {
        let mut flags = default_flags();
        flags.headers = Some("not json".to_string());
        let result = parse_command(&args("read https://example.com/docs"), &flags);
        assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
    }

    #[test]
    fn test_read_llms_index_filter_flags() {
        let cmd = parse_command(
            &args("read https://example.com/docs --llms index --filter auth"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "read");
        assert_eq!(cmd["url"], "https://example.com/docs");
        assert_eq!(cmd["llms"], "index");
        assert_eq!(cmd["filter"], "auth");
    }

    #[test]
    fn test_read_llms_and_outline_conflict() {
        let result = parse_command(
            &args("read https://example.com --llms full --outline"),
            &default_flags(),
        );
        assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
    }

    #[test]
    fn test_type_command() {
        let cmd = parse_command(&args("type #input some text"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "type");
        assert_eq!(cmd["selector"], "#input");
        assert_eq!(cmd["text"], "some text");
        assert_eq!(cmd["keyEvents"], false);
        assert_eq!(cmd["commitEnter"], false);
    }

    #[test]
    fn test_type_clear_and_delay() {
        // --clear and --delay must be parsed as flags, not typed as literal text.
        let cmd = parse_command(
            &args("type #input hello world --clear --delay 40"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "type");
        assert_eq!(cmd["selector"], "#input");
        assert_eq!(cmd["text"], "hello world");
        assert_eq!(cmd["clear"], true);
        assert_eq!(cmd["delay"], 40);
    }

    #[test]
    fn test_type_delay_requires_number() {
        let err = parse_command(&args("type #input hi --delay abc"), &default_flags());
        assert!(err.is_err(), "non-numeric --delay must be rejected");
    }

    #[test]
    fn test_type_key_events() {
        // --key-events sends real keystrokes (for autocomplete/combobox) and must
        // not be swallowed into the typed text.
        let cmd = parse_command(
            &args("type #postal 100-0001 --key-events"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "type");
        assert_eq!(cmd["selector"], "#postal");
        assert_eq!(cmd["text"], "100-0001");
        assert_eq!(cmd["keyEvents"], true);

        let focused =
            parse_command(&args("type --focused 100-0001 --keys"), &default_flags()).unwrap();
        assert_eq!(focused["focused"], true);
        assert_eq!(focused["text"], "100-0001");
        assert_eq!(focused["keyEvents"], true);
    }

    #[test]
    fn test_type_commit_enter() {
        // --enter commits the typed value with a trailing Enter (async-autocomplete
        // tag widgets, issue #50) and must imply --key-events so the dropdown the
        // Enter commits has actually been triggered.
        let cmd = parse_command(&args("type #tag ChatGPT --enter"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "type");
        assert_eq!(cmd["selector"], "#tag");
        assert_eq!(cmd["text"], "ChatGPT");
        assert_eq!(cmd["commitEnter"], true);
        assert_eq!(cmd["keyEvents"], true);

        // Alias --commit-enter behaves identically, on the --focused path too.
        let focused = parse_command(
            &args("type --focused ChatGPT --commit-enter"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(focused["focused"], true);
        assert_eq!(focused["text"], "ChatGPT");
        assert_eq!(focused["commitEnter"], true);
        assert_eq!(focused["keyEvents"], true);
    }

    #[test]
    fn test_select() {
        let cmd = parse_command(&args("select #menu option1"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "select");
        assert_eq!(cmd["selector"], "#menu");
        assert_eq!(cmd["values"], "option1");
    }

    #[test]
    fn test_select_multiple_values() {
        let cmd = parse_command(&args("select #menu opt1 opt2 opt3"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "select");
        assert_eq!(cmd["selector"], "#menu");
        assert_eq!(cmd["values"], json!(["opt1", "opt2", "opt3"]));
    }

    #[test]
    fn test_frame_main() {
        let cmd = parse_command(&args("frame main"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "mainframe");
    }

    // === Tabs ===

    #[test]
    fn test_tab_new() {
        let cmd = parse_command(&args("tab new"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_new");
        assert!(cmd.get("activate").is_none());
        assert!(
            cmd.get("url").is_none(),
            "url should not be present when not provided"
        );
    }

    #[test]
    fn test_tab_new_with_url() {
        for (typed, url) in [
            (
                "example.com/a?u=https://b.example",
                "https://example.com/a?u=https://b.example",
            ),
            ("options.html", "https://options.html"),
            ("localhost:3000", "https://localhost:3000"),
            ("about:blank", "about:blank"),
            (
                "view-source:https://a.example",
                "view-source:https://a.example",
            ),
            ("chrome://version", "chrome://version"),
        ] {
            let cmd = parse_command(&args(&format!("tab new {typed}")), &default_flags()).unwrap();
            assert_eq!(cmd["url"], url, "{typed}");
        }
        let cmd = parse_command(&args("tab new https://example.com"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_new");
        assert_eq!(cmd["url"], "https://example.com");
    }

    #[test]
    fn test_tab_duplicate_current() {
        let cmd = parse_command(&args("tab duplicate"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_duplicate");
        assert!(cmd.get("tabId").is_none());
        assert!(cmd.get("label").is_none());
    }

    #[test]
    fn test_tab_duplicate_by_ref_with_label() {
        let cmd = parse_command(
            &args("tab duplicate docs --label docs-copy"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "tab_duplicate");
        assert_eq!(cmd["tabId"], "docs");
        assert_eq!(cmd["label"], "docs-copy");

        let target = parse_command(
            &args("tab duplicate 0123456789ABCDEF --label target-copy"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(target["tabId"], "0123456789ABCDEF");
        assert_eq!(target["label"], "target-copy");
    }

    #[test]
    fn test_tab_list() {
        let cmd = parse_command(&args("tab list"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_list");
    }

    #[test]
    fn test_tab_switch_by_id() {
        let cmd = parse_command(&args("tab t2"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_switch");
        assert_eq!(cmd["tabId"], "t2");
    }

    #[test]
    fn test_tab_switch_by_label() {
        let cmd = parse_command(&args("tab docs"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_switch");
        assert_eq!(cmd["tabId"], "docs");
    }

    #[test]
    fn test_tab_close() {
        let cmd = parse_command(&args("tab close"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_close");
    }

    #[test]
    fn test_tab_close_with_id() {
        let cmd = parse_command(&args("tab close t2"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_close");
        assert_eq!(cmd["tabId"], "t2");
    }

    #[test]
    fn test_tab_close_with_label() {
        let cmd = parse_command(&args("tab close docs"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_close");
        assert_eq!(cmd["tabId"], "docs");
    }

    #[test]
    fn test_close_tab_vs_browser() {
        // `close <tab>` closes that tab (says "Tab closed"); bare `close` closes
        // the browser (#26).
        let tab = parse_command(&args("close t12"), &default_flags()).unwrap();
        assert_eq!(tab["action"], "tab_close");
        assert_eq!(tab["tabId"], "t12");
        let browser = parse_command(&args("close"), &default_flags()).unwrap();
        assert_eq!(browser["action"], "close");
        assert_eq!(
            parse_command(&args("close --forget-untracked"), &default_flags()).unwrap()
                ["forgetUntracked"],
            true
        );
        assert!(parse_command(&args("close t12 --forget-untracked"), &default_flags()).is_err());
        assert!(parse_command(&args("close --all --forget-untracked"), &default_flags()).is_err());
        // `quit`/`exit` aliases still browser-close.
        assert_eq!(
            parse_command(&args("quit"), &default_flags()).unwrap()["action"],
            "close"
        );
    }

    #[test]
    fn test_current_command() {
        let cmd = parse_command(&args("current"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "current");
    }

    #[test]
    fn test_tab_sends_string_tab_id() {
        let cmd = parse_command(&args("tab t2"), &default_flags()).unwrap();
        assert!(
            cmd["tabId"].is_string(),
            "tabId must be a string, got: {:?}",
            cmd["tabId"]
        );
        assert!(cmd.get("index").is_none());
    }

    #[test]
    fn test_tab_new_with_label() {
        let cmd = parse_command(&args("tab new --label docs"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_new");
        assert_eq!(cmd["label"], "docs");
    }

    #[test]
    fn test_tab_new_with_label_and_url() {
        let cmd = parse_command(
            &args("tab new --label docs https://docs.example.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "tab_new");
        assert_eq!(cmd["label"], "docs");
        assert_eq!(cmd["url"], "https://docs.example.com");
    }

    #[test]
    fn test_tab_new_with_url_then_label() {
        let cmd = parse_command(
            &args("tab new https://docs.example.com --label docs"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["url"], "https://docs.example.com");
        assert_eq!(cmd["label"], "docs");
    }

    #[test]
    fn test_tab_new_activate_with_url_and_label() {
        for command in [
            "tab new https://example.com --label docs --activate",
            "tab new --front --label docs https://example.com",
            "tab --activate new https://example.com --label docs",
        ] {
            let cmd = parse_command(&args(command), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "tab_new");
            assert_eq!(cmd["url"], "https://example.com");
            assert_eq!(cmd["label"], "docs");
            assert_eq!(cmd["activate"], true);
        }
        let blank = parse_command(&args("tab new --activate"), &default_flags()).unwrap();
        assert!(blank.get("url").is_none());
        assert_eq!(blank["activate"], true);
        assert!(parse_command(&args("tab new --label --activate"), &default_flags()).is_err());
    }

    #[test]
    fn test_tab_no_args_defaults_to_list() {
        let cmd = parse_command(&args("tab"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_list");
    }

    #[test]
    fn test_tab_unknown_flag_errors() {
        // Unknown flags on `tab new` must error instead of being silently
        // dropped. This protects against typos like `--labl` or `--new-tab`.
        let result = parse_command(
            &args("tab new --unknown-flag https://example.com"),
            &default_flags(),
        );
        assert!(
            result.is_err(),
            "tab new with an unknown flag must error, got: {:?}",
            result
        );
    }

    #[test]
    fn test_tab_select_alias_switches_by_ref() {
        let cmd = parse_command(&args("tab select t4"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_switch");
        assert_eq!(cmd["tabId"], "t4");

        let flag_before_ref =
            parse_command(&args("tab select --activate t4"), &default_flags()).unwrap();
        assert_eq!(flag_before_ref["tabId"], "t4");
        assert_eq!(flag_before_ref["activate"], true);

        let flag_before_subcommand =
            parse_command(&args("tab --activate select t4"), &default_flags()).unwrap();
        assert_eq!(flag_before_subcommand["tabId"], "t4");
        assert_eq!(flag_before_subcommand["activate"], true);

        // `tab switch` alias:
        let switch_cmd = parse_command(&args("tab switch t2"), &default_flags()).unwrap();
        assert_eq!(switch_cmd["action"], "tab_switch");
        assert_eq!(switch_cmd["tabId"], "t2");

        let switch_front =
            parse_command(&args("tab switch --activate t2"), &default_flags()).unwrap();
        assert_eq!(switch_front["tabId"], "t2");
        assert_eq!(switch_front["activate"], true);
        assert!(switch_front.get("forceActivate").is_none());

        // `--force` overrides the refusal to hide another session's front tab.
        let forced =
            parse_command(&args("tab select t2 --activate --force"), &default_flags()).unwrap();
        assert_eq!(forced["tabId"], "t2");
        assert_eq!(forced["activate"], true);
        assert_eq!(forced["forceActivate"], true);
        let adopt_forced = parse_command(
            &args("tab adopt drama/videos --activate --force"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(adopt_forced["spec"], "drama/videos");
        assert_eq!(adopt_forced["forceActivate"], true);
    }

    #[test]
    fn test_tab_adopt_and_inspect_operations() {
        let adopt = parse_command(&args("tab adopt drama/videos"), &default_flags()).unwrap();
        assert_eq!(adopt["action"], "tab_adopt");
        assert_eq!(adopt["spec"], "drama/videos");
        assert!(adopt.get("activate").is_none());

        let inspect = parse_command(&args("tab inspect t4"), &default_flags()).unwrap();
        assert_eq!(inspect["action"], "tab_inspect");
        assert_eq!(inspect["tabId"], "t4");
    }

    #[test]
    fn test_tab_adopt_activate() {
        for command in [
            "tab adopt example.com --activate",
            "tab adopt --front example.com",
            "tab --activate adopt example.com",
        ] {
            let cmd = parse_command(&args(command), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "tab_adopt");
            assert_eq!(cmd["spec"], "example.com");
            assert_eq!(cmd["activate"], true);
        }
        assert!(parse_command(&args("tab adopt --activate"), &default_flags()).is_err());
    }

    // === Network ===

    #[test]
    fn test_network_har_start() {
        let cmd = parse_command(&args("network har start"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "har_start");
    }

    #[test]
    fn test_network_har_stop_with_path() {
        let cmd = parse_command(&args("network har stop ./capture.har"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "har_stop");
        assert_eq!(cmd["path"], "./capture.har");
    }

    #[test]
    fn test_network_har_stop_without_path() {
        let cmd = parse_command(&args("network har stop"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "har_stop");
        assert!(cmd.get("path").is_none());
    }

    #[test]
    fn test_network_har_requires_subcommand() {
        let result = parse_command(&args("network har"), &default_flags());
        assert!(matches!(result, Err(ParseError::MissingArguments { .. })));
    }

    #[test]
    fn test_network_requests_type_filter() {
        let cmd =
            parse_command(&args("network requests --type xhr,fetch"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "requests");
        assert_eq!(cmd["type"], "xhr,fetch");
    }

    #[test]
    fn test_network_requests_method_filter() {
        let cmd = parse_command(&args("network requests --method POST"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "requests");
        assert_eq!(cmd["method"], "POST");
    }

    #[test]
    fn test_network_requests_status_filter() {
        let cmd = parse_command(&args("network requests --status 2xx"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "requests");
        assert_eq!(cmd["status"], "2xx");
    }

    #[test]
    fn test_network_requests_combined_filters() {
        let cmd = parse_command(
            &args("network requests --filter api --type xhr --method GET --status 200"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["filter"], "api");
        assert_eq!(cmd["type"], "xhr");
        assert_eq!(cmd["method"], "GET");
        assert_eq!(cmd["status"], "200");
    }

    #[test]
    fn test_network_request_detail() {
        let cmd = parse_command(&args("network request 1234.5"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "request_detail");
        assert_eq!(cmd["requestId"], "1234.5");
    }

    #[test]
    fn test_network_request_detail_requires_id() {
        let result = parse_command(&args("network request"), &default_flags());
        assert!(matches!(result, Err(ParseError::MissingArguments { .. })));
    }

    // === Screenshot ===

    #[test]
    fn test_screenshot() {
        let cmd = parse_command(&args("screenshot"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["path"], serde_json::Value::Null);
        assert_eq!(cmd["selector"], serde_json::Value::Null);
    }

    #[test]
    fn test_screenshot_path() {
        let cmd = parse_command(&args("screenshot out.png"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["path"], "out.png");
    }

    #[test]
    fn test_screenshot_window_restore_is_explicit_and_preserves_the_path() {
        let flags = default_flags();
        let plain = parse_command(&args("screenshot out.png"), &flags).unwrap();
        assert!(plain.get("allowWindowRestore").is_none());
        let allowed = parse_command(
            &args("screenshot --allow-window-restore out.png --full"),
            &flags,
        )
        .unwrap();
        assert_eq!(allowed["allowWindowRestore"], true);
        assert_eq!(allowed["path"], "out.png");
        assert_eq!(allowed["fullPage"], true);
        assert!(parse_command(&args("screenshot --allow-window-restore=true"), &flags).is_err());
    }

    #[test]
    fn test_screenshot_full_page() {
        let cmd = parse_command(&args("screenshot --full"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["fullPage"], true);
    }

    #[test]
    fn test_screenshot_full_page_shorthand() {
        let cmd = parse_command(&args("screenshot -f"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["fullPage"], true);
    }

    #[test]
    fn test_screenshot_base64() {
        let cmd = parse_command(&args("screenshot --base64"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["base64"], true);
    }

    #[test]
    fn test_screenshot_base64_shorthand() {
        let cmd = parse_command(&args("screenshot -b"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["base64"], true);
    }

    #[test]
    fn test_screenshot_clip() {
        // `--clip x,y,w,h` captures a pixel region (issue #34); the path still parses.
        let cmd = parse_command(
            &args("screenshot --clip 10,20,200,40 out.png"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["clip"]["x"], 10.0);
        assert_eq!(cmd["clip"]["y"], 20.0);
        assert_eq!(cmd["clip"]["width"], 200.0);
        assert_eq!(cmd["clip"]["height"], 40.0);
        assert_eq!(cmd["path"], "out.png");
        // Bad clip is a clear error, not silent.
        assert!(parse_command(&args("screenshot --clip 1,2,3"), &default_flags()).is_err());
    }

    #[test]
    fn test_screenshot_with_ref() {
        let cmd = parse_command(&args("screenshot @e1"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["selector"], "@e1");
        assert_eq!(cmd["path"], serde_json::Value::Null);
    }

    #[test]
    fn test_screenshot_with_css_class() {
        let cmd = parse_command(&args("screenshot .my-button"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["selector"], ".my-button");
        assert_eq!(cmd["path"], serde_json::Value::Null);
    }

    #[test]
    fn test_screenshot_with_css_id() {
        let cmd = parse_command(&args("screenshot #header"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["selector"], "#header");
        assert_eq!(cmd["path"], serde_json::Value::Null);
    }

    #[test]
    fn test_screenshot_with_path() {
        let cmd = parse_command(&args("screenshot ./output.png"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["selector"], serde_json::Value::Null);
        assert_eq!(cmd["path"], "./output.png");
    }

    #[test]
    fn test_screenshot_with_selector_and_path() {
        let cmd = parse_command(&args("screenshot .btn ./button.png"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["selector"], ".btn");
        assert_eq!(cmd["path"], "./button.png");
    }

    /// `screenshot <path> --selector <sel>` read the path as the selector and
    /// failed with "Element not found: <path>". Every order must land the
    /// same command.
    #[test]
    fn screenshot_selector_flag_works_in_any_order() {
        for line in [
            "screenshot /tmp/x/out.png --selector main",
            "screenshot --selector main /tmp/x/out.png",
            "screenshot -s main /tmp/x/out.png",
            "screenshot main /tmp/x/out.png",
            "screenshot /tmp/x/out.png main",
            "screenshot --full /tmp/x/out.png --selector main",
        ] {
            let cmd = parse_command(&args(line), &default_flags()).unwrap();
            assert_eq!(cmd["selector"], "main", "{line}");
            assert_eq!(cmd["path"], "/tmp/x/out.png", "{line}");
        }
        let cmd = parse_command(&args("screenshot --selector @e3"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "@e3");
        assert_eq!(cmd["path"], serde_json::Value::Null);
        // XPath starts with `/` too: selector-first order is kept.
        let cmd = parse_command(&args("screenshot //main shot"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "//main");
        assert_eq!(cmd["path"], "shot");
        let cmd = parse_command(&args("screenshot //main shot.png"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "//main");
        assert_eq!(cmd["path"], "shot.png");
        let cmd = parse_command(&args("screenshot /html/body shot"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "/html/body");
        assert_eq!(cmd["path"], "shot");
        // An explicit --selector beats every positional guess.
        let cmd =
            parse_command(&args("screenshot shot --selector //main"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "//main");
        assert_eq!(cmd["path"], "shot");
        let cmd =
            parse_command(&args("screenshot #a.png --selector main"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "main");
        assert_eq!(cmd["path"], "#a.png");
        // A path-looking selector stays where it was put.
        let cmd = parse_command(&args("screenshot .logo.png out.png"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], ".logo.png");
        assert_eq!(cmd["path"], "out.png");
    }

    /// `batch "click @e8 --observe"` returned success with no `observed`: the
    /// step's `--observe` never reached the command. Per-step flags apply to
    /// their step and only that step.
    #[test]
    fn batch_step_flags_apply_to_their_step() {
        let flags = default_flags();
        let step = |s: &str| parse_batch_step(&args(s), &flags);
        let c = step("click @e8 --observe").unwrap();
        assert_eq!(c["action"], "click");
        assert_eq!(c["selector"], "@e8");
        assert_eq!(c["observe"], true);
        let c = step("pick @e5 --option Workshop --observe --settle-ms 2000").unwrap();
        assert_eq!(c["action"], "pick");
        assert_eq!(c["option"], "Workshop");
        assert_eq!(c["observe"], true);
        assert_eq!(c["settleMs"], 2000);
        let c = step("click @e2 --no-settle --if-present").unwrap();
        assert_eq!(c["settleMs"], 0);
        assert_eq!(c["ifPresent"], true);
        // Not stamped on a step that did not ask.
        let c = step("click @e2").unwrap();
        assert!(c.get("observe").is_none());
        // `--json` inside a step is harmless.
        assert_eq!(step("get url --json").unwrap()["action"], "url");
        // These are literal editor values even though the top-level CLI also
        // understands ChooseBrowser switches with the same spelling.
        assert_eq!(
            step("fill #editor --remember").unwrap()["value"],
            "--remember"
        );
        assert_eq!(
            step("type #editor --no-choosebrowser").unwrap()["text"],
            "--no-choosebrowser"
        );
        // Session-wide flags cannot change mid-batch: refused, not dropped.
        for bad in ["click @e2 --headed", "open https://x.test --profile Work"] {
            let err = step(bad).expect_err(bad).format();
            assert!(err.contains("before `batch`"), "{bad}: {err}");
        }
    }

    #[test]
    fn screenshot_refuses_what_it_cannot_place() {
        for line in [
            "screenshot a.png --selector",
            "screenshot a.png --selector main b.png",
            "screenshot --selector main --selector nav",
            "screenshot main a.png extra",
            "screenshot a.png --sel main",
        ] {
            assert!(
                parse_command(&args(line), &default_flags()).is_err(),
                "{line} should be refused"
            );
        }
    }

    // === Snapshot ===

    #[test]
    fn test_snapshot() {
        let cmd = parse_command(&args("snapshot"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
    }

    #[test]
    fn test_snapshot_interactive() {
        let cmd = parse_command(&args("snapshot -i"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
        assert_eq!(cmd["interactive"], true);
    }

    #[test]
    fn test_snapshot_cursor() {
        let cmd = parse_command(&args("snapshot -C"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
        assert_eq!(cmd["cursor"], true);
    }

    #[test]
    fn test_snapshot_interactive_cursor() {
        let cmd = parse_command(&args("snapshot -i -C"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
        assert_eq!(cmd["interactive"], true);
        assert_eq!(cmd["cursor"], true);
    }

    #[test]
    fn test_snapshot_compact() {
        let cmd = parse_command(&args("snapshot --compact"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
        assert_eq!(cmd["compact"], true);
    }

    #[test]
    fn test_snapshot_depth() {
        let cmd = parse_command(&args("snapshot -d 3"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
        assert_eq!(cmd["maxDepth"], 3);
    }

    #[test]
    fn test_snapshot_urls() {
        let cmd = parse_command(&args("snapshot -i --urls"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
        assert_eq!(cmd["interactive"], true);
        assert_eq!(cmd["urls"], true);
    }

    #[test]
    fn test_snapshot_urls_short() {
        let cmd = parse_command(&args("snapshot -i -u"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
        assert_eq!(cmd["urls"], true);
    }

    /// #503: `read --links` asks for the page's links with the default cap;
    /// `--max-links` sets the cap (and implies `--links`) in either order.
    #[test]
    fn test_read_links_flags() {
        let cmd = parse_command(&args("read --links"), &default_flags()).unwrap();
        assert_eq!(cmd["links"], crate::read::DEFAULT_MAX_LINKS);
        let cmd = parse_command(&args("read --max-links 30"), &default_flags()).unwrap();
        assert_eq!(cmd["links"], 30);
        let cmd = parse_command(&args("read --max-links 30 --links"), &default_flags()).unwrap();
        assert_eq!(cmd["links"], 30);
        assert!(parse_command(&args("read --max-links 0"), &default_flags()).is_err());
        assert!(parse_command(&args("read --max-links 5000"), &default_flags()).is_err());
        assert!(parse_command(&args("read --links --raw"), &default_flags()).is_err());
        assert!(parse_command(&args("read --links --llms index"), &default_flags()).is_err());
    }

    // === Wait ===

    #[test]
    fn test_wait_selector() {
        let cmd = parse_command(&args("wait #element"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "wait");
        assert_eq!(cmd["selector"], "#element");
    }

    #[test]
    fn test_wait_timeout_flag_before_selector() {
        // #929: the --timeout value was read as the positional, so the
        // selector was dropped and the wait became a plain 5 s sleep.
        let cmd = parse_command(&args("wait --timeout 5000 #element"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "wait");
        assert_eq!(cmd["selector"], "#element");
        assert_eq!(cmd["timeout"], 5000);
        let cmd =
            parse_command(&args("wait --gone --timeout 800 .modal"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], ".modal");
        assert_eq!(cmd["state"], "detached");
        assert_eq!(cmd["timeout"], 800);
        let cmd = parse_command(&args("wait #element --timeout 5000"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "#element");
        assert_eq!(cmd["timeout"], 5000);
    }

    #[test]
    fn test_wait_timeout() {
        let cmd = parse_command(&args("wait 5000"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "wait");
        assert_eq!(cmd["timeout"], 5000);
    }

    #[test]
    fn test_wait_url() {
        let cmd = parse_command(&args("wait --url **/dashboard"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "waitforurl");
        assert_eq!(cmd["url"], "**/dashboard");
    }

    #[test]
    fn test_wait_url_empty_pattern_rejected() {
        // An empty pattern would match any URL — reject it rather than silently
        // always-match. (Build argv directly: split_whitespace can't yield "".)
        let argv = vec!["wait".to_string(), "--url".to_string(), String::new()];
        let err = parse_command(&argv, &default_flags());
        assert!(err.is_err(), "empty --url pattern should be rejected");
    }

    #[test]
    fn test_wait_url_with_timeout() {
        // --timeout must be parsed for the --url path; without it a non-matching
        // pattern waits the full default (and could wedge the daemon).
        let cmd = parse_command(
            &args("wait --url **/dashboard --timeout 3000"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "waitforurl");
        assert_eq!(cmd["url"], "**/dashboard");
        assert_eq!(cmd["timeout"], 3000);
    }

    #[test]
    fn test_wait_load() {
        let cmd = parse_command(&args("wait --load networkidle"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "waitforloadstate");
        assert_eq!(cmd["state"], "networkidle");
    }

    #[test]
    fn test_wait_timeout_reaches_every_form() {
        // `--fn` and `--load` dropped `--timeout` and always ran the 25 s default.
        for (line, action) in [
            ("wait --fn window.ready --timeout 2000", "waitforfunction"),
            ("wait --load load --timeout 2000", "waitforloadstate"),
            ("wait --timeout 2000 --load networkidle", "waitforloadstate"),
            ("wait --url **/done --timeout 2000", "waitforurl"),
            ("wait --text Welcome --timeout 2000", "wait"),
            ("wait --download --timeout 2000", "waitfordownload"),
            ("wait #save --timeout 2000", "wait"),
        ] {
            let cmd = parse_command(&args(line), &default_flags()).unwrap();
            assert_eq!(cmd["action"], action, "{line}");
            assert_eq!(cmd["timeout"], 2000, "{line}");
            // A short wait keeps the default socket read budget.
            assert!(cmd.get("timeout_ms").is_none(), "{line}");
        }
    }

    #[test]
    fn test_wait_long_timeout_gives_the_socket_read_room() {
        // A wait past the default read budget must not be cut off by the CLI
        // before the daemon answers.
        for line in [
            "wait --fn window.ready --timeout 55000",
            "wait --load load --timeout 55000",
            "wait --url **/done --timeout 55000",
            "wait #save --timeout 55000",
            "wait 55000",
        ] {
            let cmd = parse_command(&args(line), &default_flags()).unwrap();
            assert_eq!(cmd["timeout"], 55000, "{line}");
            assert_eq!(cmd["timeout_ms"], 65000, "{line}");
        }
        let cmd = parse_command(
            &args("wait --load load"),
            &flags_with_default_timeout(40000),
        )
        .unwrap();
        assert_eq!(cmd["timeout"], 40000);
        assert_eq!(cmd["timeout_ms"], 50000);
    }

    #[test]
    fn test_wait_load_missing_state() {
        let result = parse_command(&args("wait --load"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_wait_fn() {
        let cmd = parse_command(&args("wait --fn window.ready"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "waitforfunction");
        assert_eq!(cmd["expression"], "window.ready");
    }

    #[test]
    fn test_wait_text() {
        let cmd = parse_command(&args("wait --text Welcome"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "wait");
        assert_eq!(cmd["text"], "Welcome");
        assert!(cmd.get("timeout").is_none());
    }

    #[test]
    fn test_wait_text_with_timeout() {
        let cmd = parse_command(
            &args("wait --text Welcome --timeout 5000"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "wait");
        assert_eq!(cmd["text"], "Welcome");
        assert_eq!(cmd["timeout"], 5000);
    }

    // === Clipboard Tests ===

    #[test]
    fn test_clipboard_read_default() {
        let cmd = parse_command(&args("clipboard"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "clipboard");
        assert_eq!(cmd["operation"], "read");
    }

    #[test]
    fn test_clipboard_read_explicit() {
        let cmd = parse_command(&args("clipboard read"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "clipboard");
        assert_eq!(cmd["operation"], "read");
    }

    #[test]
    fn test_clipboard_write() {
        let cmd = parse_command(&args("clipboard write hello"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "clipboard");
        assert_eq!(cmd["operation"], "write");
        assert_eq!(cmd["text"], "hello");
    }

    #[test]
    fn test_clipboard_write_multi_word() {
        let cmd = parse_command(&args("clipboard write hello world"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "clipboard");
        assert_eq!(cmd["operation"], "write");
        assert_eq!(cmd["text"], "hello world");
    }

    /// `select-text`'s prefix/suffix are context for finding the match, so they
    /// must survive parsing separately from the text — folding either into the
    /// text would select the wrong span (issue #226).
    #[test]
    fn select_text_keeps_context_separate_from_the_target_text() {
        let cmd = parse_command(
            &args("select-text @e3 confirm --prefix please --suffix ."),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "select_text");
        assert_eq!(cmd["selector"], "@e3");
        assert_eq!(cmd["text"], "confirm");
        assert_eq!(cmd["prefix"], "please");
        assert_eq!(cmd["suffix"], ".");
        assert!(cmd.get("selectionType").is_none());
    }

    /// The text is one argument. An unquoted phrase arrives as several, and
    /// silently keeping only the first word would select a shorter run than
    /// asked for — with a ✓ on it.
    #[test]
    fn select_text_refuses_an_unquoted_multi_word_phrase() {
        let err = parse_command(&args("select-text @e3 confirm order"), &default_flags())
            .expect_err("an extra positional token must not be dropped");
        let rendered = format!("{err:?}");
        assert!(rendered.contains("order"), "{rendered}");
        assert!(rendered.contains("quote"), "{rendered}");
    }

    #[test]
    fn select_text_cursor_modes_are_distinct() {
        let before = parse_command(
            &args("select-text @e3 hi --cursor-before"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(before["selectionType"], "cursor_before");
        let after =
            parse_command(&args("select-text @e3 hi --cursor-after"), &default_flags()).unwrap();
        assert_eq!(after["selectionType"], "cursor_after");
    }

    #[test]
    fn select_text_without_text_is_an_error_naming_what_is_missing() {
        let err = parse_command(&args("select-text @e3"), &default_flags()).unwrap_err();
        assert!(
            format!("{err:?}").contains("select-text"),
            "the usage line must name the command: {err:?}"
        );
    }

    /// `paste` takes its content as free text, so flags must not be swallowed
    /// into it and multi-word content must not be truncated (issue #227).
    #[test]
    fn paste_separates_its_flags_from_its_content() {
        let cmd = parse_command(
            &args("paste hello there --format html --selector #editor"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "paste");
        assert_eq!(cmd["text"], "hello there");
        assert_eq!(cmd["format"], "html");
        assert_eq!(cmd["selector"], "#editor");
    }

    #[test]
    fn paste_defaults_to_plain_text_and_the_focused_element() {
        let cmd = parse_command(&args("paste hello"), &default_flags()).unwrap();
        assert_eq!(cmd["text"], "hello");
        assert!(cmd.get("format").is_none());
        assert!(cmd.get("selector").is_none());
    }

    #[test]
    fn test_clipboard_copy() {
        let cmd = parse_command(&args("clipboard copy"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "clipboard");
        assert_eq!(cmd["operation"], "copy");
    }

    #[test]
    fn test_clipboard_paste() {
        let cmd = parse_command(&args("clipboard paste"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "clipboard");
        assert_eq!(cmd["operation"], "paste");
    }

    #[test]
    fn test_clipboard_write_missing_text() {
        let result = parse_command(&args("clipboard write"), &default_flags());
        assert!(result.is_err());
    }

    #[test]
    fn test_clipboard_unknown_subcommand() {
        let result = parse_command(&args("clipboard clear"), &default_flags());
        assert!(result.is_err());
    }

    // === Unknown command ===

    // === Record Tests ===

    #[test]
    fn test_record_start() {
        let cmd = parse_command(&args("record start output.webm"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "recording_start");
        assert_eq!(cmd["path"], "output.webm");
        assert!(cmd.get("url").is_none());
    }

    #[test]
    fn test_record_start_with_url() {
        let cmd = parse_command(
            &args("record start demo.webm https://example.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "recording_start");
        assert_eq!(cmd["path"], "demo.webm");
        assert_eq!(cmd["url"], "https://example.com");
    }

    #[test]
    fn test_record_start_with_url_no_protocol() {
        let cmd = parse_command(
            &args("record start demo.webm example.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "recording_start");
        assert_eq!(cmd["path"], "demo.webm");
        assert_eq!(cmd["url"], "https://example.com");
    }

    #[test]
    fn test_record_start_with_chrome_extension_url() {
        let cmd = parse_command(
            &args("record start demo.webm chrome-extension://abcdef/popup.html"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "recording_start");
        assert_eq!(cmd["path"], "demo.webm");
        assert_eq!(cmd["url"], "chrome-extension://abcdef/popup.html");
    }

    #[test]
    fn test_record_start_missing_path() {
        let result = parse_command(&args("record start"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn record_gif_takes_a_gif_path_or_defaults_one() {
        let cmd = parse_command(&args("record start demo.gif"), &default_flags()).unwrap();
        assert_eq!(cmd["path"], "demo.gif");
        let cmd = parse_command(
            &args("record start --gif demo.gif example.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["path"], "demo.gif");
        assert_eq!(cmd["url"], "https://example.com");
        let cmd = parse_command(&args("record start --gif"), &default_flags()).unwrap();
        assert_eq!(cmd["path"], "recording.gif");
        let cmd = parse_command(&args("record restart out.gif --gif"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "recording_restart");
        assert_eq!(cmd["path"], "out.gif");
        let err =
            parse_command(&args("record start --gif demo.webm"), &default_flags()).unwrap_err();
        assert!(matches!(err, ParseError::InvalidValue { .. }), "{err:?}");
    }

    #[test]
    fn test_record_stop() {
        let cmd = parse_command(&args("record stop"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "recording_stop");
        assert!(cmd.get("expectPath").is_none());
    }

    #[test]
    fn test_record_stop_expect_path() {
        let cmd = parse_command(
            &args("record stop --expect-path /w/.chrome-use-out/a1/recording.webm"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "recording_stop");
        assert_eq!(cmd["expectPath"], "/w/.chrome-use-out/a1/recording.webm");
        assert!(matches!(
            parse_command(&args("record stop --expect-path"), &default_flags()),
            Err(ParseError::MissingArguments { .. })
        ));
    }

    #[test]
    fn test_record_restart() {
        let cmd = parse_command(&args("record restart output.webm"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "recording_restart");
        assert_eq!(cmd["path"], "output.webm");
        assert!(cmd.get("url").is_none());
    }

    #[test]
    fn test_record_restart_with_url() {
        let cmd = parse_command(
            &args("record restart demo.webm https://example.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "recording_restart");
        assert_eq!(cmd["path"], "demo.webm");
        assert_eq!(cmd["url"], "https://example.com");
    }

    #[test]
    fn test_record_restart_missing_path() {
        let result = parse_command(&args("record restart"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_record_invalid_subcommand() {
        let result = parse_command(&args("record foo"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::UnknownSubcommand { .. }
        ));
    }

    #[test]
    fn test_record_missing_subcommand() {
        let result = parse_command(&args("record"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    // === Profile (CDP Tracing) Tests ===

    #[test]
    fn test_profiler_start() {
        let cmd = parse_command(&args("profiler start"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "profiler_start");
        assert!(cmd.get("categories").is_none());
    }

    #[test]
    fn test_profiler_start_with_categories() {
        let cmd = parse_command(
            &args("profiler start --categories devtools.timeline,v8.execute"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "profiler_start");
        let categories = cmd["categories"].as_array().unwrap();
        assert_eq!(categories.len(), 2);
        assert_eq!(categories[0], "devtools.timeline");
        assert_eq!(categories[1], "v8.execute");
    }

    #[test]
    fn test_profiler_start_categories_missing_value() {
        let result = parse_command(&args("profiler start --categories"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_profiler_stop_with_path() {
        let cmd = parse_command(&args("profiler stop trace.json"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "profiler_stop");
        assert_eq!(cmd["path"], "trace.json");
    }

    #[test]
    fn test_profiler_stop_no_path() {
        let cmd = parse_command(&args("profiler stop"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "profiler_stop");
        assert!(cmd.get("path").is_none());
    }

    #[test]
    fn test_profiler_invalid_subcommand() {
        let result = parse_command(&args("profiler foo"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::UnknownSubcommand { .. }
        ));
    }

    #[test]
    fn test_profiler_missing_subcommand() {
        let result = parse_command(&args("profiler"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    // === Eval Tests ===

    #[test]
    fn test_eval_basic() {
        let cmd = parse_command(&args("eval document.title"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "evaluate");
        assert_eq!(cmd["script"], "document.title");
    }

    #[test]
    fn test_eval_no_frame_field_by_default() {
        let cmd = parse_command(&args("eval document.title"), &default_flags()).unwrap();
        assert!(cmd.get("frame").is_none());
    }

    #[test]
    fn test_eval_frame_flag() {
        let cmd = parse_command(
            &args("eval --frame accounts.google.com location.href"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "evaluate");
        assert_eq!(cmd["frame"], "accounts.google.com");
        assert_eq!(cmd["script"], "location.href");
    }

    // === expect (assertion verb) parse tests ===
    #[test]
    fn test_expect_element_state_canonicalized() {
        let c = parse_command(&args("expect #x gone"), &default_flags()).unwrap();
        assert_eq!(c["action"], "expect");
        assert_eq!(c["kind"], "element");
        assert_eq!(c["selector"], "#x");
        assert_eq!(c["state"], "detached"); // gone → detached (review fix)
        let c = parse_command(&args("expect @e5 visible"), &default_flags()).unwrap();
        assert_eq!(c["kind"], "element");
        assert_eq!(c["state"], "visible");
        let c = parse_command(&args("expect #m present"), &default_flags()).unwrap();
        assert_eq!(c["state"], "attached"); // present → attached
    }

    #[test]
    fn test_expect_unknown_state_errors() {
        assert!(parse_command(&args("expect #x wobbly"), &default_flags()).is_err());
    }

    #[test]
    fn test_expect_count_ops() {
        let c = parse_command(&args("expect count .row >= 3"), &default_flags()).unwrap();
        assert_eq!(c["kind"], "count");
        assert_eq!(c["op"], "ge");
        assert_eq!(c["value"], 3);
        let c = parse_command(&args("expect count .row == 5"), &default_flags()).unwrap();
        assert_eq!(c["op"], "eq");
        // word form + bad value / bad op
        assert_eq!(
            parse_command(&args("expect count .r ne 2"), &default_flags()).unwrap()["op"],
            "ne"
        );
        assert!(parse_command(&args("expect count .r >= x"), &default_flags()).is_err());
        assert!(parse_command(&args("expect count .r ?? 2"), &default_flags()).is_err());
        // count rejects @ref
        assert!(parse_command(&args("expect count @e1 == 1"), &default_flags()).is_err());
    }

    #[test]
    fn test_expect_text_value_attr() {
        let c = parse_command(&args("expect text @e1 equals Saved"), &default_flags()).unwrap();
        assert_eq!(c["kind"], "text");
        assert_eq!(c["predicate"], "equals");
        assert_eq!(c["expected"], "Saved");
        let c = parse_command(
            &args("expect text #t contains hello world"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["expected"], "hello world"); // remaining tokens joined
        let c = parse_command(&args("expect text #t matches ^Saved$"), &default_flags()).unwrap();
        assert_eq!(c["regex"], true); // matches ⇒ regex
        let c = parse_command(
            &args("expect attr @e1 aria-expanded equals true"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["kind"], "attr");
        assert_eq!(c["attr"], "aria-expanded");
        assert!(parse_command(&args("expect text #t bogus x"), &default_flags()).is_err());
    }

    #[test]
    fn test_expect_url_request_errors() {
        let c = parse_command(&args("expect url contains /dash"), &default_flags()).unwrap();
        assert_eq!(c["kind"], "url");
        assert_eq!(c["predicate"], "contains");
        let c = parse_command(
            &args("expect request /api/save --method POST --status 2xx --count 1"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["kind"], "request");
        assert_eq!(c["filter"], "/api/save");
        assert_eq!(c["method"], "POST");
        assert_eq!(c["status"], "2xx");
        assert_eq!(c["count"], 1);
        let c = parse_command(&args("expect no-errors"), &default_flags()).unwrap();
        assert_eq!(c["kind"], "errors");
        assert_eq!(c["max"], 0);
    }

    #[test]
    fn test_if_present_stamps_action() {
        let mut f = default_flags();
        f.if_present = true;
        let c = parse_command(&args("click #x"), &f).unwrap();
        assert_eq!(c["ifPresent"], true);
        // off by default
        let c = parse_command(&args("click #x"), &default_flags()).unwrap();
        assert!(c.get("ifPresent").is_none());
    }

    #[test]
    fn test_observe_stamps_action() {
        let mut f = default_flags();
        f.observe = true;
        let c = parse_command(&args("click @e1"), &f).unwrap();
        assert_eq!(c["observe"], true);
        let c = parse_command(&args("click @e1"), &default_flags()).unwrap();
        assert!(c.get("observe").is_none());
    }

    // === form fill parse tests ===
    #[test]
    fn test_form_fill_ok() {
        let c = parse_command(
            &args(r#"form fill --map {"Email":"a@b.com","Sub":true} --submit Save"#),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["action"], "form_fill");
        assert_eq!(c["map"]["Email"], "a@b.com");
        assert_eq!(c["map"]["Sub"], true);
        assert_eq!(c["submit"], "Save");
    }

    #[test]
    fn test_form_fill_validation() {
        assert!(parse_command(&args("form fill --map {bad"), &default_flags()).is_err());
        assert!(parse_command(&args("form fill --map {}"), &default_flags()).is_err());
        assert!(parse_command(&args("form fill"), &default_flags()).is_err());
        assert!(parse_command(&args("form wiggle"), &default_flags()).is_err());
    }

    // === extract parse tests ===
    #[test]
    fn test_extract_schema_ok() {
        let c = parse_command(
            &args(r#"extract --schema {"rows":".card","fields":{"name":".t"}}"#),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["action"], "extract");
        assert_eq!(c["schema"]["rows"], ".card");
        assert_eq!(c["schema"]["fields"]["name"], ".t");
    }

    #[test]
    fn test_extract_requires_fields_and_valid_json() {
        // missing fields
        assert!(
            parse_command(&args(r#"extract --schema {"rows":".x"}"#), &default_flags()).is_err()
        );
        // invalid json
        assert!(parse_command(&args("extract --schema {bad"), &default_flags()).is_err());
        // no source
        assert!(parse_command(&args("extract"), &default_flags()).is_err());
    }

    #[test]
    fn test_extract_leading_frame() {
        let c = parse_command(
            &args(r#"extract --frame 1 --schema {"fields":{"a":".x"}}"#),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["frame"], "1");
        assert_eq!(c["schema"]["fields"]["a"], ".x");
    }

    #[test]
    fn test_extract_array_shaped_schema() {
        // {label: [{field: sel, ...}]} normalizes to the canonical {fields} form (#96).
        let c = parse_command(
            &args(r#"extract --schema {"items":[{"title":".t","url":"@href"}]}"#),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["action"], "extract");
        assert_eq!(c["schema"]["fields"]["title"], ".t");
        assert_eq!(c["schema"]["fields"]["url"], "@href");
    }

    #[test]
    fn test_expect_flags_stamped() {
        let c = parse_command(
            &args("expect #x visible --timeout 9000 --not --no-wait"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(c["timeout"], 9000);
        assert_eq!(c["not"], true);
        assert_eq!(c["noWait"], true);
    }

    #[test]
    fn test_eval_frame_flag_with_index_and_base64() {
        // --frame composes with the source flags; index value preserved verbatim.
        let cmd = parse_command(
            &args("eval --frame 2 -b ZG9jdW1lbnQudGl0bGU="),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["frame"], "2");
        assert_eq!(cmd["script"], "document.title");
    }

    #[test]
    fn test_eval_frame_flag_requires_value() {
        assert!(parse_command(&args("eval --frame"), &default_flags()).is_err());
    }

    #[test]
    fn test_eval_base64_short_flag() {
        // "document.title" in base64
        let cmd = parse_command(&args("eval -b ZG9jdW1lbnQudGl0bGU="), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "evaluate");
        assert_eq!(cmd["script"], "document.title");
    }

    #[test]
    fn test_eval_base64_long_flag() {
        // "document.title" in base64
        let cmd = parse_command(
            &args("eval --base64 ZG9jdW1lbnQudGl0bGU="),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "evaluate");
        assert_eq!(cmd["script"], "document.title");
    }

    #[test]
    fn test_eval_base64_with_special_chars() {
        // "document.querySelector('[src*=\"_next\"]')" in base64
        let cmd = parse_command(
            &args("eval -b ZG9jdW1lbnQucXVlcnlTZWxlY3RvcignW3NyYyo9Il9uZXh0Il0nKQ=="),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "evaluate");
        assert_eq!(cmd["script"], "document.querySelector('[src*=\"_next\"]')");
    }

    #[test]
    fn test_eval_base64_invalid() {
        let result = parse_command(&args("eval -b !!!invalid!!!"), &default_flags());
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ParseError::InvalidValue { .. }));
        assert!(err.format().contains("Invalid base64"));
    }

    #[test]
    fn test_unknown_command() {
        let result = parse_command(&args("unknowncommand"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::UnknownCommand { .. }
        ));
    }

    #[test]
    fn test_empty_args() {
        let result = parse_command(&[], &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    // === Error message tests ===

    #[test]
    fn test_get_missing_subcommand() {
        let result = parse_command(&args("get"), &default_flags());
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ParseError::MissingArguments { .. }));
        assert!(err.format().contains("get"));
    }

    #[test]
    fn test_get_unknown_subcommand() {
        let result = parse_command(&args("get foo"), &default_flags());
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ParseError::UnknownSubcommand { .. }));
        assert!(err.format().contains("foo"));
        assert!(err.format().contains("text"));
    }

    #[test]
    fn test_get_text_defaults_to_all_frames() {
        // `get text` with no selector now reads the whole page across ALL frames
        // by default (#27), so iframed content isn't silently missed. (Was: a
        // top-frame `body` read, #24-D.)
        let cmd = parse_command(&args("get text"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "gettext");
        assert_eq!(cmd["allFrames"], true);
        assert!(cmd.get("selector").is_none());
        // An explicit selector still wins and stays element-scoped.
        let cmd2 = parse_command(&args("get text h1"), &default_flags()).unwrap();
        assert_eq!(cmd2["selector"], "h1");
        assert!(cmd2.get("allFrames").is_none());
        // `text` top-level shortcut behaves the same.
        let cmd3 = parse_command(&args("text"), &default_flags()).unwrap();
        assert_eq!(cmd3["allFrames"], true);
    }

    #[test]
    fn include_hidden_travels_with_snapshot_get_text_and_read() {
        // #781: hidden text is left out by default; the flag asks for it.
        for (line, action) in [
            ("snapshot --include-hidden", "snapshot"),
            ("snapshot -i --include-hidden", "snapshot"),
            ("get text --include-hidden", "gettext"),
            ("get text h1 --include-hidden", "gettext"),
            ("get text --main --include-hidden", "gettext"),
            ("text --include-hidden", "gettext"),
            ("read --include-hidden", "read"),
        ] {
            let cmd = parse_command(&args(line), &default_flags()).unwrap();
            assert_eq!(cmd["action"], action, "{line}");
            assert_eq!(cmd["includeHidden"], true, "{line}");
        }
        let cmd = parse_command(&args("get text h1 --include-hidden"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "h1");
        for line in ["snapshot", "get text", "read"] {
            let cmd = parse_command(&args(line), &default_flags()).unwrap();
            assert!(cmd.get("includeHidden").is_none(), "{line}");
        }
    }

    #[test]
    fn test_get_text_all_frames() {
        // `--all-frames` switches to whole-page, cross-frame aggregation and
        // drops the selector (issue #27).
        for variant in ["get text --all-frames", "get text --frames", "text -a"] {
            let cmd = parse_command(&args(variant), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "gettext", "{variant}");
            assert_eq!(cmd["allFrames"], true, "{variant}");
            assert!(cmd.get("selector").is_none(), "{variant}");
        }
        // A flag mixed with a selector still triggers all-frames.
        let cmd = parse_command(&args("get text body --all-frames"), &default_flags()).unwrap();
        assert_eq!(cmd["allFrames"], true);
        // Without the flag, a leading flag-like token is skipped for the selector.
        let cmd = parse_command(&args("get text main"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "main");
        assert!(cmd.get("allFrames").is_none());
    }

    #[test]
    fn test_frames_command() {
        let cmd = parse_command(&args("frames"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "frames");
    }

    #[test]
    fn test_nearest_command_suggestions() {
        assert_eq!(nearest_command("sesions").as_deref(), Some("sessions"));
        assert_eq!(nearest_command("session").as_deref(), Some("sessions"));
        assert_eq!(nearest_command("clik").as_deref(), Some("click"));
        assert_eq!(
            nearest_command("screenshits").as_deref(),
            Some("screenshot")
        );
        // Nonsense with no close match stays silent.
        assert_eq!(nearest_command("xyzzy"), None);
        // The unknown-command error embeds the suggestion.
        let err = ParseError::UnknownCommand {
            command: "sesions".to_string(),
        };
        assert!(err.format().contains("Did you mean: chrome-use sessions?"));
    }

    #[test]
    fn test_get_text_main() {
        for variant in ["get text --main", "get text --readable", "text -m"] {
            let cmd = parse_command(&args(variant), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "gettext", "{variant}");
            assert_eq!(cmd["main"], true, "{variant}");
            assert!(cmd.get("selector").is_none(), "{variant}");
        }
    }

    #[test]
    fn test_get_text_pierce() {
        for variant in ["get text --pierce", "get text --shadow", "text --deep"] {
            let cmd = parse_command(&args(variant), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "gettext", "{variant}");
            assert_eq!(cmd["pierce"], true, "{variant}");
            assert!(cmd.get("selector").is_none(), "{variant}");
        }
    }

    #[test]
    fn test_tab_activate_flag() {
        let plain = parse_command(&args("tab t3"), &default_flags()).unwrap();
        assert_eq!(plain["action"], "tab_switch");
        assert!(plain.get("activate").is_none());

        let act = parse_command(&args("tab t3 --activate"), &default_flags()).unwrap();
        assert_eq!(act["action"], "tab_switch");
        assert_eq!(act["tabId"], "t3");
        assert_eq!(act["activate"], true);
        // `--front` alias.
        let front = parse_command(&args("tab t3 --front"), &default_flags()).unwrap();
        assert_eq!(front["activate"], true);
    }

    // === Protocol alignment tests ===

    #[test]
    fn test_mouse_wheel() {
        let cmd = parse_command(&args("mouse wheel 100 50"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "wheel");
        assert_eq!(cmd["deltaY"], 100);
        assert_eq!(cmd["deltaX"], 50);
    }

    #[test]
    fn test_set_media() {
        let cmd = parse_command(&args("set media dark"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "emulatemedia");
        assert_eq!(cmd["colorScheme"], "dark");
        assert_eq!(cmd["reducedMotion"], "no-preference");
    }

    #[test]
    fn test_set_media_reduced_motion() {
        let cmd = parse_command(&args("set media light reduced-motion"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "emulatemedia");
        assert_eq!(cmd["colorScheme"], "light");
        assert_eq!(cmd["reducedMotion"], "reduce");
    }

    #[test]
    fn test_set_viewport() {
        let cmd = parse_command(&args("set viewport 1920 1080"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "viewport");
        assert_eq!(cmd["width"], 1920);
        assert_eq!(cmd["height"], 1080);
        assert!(cmd.get("deviceScaleFactor").is_none());
    }

    #[test]
    fn test_set_viewport_with_scale() {
        let cmd = parse_command(&args("set viewport 1920 1080 2"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "viewport");
        assert_eq!(cmd["width"], 1920);
        assert_eq!(cmd["height"], 1080);
        assert_eq!(cmd["deviceScaleFactor"], 2.0);
    }

    #[test]
    fn test_set_viewport_with_fractional_scale() {
        let cmd = parse_command(&args("set viewport 375 812 3"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "viewport");
        assert_eq!(cmd["width"], 375);
        assert_eq!(cmd["height"], 812);
        assert_eq!(cmd["deviceScaleFactor"], 3.0);
    }

    #[test]
    fn test_set_viewport_missing_height() {
        let result = parse_command(&args("set viewport 1920"), &default_flags());
        assert!(result.is_err());
    }

    #[test]
    fn test_set_viewport_invalid_scale() {
        let result = parse_command(&args("set viewport 1920 1080 abc"), &default_flags());
        assert!(result.is_err());
    }

    #[test]
    fn test_viewport_toplevel() {
        let cmd = parse_command(&args("viewport 1280 800"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "viewport");
        assert_eq!(cmd["width"], 1280);
        assert_eq!(cmd["height"], 800);
        assert!(cmd.get("deviceScaleFactor").is_none());
        assert!(cmd.get("mobile").is_none());
    }

    #[test]
    fn test_resize_alias() {
        let cmd = parse_command(&args("resize 700 800"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "viewport");
        assert_eq!(cmd["width"], 700);
        assert_eq!(cmd["height"], 800);
    }

    #[test]
    fn test_viewport_wxh_form() {
        let cmd = parse_command(&args("viewport 375x812"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "viewport");
        assert_eq!(cmd["width"], 375);
        assert_eq!(cmd["height"], 812);
    }

    #[test]
    fn test_viewport_dpr_and_mobile_flags() {
        let cmd =
            parse_command(&args("viewport 375 812 --dpr 3 --mobile"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "viewport");
        assert_eq!(cmd["width"], 375);
        assert_eq!(cmd["height"], 812);
        assert_eq!(cmd["deviceScaleFactor"], 3.0);
        assert_eq!(cmd["mobile"], true);
    }

    #[test]
    fn test_viewport_reset() {
        for spec in ["viewport reset", "viewport clear", "resize reset"] {
            let cmd = parse_command(&args(spec), &default_flags()).unwrap();
            assert_eq!(cmd["action"], "viewport", "{spec}");
            assert_eq!(cmd["reset"], true, "{spec}");
        }
    }

    #[test]
    fn test_viewport_missing_height() {
        assert!(parse_command(&args("viewport 1280"), &default_flags()).is_err());
    }

    #[test]
    fn test_viewport_invalid_width() {
        assert!(parse_command(&args("viewport abc 800"), &default_flags()).is_err());
    }

    #[test]
    fn test_viewport_refuses_sizes_that_are_not_above_zero() {
        for spec in [
            "viewport 0 0",
            "viewport 1280 0",
            "viewport 0 800",
            "viewport -5 800",
            "viewport 0x0",
            "set viewport 0 0",
            "resize 1280x0",
        ] {
            let error = parse_command(&args(spec), &default_flags()).unwrap_err();
            assert!(
                error.format().contains("must be above 0"),
                "{spec}: {}",
                error.format()
            );
        }
    }

    #[test]
    fn test_find_first_no_value() {
        let cmd = parse_command(&args("find first a click"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "nth");
        assert_eq!(cmd["index"], 0);
        assert!(cmd.get("value").is_none());
    }

    #[test]
    fn test_find_first_with_value() {
        let cmd = parse_command(&args("find first input fill hello"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "nth");
        assert_eq!(cmd["index"], 0);
        assert_eq!(cmd["value"], "hello");
    }

    #[test]
    fn test_find_nth_no_value() {
        let cmd = parse_command(&args("find nth 2 a click"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "nth");
        assert_eq!(cmd["index"], 2);
        assert!(cmd.get("value").is_none());
    }

    #[test]
    fn test_find_role_fill_does_not_include_flags_in_value() {
        let cmd = parse_command(
            &args("find role textbox fill hello --name username --exact"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "getbyrole");
        assert_eq!(cmd["role"], "textbox");
        assert_eq!(cmd["subaction"], "fill");
        assert_eq!(cmd["name"], "username");
        assert_eq!(cmd["exact"], true);
        assert_eq!(cmd["value"], "hello");
    }

    // === Download Tests ===

    #[test]
    fn test_download() {
        let cmd = parse_command(&args("download #btn ./file.pdf"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "download");
        assert_eq!(cmd["selector"], "#btn");
        assert_eq!(cmd["path"], "./file.pdf");
    }

    #[test]
    fn test_download_url_with_optional_path() {
        let cmd = parse_command(
            &args("download-url https://example.com/video.mp4 /tmp/video.mp4"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "download_url");
        assert_eq!(cmd["url"], "https://example.com/video.mp4");
        assert_eq!(cmd["path"], "/tmp/video.mp4");

        let without_path = parse_command(
            &args("download-start https://example.com/video.mp4"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(without_path["action"], "download_url");
        assert!(without_path.get("path").is_none());
    }

    #[test]
    fn test_downloads_filters() {
        let cmd = parse_command(&args("downloads --limit 7"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "downloads");
        assert_eq!(cmd["limit"], 7);

        let clear = parse_command(&args("downloads --clear"), &default_flags()).unwrap();
        assert_eq!(clear["clear"], true);
        assert!(parse_command(&args("downloads --limit 0"), &default_flags()).is_err());
        assert!(parse_command(&args("downloads --limit 101"), &default_flags()).is_err());
    }

    #[test]
    fn test_download_with_ref() {
        let cmd = parse_command(&args("download @e5 ./report.xlsx"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "download");
        assert_eq!(cmd["selector"], "@e5");
        assert_eq!(cmd["path"], "./report.xlsx");
    }

    #[test]
    fn test_download_missing_path() {
        let result = parse_command(&args("download #btn"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_download_missing_selector() {
        let result = parse_command(&args("download"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    // === Wait for Download Tests ===

    #[test]
    fn test_wait_download() {
        let cmd = parse_command(&args("wait --download"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "waitfordownload");
        assert!(cmd.get("path").is_none());
    }

    #[test]
    fn test_wait_download_with_path() {
        let cmd = parse_command(&args("wait --download ./file.pdf"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "waitfordownload");
        assert_eq!(cmd["path"], "./file.pdf");
    }

    #[test]
    fn test_wait_download_with_timeout() {
        let cmd =
            parse_command(&args("wait --download --timeout 30000"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "waitfordownload");
        assert_eq!(cmd["timeout"], 30000);
    }

    #[test]
    fn test_wait_download_with_path_and_timeout() {
        let cmd = parse_command(
            &args("wait --download ./file.pdf --timeout 30000"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "waitfordownload");
        assert_eq!(cmd["path"], "./file.pdf");
        assert_eq!(cmd["timeout"], 30000);
    }

    #[test]
    fn test_wait_download_short_flag() {
        let cmd = parse_command(&args("wait -d ./file.pdf"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "waitfordownload");
        assert_eq!(cmd["path"], "./file.pdf");
    }

    // === Default timeout (AGENT_BROWSER_DEFAULT_TIMEOUT) tests ===

    fn flags_with_default_timeout(ms: u64) -> Flags {
        let mut f = default_flags();
        f.default_timeout = Some(ms);
        f
    }

    #[test]
    fn test_wait_selector_inherits_default_timeout() {
        let flags = flags_with_default_timeout(3000);
        let cmd = parse_command(&args("wait #element"), &flags).unwrap();
        assert_eq!(cmd["action"], "wait");
        assert_eq!(cmd["selector"], "#element");
        assert_eq!(cmd["timeout"], 3000);
    }

    #[test]
    fn test_wait_url_inherits_default_timeout() {
        let flags = flags_with_default_timeout(4000);
        let cmd = parse_command(&args("wait --url **/dashboard"), &flags).unwrap();
        assert_eq!(cmd["action"], "waitforurl");
        assert_eq!(cmd["timeout"], 4000);
    }

    #[test]
    fn test_wait_load_inherits_default_timeout() {
        let flags = flags_with_default_timeout(4000);
        let cmd = parse_command(&args("wait --load networkidle"), &flags).unwrap();
        assert_eq!(cmd["action"], "waitforloadstate");
        assert_eq!(cmd["timeout"], 4000);
    }

    #[test]
    fn test_wait_fn_inherits_default_timeout() {
        let flags = flags_with_default_timeout(4000);
        let cmd = parse_command(&args("wait --fn window.ready"), &flags).unwrap();
        assert_eq!(cmd["action"], "waitforfunction");
        assert_eq!(cmd["timeout"], 4000);
    }

    #[test]
    fn test_wait_text_inherits_default_timeout() {
        let flags = flags_with_default_timeout(2000);
        let cmd = parse_command(&args("wait --text Welcome"), &flags).unwrap();
        assert_eq!(cmd["action"], "wait");
        assert_eq!(cmd["text"], "Welcome");
        assert_eq!(cmd["timeout"], 2000);
    }

    #[test]
    fn test_wait_download_inherits_default_timeout() {
        let flags = flags_with_default_timeout(5000);
        let cmd = parse_command(&args("wait --download"), &flags).unwrap();
        assert_eq!(cmd["action"], "waitfordownload");
        assert_eq!(cmd["timeout"], 5000);
    }

    #[test]
    fn test_wait_explicit_timeout_overrides_default() {
        let flags = flags_with_default_timeout(5000);
        let cmd = parse_command(&args("wait --text Welcome --timeout 1000"), &flags).unwrap();
        assert_eq!(cmd["timeout"], 1000);
    }

    #[test]
    fn test_wait_no_default_timeout_omits_field() {
        let cmd = parse_command(&args("wait #element"), &default_flags()).unwrap();
        assert!(cmd.get("timeout").is_none());
    }

    // === Connect (CDP) tests ===

    #[test]
    fn test_connect_with_port() {
        let cmd = parse_command(&args("connect 9222"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["cdpPort"], 9222);
        assert!(cmd.get("cdpUrl").is_none());
    }

    #[test]
    fn test_connect_with_ws_url() {
        let input: Vec<String> = vec![
            "connect".to_string(),
            "ws://localhost:9222/devtools/browser/abc123".to_string(),
        ];
        let cmd = parse_command(&input, &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["cdpUrl"], "ws://localhost:9222/devtools/browser/abc123");
        assert!(cmd.get("cdpPort").is_none());
    }

    #[test]
    fn test_connect_with_wss_url() {
        let input: Vec<String> = vec![
            "connect".to_string(),
            "wss://remote-browser.example.com/cdp?token=xyz".to_string(),
        ];
        let cmd = parse_command(&input, &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(
            cmd["cdpUrl"],
            "wss://remote-browser.example.com/cdp?token=xyz"
        );
        assert!(cmd.get("cdpPort").is_none());
    }

    #[test]
    fn test_connect_with_http_url() {
        let input: Vec<String> = vec!["connect".to_string(), "http://localhost:9222".to_string()];
        let cmd = parse_command(&input, &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["cdpUrl"], "http://localhost:9222");
        assert!(cmd.get("cdpPort").is_none());
    }

    #[test]
    fn test_connect_missing_argument() {
        let result = parse_command(&args("connect"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_connect_invalid_port() {
        let result = parse_command(&args("connect notanumber"), &default_flags());
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ParseError::InvalidValue { .. }));
        assert!(err.format().contains("not a valid port number or URL"));
    }

    /// An old `extension status` hint said `chrome-use connect --install`,
    /// which only ever failed as a bad port. A flag there names the commands
    /// that exist.
    #[test]
    fn test_connect_flag_names_real_commands() {
        let err = parse_command(&args("connect --install"), &default_flags()).unwrap_err();
        let text = err.format();
        assert!(text.contains("not a valid port number or URL"), "{text}");
        assert!(text.contains("chrome-use extension install"), "{text}");
        assert!(
            text.contains("chrome-use connect --browser <profile>"),
            "{text}"
        );
    }

    #[test]
    fn test_connect_port_zero() {
        let result = parse_command(&args("connect 0"), &default_flags());
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ParseError::InvalidValue { .. }));
        assert!(err.format().contains("port must be greater than 0"));
    }

    #[test]
    fn test_connect_port_out_of_range() {
        let result = parse_command(&args("connect 65536"), &default_flags());
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ParseError::InvalidValue { .. }));
        assert!(err.format().contains("out of range"));
        assert!(err.format().contains("1-65535"));
    }

    #[test]
    fn test_connect_port_max_valid() {
        let cmd = parse_command(&args("connect 65535"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["cdpPort"], 65535);
    }

    #[test]
    fn test_connect_port_min_valid() {
        let cmd = parse_command(&args("connect 1"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["cdpPort"], 1);
    }

    // === Runtime stream control tests ===

    #[test]
    fn test_stream_enable_auto_port() {
        let cmd = parse_command(&args("stream enable"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "stream_enable");
        assert!(cmd.get("port").is_none());
    }

    #[test]
    fn test_stream_enable_with_port() {
        let cmd = parse_command(&args("stream enable --port 9223"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "stream_enable");
        assert_eq!(cmd["port"], 9223);
    }

    #[test]
    fn test_stream_status() {
        let cmd = parse_command(&args("stream status"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "stream_status");
    }

    #[test]
    fn test_stream_disable() {
        let cmd = parse_command(&args("stream disable"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "stream_disable");
    }

    #[test]
    fn test_stream_enable_invalid_port() {
        let result = parse_command(&args("stream enable --port abc"), &default_flags());
        assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
    }

    #[test]
    fn test_stream_missing_subcommand() {
        let result = parse_command(&args("stream"), &default_flags());
        assert!(matches!(result, Err(ParseError::MissingArguments { .. })));
    }

    // === Trace Tests ===

    #[test]
    fn test_trace_start() {
        let cmd = parse_command(&args("trace start"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "trace_start");
    }

    #[test]
    fn test_trace_stop_with_path() {
        let cmd = parse_command(&args("trace stop ./trace.zip"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "trace_stop");
        assert_eq!(cmd["path"], "./trace.zip");
    }

    #[test]
    fn test_trace_stop_without_path() {
        let cmd = parse_command(&args("trace stop"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "trace_stop");
        assert!(cmd.get("path").is_none() || cmd["path"].is_null());
    }

    // === Diff Tests ===

    #[test]
    fn test_diff_snapshot_basic() {
        let cmd = parse_command(&args("diff snapshot"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "diff_snapshot");
    }

    #[test]
    fn test_diff_snapshot_baseline() {
        let cmd = parse_command(
            &args("diff snapshot --baseline before.txt"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_snapshot");
        assert_eq!(cmd["baseline"], "before.txt");
    }

    #[test]
    fn test_diff_snapshot_selector_compact_depth() {
        let cmd = parse_command(
            &args("diff snapshot --selector #main --compact --depth 3"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_snapshot");
        assert_eq!(cmd["selector"], "#main");
        assert_eq!(cmd["compact"], true);
        assert_eq!(cmd["maxDepth"], 3);
    }

    #[test]
    fn test_diff_snapshot_short_flags() {
        let cmd = parse_command(
            &args("diff snapshot -b snap.txt -s .content -c -d 2"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_snapshot");
        assert_eq!(cmd["baseline"], "snap.txt");
        assert_eq!(cmd["selector"], ".content");
        assert_eq!(cmd["compact"], true);
        assert_eq!(cmd["maxDepth"], 2);
    }

    #[test]
    fn test_diff_screenshot_baseline() {
        let cmd = parse_command(
            &args("diff screenshot --baseline before.png"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_screenshot");
        assert_eq!(cmd["baseline"], "before.png");
    }

    #[test]
    fn test_diff_screenshot_all_options() {
        let cmd = parse_command(
            &args("diff screenshot --baseline b.png --output d.png --threshold 0.2 --selector #hero --full"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_screenshot");
        assert_eq!(cmd["baseline"], "b.png");
        assert_eq!(cmd["output"], "d.png");
        assert_eq!(cmd["threshold"], 0.2);
        assert_eq!(cmd["selector"], "#hero");
        assert_eq!(cmd["fullPage"], true);
    }

    #[test]
    fn test_diff_screenshot_missing_baseline() {
        let result = parse_command(&args("diff screenshot"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_screenshot_command_full_flag() {
        let cmd = parse_command(
            &args("diff screenshot --baseline b.png --full"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_screenshot");
        assert_eq!(cmd["fullPage"], true);
    }

    #[test]
    fn test_diff_screenshot_command_full_flag_shorthand() {
        let cmd = parse_command(
            &args("diff screenshot --baseline b.png -f"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_screenshot");
        assert_eq!(cmd["fullPage"], true);
    }

    #[test]
    fn test_diff_url_basic() {
        let cmd = parse_command(
            &args("diff url https://a.com https://b.com"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_url");
        assert_eq!(cmd["url1"], "https://a.com");
        assert_eq!(cmd["url2"], "https://b.com");
    }

    #[test]
    fn test_diff_url_with_screenshot_full() {
        let cmd = parse_command(
            &args("diff url https://a.com https://b.com --screenshot --full"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_url");
        assert_eq!(cmd["screenshot"], true);
        assert_eq!(cmd["fullPage"], true);
    }

    #[test]
    fn test_diff_url_with_wait_until() {
        let cmd = parse_command(
            &args("diff url https://a.com https://b.com --wait-until networkidle"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_url");
        assert_eq!(cmd["waitUntil"], "networkidle");
    }

    #[test]
    fn test_diff_url_command_full_flag() {
        let cmd = parse_command(
            &args("diff url https://a.com https://b.com --full"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["fullPage"], true);
    }

    #[test]
    fn test_diff_missing_subcommand() {
        let result = parse_command(&args("diff"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_unknown_subcommand() {
        let result = parse_command(&args("diff invalid"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::UnknownSubcommand { .. }
        ));
    }

    #[test]
    fn test_diff_snapshot_baseline_missing_value() {
        let result = parse_command(&args("diff snapshot --baseline"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_snapshot_selector_missing_value() {
        let result = parse_command(&args("diff snapshot --selector"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_snapshot_depth_missing_value() {
        let result = parse_command(&args("diff snapshot --depth"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_screenshot_threshold_missing_value() {
        let result = parse_command(
            &args("diff screenshot --baseline b.png --threshold"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_screenshot_output_missing_value() {
        let result = parse_command(
            &args("diff screenshot --baseline b.png --output"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_url_wait_until_missing_value() {
        let result = parse_command(
            &args("diff url https://a.com https://b.com --wait-until"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_snapshot_unexpected_arg() {
        let result = parse_command(&args("diff snapshot foo"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_screenshot_unexpected_arg() {
        let result = parse_command(
            &args("diff screenshot --baseline b.png unexpected"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_url_unexpected_arg() {
        let result = parse_command(
            &args("diff url https://a.com https://b.com extra"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_snapshot_unknown_flag() {
        let result = parse_command(&args("diff snapshot --invalid"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_url_missing_urls() {
        let result = parse_command(&args("diff url"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_url_missing_second_url() {
        let result = parse_command(&args("diff url https://a.com"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    #[test]
    fn test_diff_snapshot_depth_invalid_value() {
        let result = parse_command(&args("diff snapshot --depth abc"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_screenshot_threshold_invalid_value() {
        let result = parse_command(
            &args("diff screenshot --baseline b.png --threshold abc"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_screenshot_threshold_out_of_range() {
        let result = parse_command(
            &args("diff screenshot --baseline b.png --threshold 1.5"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_screenshot_threshold_negative() {
        let result = parse_command(
            &args("diff screenshot --baseline b.png --threshold -0.5"),
            &default_flags(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_diff_url_with_selector() {
        let cmd = parse_command(
            &args("diff url https://a.com https://b.com --selector #main"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_url");
        assert_eq!(cmd["selector"], "#main");
    }

    #[test]
    fn test_diff_url_with_compact_depth() {
        let cmd = parse_command(
            &args("diff url https://a.com https://b.com --compact --depth 3"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_url");
        assert_eq!(cmd["compact"], true);
        assert_eq!(cmd["maxDepth"], 3);
    }

    #[test]
    fn test_diff_url_with_short_snapshot_flags() {
        let cmd = parse_command(
            &args("diff url https://a.com https://b.com -s .content -c -d 2"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_url");
        assert_eq!(cmd["selector"], ".content");
        assert_eq!(cmd["compact"], true);
        assert_eq!(cmd["maxDepth"], 2);
    }

    #[test]
    fn test_diff_url_depth_invalid_value() {
        let result = parse_command(
            &args("diff url https://a.com https://b.com --depth abc"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_snapshot_depth_negative_value() {
        let result = parse_command(&args("diff snapshot --depth -1"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_url_depth_negative_value() {
        let result = parse_command(
            &args("diff url https://a.com https://b.com --depth -1"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::InvalidValue { .. }
        ));
    }

    #[test]
    fn test_diff_url_selector_missing_value() {
        let result = parse_command(
            &args("diff url https://a.com https://b.com --selector"),
            &default_flags(),
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    // === Scroll Tests ===

    #[test]
    fn test_scroll_defaults() {
        let cmd = parse_command(&args("scroll"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["direction"], "down");
        assert_eq!(cmd["amount"], 300);
        assert!(cmd.get("selector").is_none());
    }

    #[test]
    fn test_scroll_direction_and_amount() {
        let cmd = parse_command(&args("scroll up 200"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["direction"], "up");
        assert_eq!(cmd["amount"], 200);
    }

    #[test]
    fn test_scroll_with_selector() {
        let cmd = parse_command(
            &args("scroll down 500 --selector div.scroll-container"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["direction"], "down");
        assert_eq!(cmd["amount"], 500);
        assert_eq!(cmd["selector"], "div.scroll-container");
    }

    #[test]
    fn test_scroll_with_selector_short_flag() {
        let cmd = parse_command(&args("scroll left 100 -s .sidebar"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["direction"], "left");
        assert_eq!(cmd["amount"], 100);
        assert_eq!(cmd["selector"], ".sidebar");
    }

    #[test]
    fn test_scroll_at_coordinate() {
        // `--at x,y` carries a [x, y] array for a wheel dispatched at that pixel
        // (issue #36: cross-origin iframe scroll).
        let cmd = parse_command(&args("scroll down 700 --at 640,400"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["direction"], "down");
        assert_eq!(cmd["amount"], 700);
        assert_eq!(cmd["at"], json!([640.0, 400.0]));
    }

    #[test]
    fn test_scroll_at_rejects_garbage() {
        assert!(parse_command(&args("scroll --at nope"), &default_flags()).is_err());
        assert!(parse_command(&args("scroll --at 1"), &default_flags()).is_err());
    }

    #[test]
    fn test_scroll_frame_index() {
        let cmd = parse_command(&args("scroll down 700 --frame 2"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["frame"], 2);
    }

    #[test]
    fn test_scroll_frame_rejects_non_integer() {
        assert!(parse_command(&args("scroll --frame two"), &default_flags()).is_err());
    }

    #[test]
    fn test_scroll_selector_before_positional() {
        let cmd =
            parse_command(&args("scroll --selector .panel down 400"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["direction"], "down");
        assert_eq!(cmd["amount"], 400);
        assert_eq!(cmd["selector"], ".panel");
    }

    #[test]
    fn test_scroll_until_selector() {
        let cmd = parse_command(&args("scroll down --until #target"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["direction"], "down");
        assert_eq!(cmd["until"], "#target");
        // No amount: the daemon steps by most of a viewport.
        assert!(cmd.get("amount").is_none());
        assert!(cmd.get("timeout_ms").is_none());
    }

    #[test]
    fn test_scroll_until_defaults_direction_and_takes_limits() {
        let cmd = parse_command(
            &args("scroll --until @e12 --max-steps 10 --timeout 40000"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["direction"], "down");
        assert_eq!(cmd["until"], "@e12");
        assert_eq!(cmd["maxSteps"], 10);
        assert_eq!(cmd["timeout"], 40000);
        assert_eq!(cmd["timeout_ms"], 50000);
    }

    #[test]
    fn test_scroll_until_text_maps_to_text_prefix() {
        let cmd =
            parse_command(&args("scroll up 500 --until-text Footer"), &default_flags()).unwrap();
        assert_eq!(cmd["direction"], "up");
        assert_eq!(cmd["amount"], 500);
        assert_eq!(cmd["until"], "text=Footer");
    }

    #[test]
    fn test_scroll_until_rejects_bad_input() {
        assert!(parse_command(&args("scroll down --until"), &default_flags()).is_err());
        assert!(parse_command(&args("scroll --until x --max-steps 0"), &default_flags()).is_err());
        assert!(parse_command(&args("scroll --until x --timeout soon"), &default_flags()).is_err());
        // The limits mean nothing without a target.
        assert!(parse_command(&args("scroll down --max-steps 5"), &default_flags()).is_err());
    }

    #[test]
    fn test_scroll_selector_only() {
        let cmd = parse_command(&args("scroll --selector .content"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "scroll");
        assert_eq!(cmd["direction"], "down");
        assert_eq!(cmd["amount"], 300);
        assert_eq!(cmd["selector"], ".content");
    }

    #[test]
    fn test_scroll_selector_missing_value() {
        let result = parse_command(&args("scroll down 500 --selector"), &default_flags());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ParseError::MissingArguments { .. }
        ));
    }

    // === Inspect / CDP URL ===

    #[test]
    fn test_inspect() {
        let cmd = parse_command(&args("inspect"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "inspect");
    }

    #[test]
    fn test_get_cdp_url() {
        let cmd = parse_command(&args("get cdp-url"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "cdp_url");
    }

    // === Batch Tests ===

    #[test]
    fn test_batch_default() {
        let cmd = parse_command(&args("batch"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "batch");
        assert_eq!(cmd["bail"], false);
    }

    #[test]
    fn test_batch_with_bail() {
        let cmd = parse_command(&args("batch --bail"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "batch");
        assert_eq!(cmd["bail"], true);
    }

    #[test]
    fn test_batch_with_args() {
        let cmd_args = vec![
            "batch".to_string(),
            "open https://example.com".to_string(),
            "screenshot".to_string(),
        ];
        let cmd = parse_command(&cmd_args, &default_flags()).unwrap();
        assert_eq!(cmd["action"], "batch");
        assert_eq!(cmd["bail"], false);
        let commands = cmd["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0], "open https://example.com");
        assert_eq!(commands[1], "screenshot");
    }

    #[test]
    fn test_batch_with_args_and_bail() {
        let cmd_args = vec![
            "batch".to_string(),
            "--bail".to_string(),
            "open https://example.com".to_string(),
            "screenshot".to_string(),
        ];
        let cmd = parse_command(&cmd_args, &default_flags()).unwrap();
        assert_eq!(cmd["action"], "batch");
        assert_eq!(cmd["bail"], true);
        let commands = cmd["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 2);
    }

    #[test]
    fn test_batch_no_args_no_commands_field() {
        let cmd = parse_command(&args("batch"), &default_flags()).unwrap();
        assert!(cmd.get("commands").is_none());
    }

    // === parse_find: no action verb = locate only (#354) ===

    #[test]
    fn test_find_role_flag_in_verb_slot_locates_with_the_flag() {
        let cmd = parse_command(&args("find role button --name Submit"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "getbyrole");
        assert_eq!(cmd["subaction"], "locate");
        assert_eq!(cmd["name"], "Submit");
    }

    #[test]
    fn test_find_text_exact_without_verb_locates_exactly() {
        let cmd = parse_command(&args("find text 请求编入索引 --exact"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "getbytext");
        assert_eq!(cmd["subaction"], "locate");
        assert_eq!(cmd["exact"], true);
    }

    #[test]
    fn test_find_nth_default_subaction_is_locate() {
        let cmd = parse_command(&args("find nth 2 .card"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "nth");
        assert_eq!(cmd["subaction"], "locate");
    }

    #[test]
    fn test_find_role_with_action_still_works() {
        let cmd = parse_command(
            &args("find role button click --name Submit"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "getbyrole");
        assert_eq!(cmd["subaction"], "click");
        assert_eq!(cmd["name"], "Submit");
    }

    #[test]
    fn test_find_default_subaction_is_locate_not_click() {
        // "Find it" must not silently become "click it" (#354).
        let cmd = parse_command(&args("find role button"), &default_flags()).unwrap();
        assert_eq!(cmd["subaction"], "locate");
        let cmd = parse_command(&args("find text 请求编入索引"), &default_flags()).unwrap();
        assert_eq!(cmd["subaction"], "locate");
    }

    // === wait --gone / --hidden ===

    #[test]
    fn test_wait_selector_default_visible() {
        let cmd = parse_command(&args("wait .toast"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "wait");
        assert_eq!(cmd["selector"], ".toast");
        assert!(cmd.get("state").is_none(), "default state stays implicit");
    }

    #[test]
    fn test_wait_selector_gone_sets_detached_state() {
        let cmd = parse_command(&args("wait .toast --gone"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], ".toast");
        assert_eq!(cmd["state"], "detached");
    }

    #[test]
    fn test_wait_selector_hidden_sets_hidden_state() {
        let cmd = parse_command(&args("wait .toast --hidden"), &default_flags()).unwrap();
        assert_eq!(cmd["state"], "hidden");
    }

    #[test]
    fn test_wait_gone_with_timeout() {
        let cmd =
            parse_command(&args("wait .modal --gone --timeout 2000"), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], ".modal");
        assert_eq!(cmd["state"], "detached");
        assert_eq!(cmd["timeout"], 2000);
    }

    #[test]
    fn test_wait_numeric_timeout_still_works() {
        // `wait 500` keeps meaning "sleep 500ms", not "wait for selector 500"
        let cmd = parse_command(&args("wait 500"), &default_flags()).unwrap();
        assert_eq!(cmd["timeout"], 500);
        assert!(cmd.get("selector").is_none());
    }

    /// A lone argument used to become the selector with empty text, so
    /// `type "12491249"` reported "selector matched nothing" and sent the
    /// reader hunting for a label that never existed (#280).
    #[test]
    fn type_with_only_one_argument_is_a_usage_error_not_a_selector_miss() {
        let err = parse_command(&["type".into(), "12491249".into()], &default_flags())
            .expect_err("one argument cannot be both target and text");
        let msg = format!("{err:?}");
        assert!(msg.contains("12491249"), "{msg}");
        assert!(
            msg.contains("--focused"),
            "must offer the no-selector form: {msg}"
        );
        assert!(!msg.contains("matched nothing"), "{msg}");
    }

    /// Two arguments stay the ordinary shape.
    #[test]
    fn type_with_a_target_and_text_still_parses() {
        let cmd = parse_command(
            &["type".into(), "#q".into(), "hello".into()],
            &default_flags(),
        )
        .expect("selector + text");
        assert_eq!(cmd["selector"], "#q");
        assert_eq!(cmd["text"], "hello");
    }

    #[test]
    fn auth_login_no_navigate_may_come_before_the_name() {
        for line in [
            "auth login github --no-navigate",
            "auth login --no-navigate github",
        ] {
            let cmd = parse_command(&args(line), &default_flags()).unwrap();
            assert_eq!(cmd["name"], "github", "{line}");
            assert_eq!(cmd["noNavigate"], true, "{line}");
        }
        let cmd = parse_command(&args("auth login github"), &default_flags()).unwrap();
        assert_eq!(cmd["noNavigate"], false);
    }

    #[test]
    fn fill_from_env_reads_the_variable_and_marks_it_secret() {
        let _guard = crate::test_utils::EnvGuard::new(&["CU_TEST_FILL_PW"]);
        _guard.set("CU_TEST_FILL_PW", "s3cret value");
        let cmd = parse_command(
            &args("fill @e3 --from-env CU_TEST_FILL_PW"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["value"], "s3cret value");
        assert_eq!(cmd["secret"], true);
        // Read once, then gone: a daemon started by this command cannot inherit it.
        assert!(std::env::var("CU_TEST_FILL_PW").is_err());
        let err = parse_command(
            &args("fill @e3 --from-env CU_TEST_FILL_PW"),
            &default_flags(),
        )
        .unwrap_err();
        assert!(format!("{err:?}").contains("is not set"));
    }

    #[test]
    fn commands_agents_guess_point_to_the_real_one() {
        let msg = ParseError::UnknownCommand {
            command: "js".into(),
        }
        .format();
        assert!(msg.contains("chrome-use eval"), "{msg}");
        let msg = ParseError::UnknownCommand {
            command: "requests".into(),
        }
        .format();
        assert!(msg.contains("network requests"), "{msg}");
    }

    #[test]
    fn addinitscript_has_a_cli_form() {
        let cmd = parse_command(&args("addinitscript window.__x = 1"), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "addinitscript");
        assert_eq!(cmd["script"], "window.__x = 1");
    }
    #[test]
    fn clipboard_permission_is_an_explicit_fill_or_value_flag() {
        let flags = default_flags();
        for args in [
            vec![
                "fill",
                "#editor",
                "replacement",
                "--allow-clipboard-fallback",
            ],
            vec!["get", "value", "#editor", "--allow-clipboard-fallback"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_string).collect();
            let cleaned = crate::flags::clean_args(&args);
            assert!(cleaned.iter().any(|a| a == "--allow-clipboard-fallback"));
            let cmd = parse_command(&cleaned, &flags).unwrap();
            assert_eq!(cmd["allowClipboardFallback"], true);
            if cmd["action"] == "fill" {
                assert_eq!(cmd["value"], "replacement");
            }
        }
        for args in [
            vec!["click", "#button", "--allow-clipboard-fallback"],
            vec!["get", "text", "#editor", "--allow-clipboard-fallback"],
            vec![
                "fill",
                "#editor",
                "replacement",
                "--allow-clipboard-fallback=true",
            ],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_string).collect();
            assert!(parse_command(&args, &flags).is_err(), "{args:?}");
        }
    }
    #[test]
    fn clipboard_permission_survives_batch_step_parsing() {
        let flags = default_flags();
        for words in [
            vec![
                "fill",
                "#editor",
                "replacement",
                "--allow-clipboard-fallback",
            ],
            vec!["get", "value", "#editor", "--allow-clipboard-fallback"],
        ] {
            let args = words.into_iter().map(str::to_string).collect::<Vec<_>>();
            let command = parse_batch_step(&args, &flags).unwrap();
            assert_eq!(command["allowClipboardFallback"], true, "{command}");
        }
    }

    #[test]
    fn clipboard_permission_flag_rejects_a_trailing_false_value() {
        let args = [
            "fill",
            "#editor",
            "replacement",
            "--allow-clipboard-fallback",
            "false",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        assert!(
            parse_command(&args, &default_flags()).is_err(),
            "explicit false must not enable clipboard access"
        );
    }
    #[test]
    fn clipboard_flag_text_and_end_of_options_remain_literal_data() {
        for args in [
            vec!["fill", "#editor", "--allow-clipboard-fallback"],
            vec!["fill", "#editor", "--", "--allow-clipboard-fallback"],
            vec![
                "fill",
                "#editor",
                "prefix",
                "--",
                "--allow-clipboard-fallback",
            ],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_string).collect();
            let cleaned = crate::flags::clean_args(&args);
            for cmd in [
                parse_command(&cleaned, &default_flags()).unwrap(),
                parse_batch_step(&args, &default_flags()).unwrap(),
            ] {
                assert!(
                    cmd["value"]
                        .as_str()
                        .unwrap()
                        .ends_with("--allow-clipboard-fallback"),
                    "{cmd}"
                );
                assert_ne!(cmd["allowClipboardFallback"], true, "{cmd}");
            }
        }
    }
    #[test]
    fn editor_end_of_options_keeps_mode_names_as_text() {
        let args: Vec<String> = ["fill", "#editor", "--", "--file"]
            .into_iter()
            .map(str::to_string)
            .collect();
        for cmd in [
            parse_command(&crate::flags::clean_args(&args), &default_flags()).unwrap(),
            parse_batch_step(&args, &default_flags()).unwrap(),
        ] {
            assert_eq!(cmd["value"], "--file");
            assert_ne!(cmd["allowClipboardFallback"], true);
        }
    }
    #[test]
    fn window_new_refuses_explicit_urls_in_direct_and_batch_parsers() {
        let plain = parse_command(&args("window new"), &default_flags()).unwrap();
        assert_eq!(plain["action"], "window_new");
        assert!(plain.get("url").is_none());
        for url in [
            "https://destination.test/",
            "javascript:void(0)",
            "about:blank",
        ] {
            let input = args(&format!("window new {url}"));
            for result in [
                parse_command(&input, &default_flags()),
                parse_batch_step(&input, &default_flags()),
            ] {
                let error = result.unwrap_err().format();
                assert!(error.contains("takes no URL"), "{error}");
                assert!(error.contains("tab new"), "{error}");
            }
        }
    }

    #[test]
    fn focus_recovery_permission_is_stamped_only_on_explicit_requests() {
        let mut flags = default_flags();
        let words = vec!["click".to_string(), "@e1".to_string()];
        assert!(parse_command(&words, &flags)
            .unwrap()
            .get("allowFocusRecovery")
            .is_none());
        flags.allow_focus_recovery = true;
        assert_eq!(
            parse_command(&words, &flags).unwrap()["allowFocusRecovery"],
            true
        );
        flags.allow_focus_recovery = false;
        assert!(parse_command(&words, &flags)
            .unwrap()
            .get("allowFocusRecovery")
            .is_none());
    }

    #[test]
    fn test_download_and_download_url_timeout_flag() {
        let dl = parse_command(
            &args("download #dl ./video.mp4 --timeout 300000"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(dl["action"], "download");
        assert_eq!(dl["selector"], "#dl");
        assert_eq!(dl["path"], "./video.mp4");
        assert_eq!(dl["timeout"], 300_000);

        let dl_eq = parse_command(
            &args("download --timeout=120000 @e5 ./out.bin"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(dl_eq["selector"], "@e5");
        assert_eq!(dl_eq["path"], "./out.bin");
        assert_eq!(dl_eq["timeout"], 120_000);

        assert!(
            parse_command(&args("download #dl ./a.bin --timeout 0"), &default_flags()).is_err()
        );

        let url_dl = parse_command(
            &args("download-url https://example.com/v.mp4 ./v.mp4 --timeout 240000"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(url_dl["action"], "download_url");
        assert_eq!(url_dl["url"], "https://example.com/v.mp4");
        assert_eq!(url_dl["path"], "./v.mp4");
        assert_eq!(url_dl["timeout"], 240_000);

        // End-of-options `--` preserves `--`-prefixed destination paths.
        let dash_dl_args = crate::flags::clean_args(&args("download @e5 -- --report.pdf"));
        let dash_dl = parse_command(&dash_dl_args, &default_flags()).unwrap();
        assert_eq!(dash_dl["action"], "download");
        assert_eq!(dash_dl["selector"], "@e5");
        assert_eq!(dash_dl["path"], "--report.pdf");

        let dash_url_args = crate::flags::clean_args(&args(
            "download-url https://example.com/r.pdf --timeout 60000 -- --report.pdf",
        ));
        let dash_url = parse_command(&dash_url_args, &default_flags()).unwrap();
        assert_eq!(dash_url["action"], "download_url");
        assert_eq!(dash_url["path"], "--report.pdf");
        assert_eq!(dash_url["timeout"], 60_000);
    }

    #[test]
    fn test_network_ws_and_sse_parsing() {
        let ws_start = parse_command(
            &args("network ws start --url wss://chatgpt.com/ws"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(ws_start["action"], "ws_start");
        assert_eq!(ws_start["url"], "wss://chatgpt.com/ws");

        let ws_read = parse_command(
            &args("network ws read --cursor 5 --limit 20 --url chatgpt"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(ws_read["action"], "ws_read");
        assert_eq!(ws_read["cursor"], 5);
        assert_eq!(ws_read["limit"], 20);
        assert_eq!(ws_read["url"], "chatgpt");

        let ws_stop = parse_command(&args("network ws stop --cursor=9"), &default_flags()).unwrap();
        assert_eq!(ws_stop["action"], "ws_stop");
        assert_eq!(ws_stop["cursor"], 9);

        let sse_start = parse_command(
            &args("network sse start --url backend-api/f/conversation"),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(sse_start["action"], "sse_start");
        assert_eq!(sse_start["url"], "backend-api/f/conversation");

        let sse_read =
            parse_command(&args("network sse read --cursor 1"), &default_flags()).unwrap();
        assert_eq!(sse_read["action"], "sse_read");
        assert_eq!(sse_read["cursor"], 1);

        let sse_stop = parse_command(&args("network sse stop"), &default_flags()).unwrap();
        assert_eq!(sse_stop["action"], "sse_stop");
    }
}
