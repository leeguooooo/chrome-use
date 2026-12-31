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
//! before the login, or a script put into the page earlier.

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
    /// Not yet seen to be off the page. A settled record is kept, because
    /// Back can bring the same document, and the value, back.
    pub open: bool,
}

#[derive(Default)]
pub struct LoginGuard {
    records: Vec<FilledSecret>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    Yes,
    No,
    /// The page did not answer: treated as still there.
    Unknown,
}

impl LoginGuard {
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

    #[cfg(all(test, feature = "e2e-tests"))]
    pub fn clear(&mut self) {
        self.records.clear();
    }
}

/// What a refused command would have read.
fn scope_of(action: &str, cmd: &Value) -> Option<Scope> {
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
        | "screenshot"
        | "diff_screenshot"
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
        // They reach every tab of the session, or record what follows.
        "cdp_url" | "inspect" | "request_detail" | "responsebody" | "har_stop" | "ws_read"
        | "sse_read" | "trace_start" | "trace_stop" | "recording_start" | "recording_restart"
        | "video_start" | "screencast_start" => Some(Scope::Session),
        _ => None,
    }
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
    for mut record in std::mem::take(&mut guard.records) {
        // A tab this session no longer has took the field with it.
        let Some(page) = pages.iter().find(|p| p.target_id == record.target_id) else {
            continue;
        };
        let session = record.frame_session.as_deref().unwrap_or(&page.session_id);
        record.open = still_held(&mgr.client, session, &record).await != Held::No;
        kept.push(record);
    }
    guard.records = kept;
}

/// The refusal for `action` on the tab `target`, if a typed secret is still
/// there. Call [`refresh`] first.
pub fn refusal(
    guard: &LoginGuard,
    action: &str,
    cmd: &Value,
    target: Option<&str>,
) -> Option<String> {
    let scope = scope_of(action, cmd)?;
    let held = guard
        .records
        .iter()
        .any(|r| r.open && (scope == Scope::Session || target.is_none_or(|t| t == r.target_id)));
    held.then(|| {
        format!(
            "login_guard: `{action}` is refused while a password from the vault is still in the \
             login page: it could read the password back. `snapshot -i`, `click`, `fill` and \
             `wait` still work. This ends by itself once the page is left. If the site did not \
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

async fn still_held(client: &CdpClient, session: &str, record: &FilledSecret) -> Held {
    if let Some(loader) = &record.loader_id {
        match loader_id(client, session, record.frame_id.as_deref()).await {
            Ok(Some(now)) if now == *loader => {}
            // Another document, or the frame is not there any more.
            Ok(_) => return Held::No,
            Err(e) => return from_error(&e),
        }
    }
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
            None => return Held::Unknown,
        },
        Err(e) => return from_error(&e),
    };
    let read = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": object,
                "functionDeclaration":
                    "function() { return this.isConnected && (this.value || this.textContent || '') !== ''; }",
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
        Ok(r) => match r["result"]["value"].as_bool() {
            Some(false) => Held::No,
            Some(true) => Held::Yes,
            None => Held::Unknown,
        },
        Err(e) => from_error(&e),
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
            open,
        }
    }

    #[test]
    fn refuses_readers_on_the_login_tab_only() {
        let mut guard = LoginGuard::default();
        guard.add(record("T1", true));
        for action in [
            "evaluate",
            "screenshot",
            "content",
            "site",
            "extract",
            "pdf",
        ] {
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
