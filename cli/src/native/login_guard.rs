//! Keeps a password that a vault login (`auth login --bwu` / `--1password`)
//! typed into a page away from the commands that could read it back.
//!
//! From the moment the value is typed until it is off the page (the page was
//! left, or the field is gone or empty), this session refuses page scripts,
//! screenshots and raw reads on that tab, and does not record the bodies of
//! the requests sent meanwhile. The fields are held by `backendNodeId`:
//! nothing is written into the page, and the page is only read.
//!
//! Limits: the record lives in this daemon. It does not cover another session
//! that takes the tab over, a daemon that was restarted, a debugger attached
//! before the login, or a script put into the page earlier. Selectors on the
//! `value` attribute are recognised by their text.

use serde_json::{json, Value};

use super::browser::BrowserManager;
use super::cdp::client::CdpClient;

/// Stands in for a request body sent while a login was on the page.
pub const WITHHELD_BODY: &str = "<withheld: sent during a vault login>";

const GROUP: &str = "chrome-use-login-guard";
/// Records kept per session; the oldest settled one goes first.
const MAX_RECORDS: usize = 32;

/// One field a vault login typed a secret into.
#[derive(Clone, Debug)]
pub struct FilledSecret {
    pub target_id: String,
    /// The out-of-process frame's session; `None`: the tab's own.
    pub frame_session: Option<String>,
    /// The child frame; `None`: the session's root document.
    pub frame_id: Option<String>,
    /// The document it was typed into. `None` when it could not be read:
    /// then only the element itself decides.
    pub loader_id: Option<String>,
    pub node: i64,
    /// A one-time code: gone in seconds, so it may be read, but it is kept out
    /// of recorded requests like the password.
    pub code: bool,
    /// Not yet seen to be off the page. A settled record is kept, because
    /// Back can bring the same document, and the value, back.
    pub open: bool,
    /// The value may be readable on screen: the field is not a visible
    /// password field, or the page shows the value elsewhere too.
    pub shown: bool,
    /// The document it was typed into is still loaded. A page that replaced
    /// its form may still send the password from its own script.
    pub document: bool,
}

#[derive(Default)]
pub struct LoginGuard {
    records: Vec<FilledSecret>,
    /// Documents this session ran its own code in: (target, loader).
    scripted: Vec<(String, Option<String>)>,
    /// This session answers requests itself or adds code to new pages: what
    /// a page shows is not proof of what the site sent.
    rewrites: bool,
    /// Events queued before the page was seen to be replaced are being read.
    pub draining: bool,
}

tokio::task_local! {
    /// `fill` is checking its own value after an interrupted write; the value
    /// is compared, never returned. Scoped to that read, so a command that is
    /// cancelled in the middle cannot leave the guard lifted.
    pub static READING_BACK: bool;
}

/// What the page shows of one record.
struct Seen {
    held: Held,
    shown: bool,
    document: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    Yes,
    No,
    /// The page did not answer: treated as still there.
    Unknown,
}

/// Whether `action` puts code or content of the caller's into the page.
pub fn plants(action: &str, cmd: &Value) -> bool {
    match action {
        "navigate" | "tab_new" | "window_new" => cmd["url"].as_str().is_some_and(is_script_url),
        "evaluate" | "eval" | "evalhandle" | "waitforfunction" | "site" | "site_analyze"
        | "addscript" | "addstyle" | "expose" | "setcontent" | "inspect" | "cdp_url" | "route"
        | "addinitscript" => true,
        "wait" => cmd.get("function").is_some() || cmd.get("fn").is_some(),
        _ => false,
    }
}

/// Why a page is not good enough to type a vault password into.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Prepared {
    /// Code of the caller's ran in this document: a fresh one is clean.
    Scripted,
    /// This session changes every page it loads.
    Rewritten,
}

impl LoginGuard {
    /// This session adds its own code to every page it opens.
    pub fn rewrites_pages(&mut self) {
        self.rewrites = true;
    }

    /// Remember that `action` is about to put the caller's code into a page.
    pub fn note(
        &mut self,
        action: &str,
        cmd: &Value,
        target: Option<&str>,
        loader: Option<String>,
    ) {
        self.rewrites |= matches!(action, "route" | "addinitscript");
        if let (true, Some(target)) = (plants(action, cmd), target) {
            let entry = (target.to_string(), loader);
            if !self.scripted.contains(&entry) {
                self.scripted.push(entry);
            }
        }
    }

    /// Whether this session could have prepared the document `loader` of the
    /// tab `target` to catch what is typed into it.
    pub fn prepared(&self, target: &str, loader: Option<&str>) -> Option<Prepared> {
        if self.rewrites {
            return Some(Prepared::Rewritten);
        }
        self.scripted
            .iter()
            .any(|(t, l)| {
                t == target && (l.is_none() || loader.is_none() || l.as_deref() == loader)
            })
            .then_some(Prepared::Scripted)
    }

    pub fn add(&mut self, record: FilledSecret) {
        if self.records.len() >= MAX_RECORDS {
            let i = self.records.iter().position(|r| !r.open).unwrap_or(0);
            self.records.remove(i);
        }
        self.records.push(record);
    }

    /// Whether some typed value was not yet seen to be off its page.
    pub fn open(&self) -> bool {
        self.records.iter().any(|r| r.open)
    }

    /// Whether a request sent now may carry a typed password: until the
    /// document it was typed into is replaced, not only while the field is
    /// there.
    pub fn withholds_bodies(&self) -> bool {
        self.draining || self.records.iter().any(|r| r.open || r.document)
    }

    /// The refusal for a picture of the tab `target` while a typed password
    /// can be read on it. Dots in a password field are fine. Call [`refresh`]
    /// first.
    pub fn picture_refusal(&self, target: Option<&str>) -> Option<String> {
        self.records
            .iter()
            .any(|r| r.open && r.shown && target.is_none_or(|t| t == r.target_id))
            .then(|| {
                "login_guard: no picture is taken while the page may show the password from the \
                 vault in plain text. Hide it again (the field's show/hide button), empty the \
                 field (`clear <ref>`) or `reload` first."
                    .to_string()
            })
    }

    #[cfg(all(test, feature = "e2e-tests"))]
    pub fn clear(&mut self) {
        self.records.clear();
    }
}

/// What a refused command would have read.
fn scope_of(action: &str, cmd: &Value) -> Option<Scope> {
    if cmd["revealValues"] == true || (!action.starts_with("auth_") && selects_by_value(cmd)) {
        return Some(Scope::Tab);
    }
    match action {
        // They read or draw the current page, or run code in it.
        "evaluate"
        | "eval"
        | "evalhandle"
        | "waitforfunction"
        | "site"
        | "site_analyze"
        | "addscript"
        | "addinitscript"
        | "addstyle"
        | "setcontent"
        | "expose"
        | "content"
        | "innerhtml"
        | "extract"
        | "a11y"
        | "react_tree"
        | "react_inspect"
        | "react_renders_start"
        | "react_renders_stop"
        | "react_suspense"
        | "canvas_capture"
        | "select_text"
        | "pdf"
        | "clipboard" => Some(Scope::Tab),
        "getattribute"
            if cmd["attribute"]
                .as_str()
                .is_some_and(|a| a.trim().eq_ignore_ascii_case("value")) =>
        {
            Some(Scope::Tab)
        }
        "wait" if cmd.get("function").is_some() || cmd.get("fn").is_some() => Some(Scope::Tab),
        // An assertion tells the value too, one guess at a time.
        "expect"
            if cmd["kind"] == "value"
                || (cmd["kind"] == "attr"
                    && cmd["attr"]
                        .as_str()
                        .is_some_and(|a| a.trim().eq_ignore_ascii_case("value"))) =>
        {
            Some(Scope::Tab)
        }
        "navigate" | "tab_new" | "window_new" if cmd["url"].as_str().is_some_and(is_script_url) => {
            Some(Scope::Session)
        }
        // A field switched to plain text can be copied, then pasted elsewhere.
        "press" | "keyboard" | "keydown" if copies(cmd) => Some(Scope::Tab),
        // They reach every tab of the session, or record what follows.
        "cdp_url" | "inspect" | "tab_inspect" | "extension_call" | "request_detail"
        | "responsebody" | "har_stop" | "ws_read" | "sse_read" | "trace_start" | "trace_stop"
        | "recording_start" | "recording_restart" | "video_start" | "screencast_start" => {
            Some(Scope::Session)
        }
        _ => None,
    }
}

/// A selector on the `value` attribute answers one guess at a time where a
/// framework copies what was typed into it (React's controlled inputs).
/// Escapes in an attribute selector could spell the same name.
fn selects_by_value(cmd: &Value) -> bool {
    match cmd {
        Value::String(s) => {
            let s: String = s
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            ["[value", "|value", "@value", "@*", "attribute::"]
                .iter()
                .any(|p| s.contains(p))
                || (s.contains('[') && (s.contains('\\') || s.contains("/*")))
        }
        Value::Array(all) => all.iter().any(selects_by_value),
        Value::Object(map) => map
            .iter()
            // What is typed, shown or opened, not where.
            .filter(|(k, _)| !matches!(k.as_str(), "value" | "text" | "url" | "id" | "action"))
            .any(|(_, v)| selects_by_value(v)),
        _ => false,
    }
}

/// Browsers drop control characters and leading blanks before the scheme.
fn is_script_url(url: &str) -> bool {
    let scheme: String = url
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .take(11)
        .collect();
    scheme.eq_ignore_ascii_case("javascript:")
}

/// Copy and cut chords, however the key is spelled.
fn copies(cmd: &Value) -> bool {
    ["key", "keys", "text"]
        .iter()
        .filter_map(|k| cmd[*k].as_str())
        .any(|k| {
            let k = k.to_ascii_lowercase();
            let (mods, key) = k.rsplit_once('+').unwrap_or(("", &k));
            let chord = ["control", "ctrl", "meta", "cmd", "command", "mod"]
                .iter()
                .any(|m| mods.contains(m));
            chord && matches!(key.trim(), "c" | "x" | "insert" | "keyc" | "keyx")
        })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scope {
    Tab,
    Session,
}

/// Whether `action` is one the guard may refuse.
pub fn guards(action: &str, cmd: &Value) -> bool {
    scope_of(action, cmd).is_some()
}

/// Look at the pages again and settle the records whose value is gone.
pub async fn refresh(guard: &mut LoginGuard, mgr: &BrowserManager) {
    let pages = mgr.pages_list();
    let mut kept = Vec::with_capacity(guard.records.len());
    // Replaced only at the end: cancelled in between, nothing is forgotten.
    for mut record in guard.records.clone() {
        // A tab this session no longer has took the field with it.
        let Some(page) = pages.iter().find(|p| p.target_id == record.target_id) else {
            continue;
        };
        let session = record.frame_session.as_deref().unwrap_or(&page.session_id);
        let seen = look(&mgr.client, session, &record).await;
        record.open = !record.code && seen.held != Held::No;
        record.shown = seen.shown;
        record.document = seen.document;
        kept.push(record);
    }
    guard.records = kept;
    // Recordings and the live view started before the login skip frames.
    mgr.client.hold_frames(guard.open());
}

/// The refusal for `action` on the tab `target`, if a typed secret is still
/// there. Call [`refresh`] first.
pub fn refusal(
    guard: &LoginGuard,
    action: &str,
    cmd: &Value,
    target: Option<&str>,
) -> Option<String> {
    if READING_BACK.try_with(|v| *v).unwrap_or(false) {
        return None;
    }
    let scope = scope_of(action, cmd)?;
    let held = guard
        .records
        .iter()
        .any(|r| r.open && (scope == Scope::Session || target.is_none_or(|t| t == r.target_id)));
    held.then(|| {
        format!(
            "login_guard: `{action}` is refused while a password from the vault is still in the \
             login page: it could read the password back. `snapshot -i`, `click`, `fill` and \
             `wait` still work, with refs or selectors that do not name the \
             `value` attribute. This ends by itself once the page is left. If the site did not \
             accept the login, empty the password field (`clear <ref>`) or `reload` first."
        )
    })
}

/// The document a secret is about to be typed into.
pub async fn loader_id(
    client: &CdpClient,
    session: &str,
    frame_id: Option<&str>,
) -> Result<Option<String>, String> {
    let tree = client
        .send_command_no_params("Page.getFrameTree", Some(session))
        .await?;
    Ok(tree
        .get("frameTree")
        .and_then(|root| loader_in(root, frame_id)))
}

fn loader_in(tree: &Value, frame_id: Option<&str>) -> Option<String> {
    let frame = tree.get("frame")?;
    if frame_id.is_none_or(|id| frame["id"].as_str() == Some(id)) {
        return frame["loaderId"].as_str().map(str::to_string);
    }
    tree.get("childFrames")?
        .as_array()?
        .iter()
        .find_map(|child| loader_in(child, frame_id))
}

async fn look(client: &CdpClient, session: &str, record: &FilledSecret) -> Seen {
    if let Some(loader) = &record.loader_id {
        let held = match loader_id(client, session, record.frame_id.as_deref()).await {
            Ok(Some(now)) if now == *loader => Held::Yes,
            // Another document, or the frame is not there any more.
            Ok(_) => Held::No,
            Err(e) => from_error(&e),
        };
        if held != Held::Yes {
            return Seen {
                held,
                shown: true,
                document: held != Held::No,
            };
        }
    }
    let (held, shown) = field(client, session, record).await;
    Seen {
        held,
        shown,
        document: record.loader_id.is_some() || held != Held::No,
    }
}

/// Whether the field still holds its value, and whether it can be read on
/// screen. Runs in the document [`look`] found to be the same.
const FIELD: &str = "function() {
  const v = this.value || this.textContent || '';
  if (!this.isConnected || v === '') return 'gone';
  if (this.type !== 'password' || !this.getClientRects().length) return 'shown';
  for (const e of document.querySelectorAll('input,textarea'))
    if (e !== this && e.type !== 'password' && e.value === v) return 'shown';
  return v.length > 3 && document.body.innerText.includes(v) ? 'shown' : 'masked';
}";

async fn field(client: &CdpClient, session: &str, record: &FilledSecret) -> (Held, bool) {
    let resolved = client
        .send_command(
            "DOM.resolveNode",
            Some(json!({ "backendNodeId": record.node, "objectGroup": GROUP })),
            Some(session),
        )
        .await;
    let object = match resolved {
        Ok(r) => match r["object"]["objectId"].as_str() {
            Some(id) => id.to_string(),
            None => return (Held::Unknown, true),
        },
        Err(e) => return (from_error(&e), true),
    };
    let read = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": object,
                "functionDeclaration": FIELD,
                "returnByValue": true,
            })),
            Some(session),
        )
        .await;
    let _ = client
        .send_command(
            "Runtime.releaseObjectGroup",
            Some(json!({ "objectGroup": GROUP })),
            Some(session),
        )
        .await;
    match read {
        Ok(r) => match r["result"]["value"].as_str() {
            Some("gone") => (Held::No, false),
            Some("masked") => (Held::Yes, false),
            Some(_) => (Held::Yes, true),
            None => (Held::Unknown, true),
        },
        Err(e) => (from_error(&e), true),
    }
}

/// Only an answer that says the element or its document is gone settles a
/// record; a blocked or dropped debugger does not.
fn from_error(e: &str) -> Held {
    const GONE: &[&str] = &[
        "No node with given id found",
        "No node found for given backend id",
        "Node with given id does not belong to the document",
        "Session with given id not found",
    ];
    if GONE.iter().any(|g| e.contains(g)) {
        Held::No
    } else {
        Held::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(target: &str, open: bool) -> FilledSecret {
        FilledSecret {
            target_id: target.into(),
            frame_session: None,
            frame_id: None,
            loader_id: Some("L1".into()),
            node: 7,
            code: false,
            open,
            shown: false,
            document: open,
        }
    }

    #[test]
    fn a_page_this_session_scripted_is_not_trusted() {
        let mut guard = LoginGuard::default();
        let l1 = || Some("L1".to_string());
        guard.note("snapshot", &json!({}), Some("T1"), l1());
        guard.note("wait", &json!({ "selector": "a" }), Some("T1"), l1());
        assert_eq!(guard.prepared("T1", Some("L1")), None);
        guard.note("evaluate", &json!({}), Some("T1"), l1());
        assert_eq!(guard.prepared("T1", Some("L1")), Some(Prepared::Scripted));
        // Reloaded, or another tab.
        assert_eq!(guard.prepared("T1", Some("L2")), None);
        assert_eq!(guard.prepared("T2", Some("L1")), None);
        // Not readable: not trusted.
        assert_eq!(guard.prepared("T1", None), Some(Prepared::Scripted));
        guard.note("route", &json!({}), None, None);
        assert_eq!(guard.prepared("T2", Some("L9")), Some(Prepared::Rewritten));
        assert!(plants(
            "navigate",
            &json!({ "url": " JavaScript:alert(1)" })
        ));
        assert!(!plants(
            "navigate",
            &json!({ "url": "https://example.com" })
        ));
    }

    #[test]
    fn refuses_readers_on_the_login_tab_only() {
        let mut guard = LoginGuard::default();
        guard.add(record("T1", true));
        for action in ["evaluate", "content", "site", "extract", "pdf"] {
            assert!(
                refusal(&guard, action, &json!({}), Some("T1")).is_some(),
                "{action}"
            );
            assert!(
                refusal(&guard, action, &json!({}), Some("T2")).is_none(),
                "{action}"
            );
        }
        // The session-wide ones, whichever tab is current.
        for action in ["request_detail", "har_stop", "cdp_url", "inspect"] {
            assert!(
                refusal(&guard, action, &json!({}), Some("T2")).is_some(),
                "{action}"
            );
        }
        for action in [
            "snapshot",
            "click",
            "fill",
            "clear",
            "reload",
            "auth_login_bwu",
            "close",
        ] {
            assert!(
                refusal(&guard, action, &json!({}), Some("T1")).is_none(),
                "{action}"
            );
        }
    }

    #[test]
    fn a_selector_cannot_guess_the_value() {
        for selector in [
            "input[value^='a']",
            "INPUT[ Value *= a ]",
            "[*|value]",
            "[\\76 alue^=a]",
            "[/**/value^=a]",
            "//input[starts-with(@value,'a')]",
            "//input[@*='a']",
        ] {
            for action in ["count", "isvisible", "wait", "click"] {
                let cmd = json!({ "action": action, "selector": selector });
                assert!(guards(action, &cmd), "{action} {selector}");
            }
            let nested = json!({ "steps": [{ "selector": selector }] });
            assert!(guards("click", &nested), "{selector}");
        }
        for cmd in [
            json!({ "selector": "input[type=password]" }),
            json!({ "selector": "[data-value='a']" }),
            json!({ "selector": "@e3", "value": "x[value=1]" }),
        ] {
            assert!(!guards("fill", &cmd), "{cmd}");
        }
        // A password may look like a selector.
        let login = json!({ "password": "[value" });
        assert!(!guards("auth_login_bwu", &login));
    }

    #[tokio::test]
    async fn reading_a_fill_back_lifts_the_guard_for_that_read_only() {
        let mut guard = LoginGuard::default();
        guard.add(record("T1", true));
        let cmd = json!({ "revealValues": true });
        let refused = || refusal(&guard, "inputvalue", &cmd, Some("T1")).is_some();
        assert!(!READING_BACK.scope(true, async { refused() }).await);
        // Cancelled in the middle of the read.
        let read = READING_BACK.scope(true, std::future::pending::<()>());
        let wait = std::time::Duration::from_millis(5);
        assert!(tokio::time::timeout(wait, read).await.is_err());
        assert!(refused());
    }

    #[test]
    fn a_picture_is_refused_only_while_the_value_can_be_read() {
        let mut guard = LoginGuard::default();
        guard.add(record("T1", true));
        assert!(guard.picture_refusal(Some("T1")).is_none());
        guard.records[0].shown = true;
        assert!(guard.picture_refusal(Some("T1")).is_some());
        assert!(guard.picture_refusal(None).is_some());
        assert!(guard.picture_refusal(Some("T2")).is_none());
        guard.records[0].open = false;
        assert!(guard.picture_refusal(Some("T1")).is_none());
    }

    #[test]
    fn bodies_are_withheld_until_the_document_is_replaced() {
        let mut guard = LoginGuard::default();
        guard.add(record("T1", true));
        guard.records[0].open = false;
        assert!(!guard.open() && guard.withholds_bodies());
        guard.records[0].document = false;
        assert!(!guard.withholds_bodies());
        guard.draining = true;
        assert!(guard.withholds_bodies());
    }

    #[test]
    fn ways_around_the_mask_are_refused() {
        for (action, cmd) in [
            ("inputvalue", json!({ "revealValues": true })),
            ("snapshot", json!({ "revealValues": true })),
            ("expect", json!({ "kind": "value" })),
            ("expect", json!({ "kind": "attr", "attr": "VALUE" })),
            ("press", json!({ "key": "Meta+c" })),
            ("press", json!({ "key": "Control+Shift+X" })),
            ("navigate", json!({ "url": " java\nscript:alert(1)" })),
        ] {
            assert!(guards(action, &cmd), "{action} {cmd}");
        }
        for (action, cmd) in [
            ("inputvalue", json!({ "revealValues": false })),
            ("snapshot", json!({})),
            ("expect", json!({ "kind": "text" })),
            ("expect", json!({ "kind": "attr", "attr": "href" })),
            ("press", json!({ "key": "Enter" })),
            ("press", json!({ "key": "c" })),
            (
                "navigate",
                json!({ "url": "https://example.com/javascript:" }),
            ),
        ] {
            assert!(!guards(action, &cmd), "{action} {cmd}");
        }
    }

    /// Commands the guard lets through, or refuses only for some arguments.
    /// Before adding one here: can it return, draw, store or copy the value of
    /// a field, or run code in the page? Then it belongs in [`scope_of`].
    const LET_THROUGH: &[&str] = &[
        // Pages, tabs and the session.
        "launch",
        "navigate",
        "url",
        "title",
        "close",
        "keep",
        "done",
        "upgrade_handoff",
        "stealth_status",
        "back",
        "forward",
        "reload",
        "tab_list",
        "tab_new",
        "tab_duplicate",
        "tab_switch",
        "tab_adopt",
        "tab_close",
        "window_new",
        "bringtofront",
        "current",
        "frame",
        "mainframe",
        "frames",
        "viewport",
        "useragent",
        "user_agent",
        "set_media",
        "emulatemedia",
        "timezone",
        "locale",
        "geolocation",
        "permissions",
        "device",
        "device_list",
        "headers",
        "offline",
        "credentials",
        "pause",
        "confirm",
        "deny",
        "extension_state",
        "renameGroup",
        "actions",
        "cf_status",
        "pushstate",
        // Each step is a command of its own and is checked again.
        "script",
        "do",
        // Page text and structure: field values are masked while a login is open.
        "read",
        "snapshot",
        "inputvalue",
        "gettext",
        "innertext",
        "getattribute",
        "isvisible",
        "isenabled",
        "ischecked",
        "count",
        "styles",
        "boundingbox",
        "getbyrole",
        "getbytext",
        "getbylabel",
        "getbyplaceholder",
        "getbyalttext",
        "getbytitle",
        "getbytestid",
        "nth",
        "find",
        "findfuzzy",
        "expect",
        "diagnose",
        "diff_snapshot",
        "diff_url",
        "vitals",
        "canvas_list",
        "console",
        "errors",
        // Input.
        "click",
        "dblclick",
        "fill",
        "type",
        "press",
        "pick",
        "hover",
        "scroll",
        "select",
        "check",
        "uncheck",
        "wait",
        "waitforurl",
        "waitforloadstate",
        "focus",
        "clear",
        "selectall",
        "scrollintoview",
        "dispatch",
        "highlight",
        "tap",
        "setvalue",
        "form_fill",
        "drag",
        "solve_slider",
        "multiselect",
        "upload",
        "dialog",
        "mouse",
        "keyboard",
        "wheel",
        "swipe",
        "input_mouse",
        "input_keyboard",
        "input_touch",
        "keydown",
        "keyup",
        "inserttext",
        "mousemove",
        "mousedown",
        "mouseup",
        "paste",
        "position_marker",
        // Pictures: checked where they are taken; streams and recordings skip
        // their frames ([`CdpClient::frames_held`]).
        "screenshot",
        "diff_screenshot",
        "recording_stop",
        "video_stop",
        "screencast_stop",
        "stream_enable",
        "stream_disable",
        "stream_status",
        // Network: bodies are withheld when they are recorded.
        "requests",
        "har_start",
        "ws_start",
        "ws_stop",
        "sse_start",
        "sse_stop",
        "route",
        "unroute",
        "download",
        "download_url",
        "downloads",
        "waitfordownload",
        // Stored data and accounts.
        "cookies_get",
        "cookies_set",
        "cookies_clear",
        "storage_get",
        "storage_set",
        "storage_clear",
        "state_save",
        "state_load",
        "state_list",
        "state_show",
        "state_clear",
        "state_clean",
        "state_rename",
        "credentials_set",
        "credentials_get",
        "credentials_delete",
        "credentials_list",
        "auth_save",
        "auth_login",
        "auth_login_bwu",
        "auth_login_keytomo",
        "auth_list",
        "auth_delete",
        "auth_show",
        "removeinitscript",
        "profiler_start",
        "profiler_stop",
        "teach_start",
        "teach_stop",
        "teach_status",
    ];

    /// A new command is let through by default, so it has to be sorted here.
    #[test]
    fn every_command_is_sorted() {
        let source = include_str!("actions.rs");
        let start = source.find("let attempt_result = match action {").unwrap();
        let body = &source[start..];
        let body = &body[..body.find("Not yet implemented: {}").unwrap()];
        let mut names = Vec::new();
        for line in body.lines() {
            // The arms of this match only, not of one inside an arm.
            let Some(arm) = line.strip_prefix("            ") else {
                continue;
            };
            if !arm.starts_with('"') && !arm.starts_with("| \"") {
                continue;
            }
            let arm = arm.split("=>").next().unwrap();
            names.extend(arm.split('"').skip(1).step_by(2).map(str::to_string));
        }
        assert!(names.len() > 150, "{}", names.len());
        let unsorted: Vec<&String> = names
            .iter()
            .filter(|n| !LET_THROUGH.contains(&n.as_str()) && !guards(n, &json!({})))
            .collect();
        assert!(unsorted.is_empty(), "sort these commands: {unsorted:?}");
        let both: Vec<&&str> = LET_THROUGH
            .iter()
            .filter(|n| guards(n, &json!({})) || !names.iter().any(|m| m == **n))
            .collect();
        assert!(both.is_empty(), "refused or unknown: {both:?}");
    }

    #[test]
    fn a_settled_record_refuses_nothing() {
        let mut guard = LoginGuard::default();
        guard.add(record("T1", false));
        assert!(!guard.open());
        assert!(refusal(&guard, "evaluate", &json!({}), Some("T1")).is_none());
    }

    #[test]
    fn only_the_value_attribute_is_refused() {
        assert!(guards("getattribute", &json!({ "attribute": "Value" })));
        assert!(!guards("getattribute", &json!({ "attribute": "href" })));
    }

    #[test]
    fn a_blocked_page_does_not_settle_a_record() {
        assert_eq!(
            from_error("Cannot access a chrome-extension:// URL"),
            Held::Unknown
        );
        assert_eq!(from_error("Detached while handling command"), Held::Unknown);
        assert_eq!(
            from_error("CDP error: No node with given id found"),
            Held::No
        );
    }

    #[test]
    fn finds_the_document_of_a_child_frame() {
        let tree = json!({
            "frame": { "id": "A", "loaderId": "1" },
            "childFrames": [{ "frame": { "id": "B", "loaderId": "2" } }]
        });
        assert_eq!(loader_in(&tree, None).as_deref(), Some("1"));
        assert_eq!(loader_in(&tree, Some("B")).as_deref(), Some("2"));
        assert_eq!(loader_in(&tree, Some("C")), None);
    }

    #[test]
    fn a_full_log_drops_a_settled_record_first() {
        let mut guard = LoginGuard::default();
        guard.add(record("T0", true));
        for _ in 1..MAX_RECORDS {
            guard.add(record("T1", false));
        }
        guard.add(record("T2", true));
        assert_eq!(guard.records.len(), MAX_RECORDS);
        assert!(guard.records.iter().any(|r| r.target_id == "T0"));
    }
}
