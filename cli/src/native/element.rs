use std::collections::HashMap;

use serde_json::{json, Value};

use super::adaptive::{self, ElementFingerprint};
use super::cdp::client::CdpClient;
use super::cdp::types::*;
use super::ref_hints::{self, RefRelocation, RelocationHow};

/// Identity and boundary of a semantic command. This task-local only affects
/// its internal selector; ordinary CSS and @ref operations keep their contract.
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticPin {
    pub session: String,
    pub scope: i64,
    pub target: i64,
    /// Refuse a target that is hidden. `nth` names its node by index and acts
    /// on it like a CSS selector would, visible or not.
    pub require_visible: bool,
}
tokio::task_local! { pub static SEMANTIC_PIN: SemanticPin; }
/// The selector that names the pinned node while a [`SEMANTIC_PIN`] is in
/// scope. Never queried in the page: the node is resolved by its id.
pub const PINNED_SELECTOR: &str = "[data-chrome-use-located='true']";
pub fn semantic_pin_active(selector: &str) -> bool {
    selector == PINNED_SELECTOR && SEMANTIC_PIN.try_with(|_| ()).is_ok()
}

/// Object group of the handles [`resolve_semantic_pin`] hands out.
pub const SEMANTIC_PIN_GROUP: &str = "chrome-use-semantic-locator";

/// Releases a CDP object group on every exit of the work it guards: an
/// explicit [`GroupRelease::release`] after the work, or, when the work's
/// future is dropped part-way (a cancelled command), a release spawned from
/// `Drop`. Holding a handle is invisible to the page, but it pins the object
/// (and whatever it references) until released or the document goes.
pub struct GroupRelease {
    client: std::sync::Arc<CdpClient>,
    session: String,
    group: String,
    armed: bool,
}

impl GroupRelease {
    pub fn new(client: std::sync::Arc<CdpClient>, session: &str, group: &str) -> Self {
        Self {
            client,
            session: session.to_string(),
            group: group.to_string(),
            armed: true,
        }
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub async fn release(mut self) {
        // Disarmed only once the release went through: cancelled before
        // that (say, waiting for the CDP writer), `Drop` releases instead.
        release_object_group(&self.client, &self.session, &self.group).await;
        self.armed = false;
    }
}

impl Drop for GroupRelease {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (client, session, group) = (
                self.client.clone(),
                self.session.clone(),
                self.group.clone(),
            );
            rt.spawn(async move { release_object_group(&client, &session, &group).await });
        }
    }
}

/// Run `work`, then release object `group` in `session`, whatever `work`
/// returned (and if it is cancelled, see [`GroupRelease`]).
pub async fn release_after<T>(
    client: std::sync::Arc<CdpClient>,
    session: &str,
    group: &str,
    work: impl std::future::Future<Output = T>,
) -> T {
    let guard = GroupRelease::new(client, session, group);
    let out = work.await;
    guard.release().await;
    out
}

pub async fn release_object_group(client: &CdpClient, session: &str, group: &str) {
    let _ = client
        .send_command(
            "Runtime.releaseObjectGroup",
            Some(json!({ "objectGroup": group })),
            Some(session),
        )
        .await;
}

/// Release the handles pinned commands resolved in `session`.
pub async fn release_semantic_pin_handles(client: &CdpClient, session: &str) {
    release_object_group(client, session, SEMANTIC_PIN_GROUP).await;
}

pub async fn resolve_semantic_pin(client: &CdpClient, session: &str) -> Result<String, String> {
    let pin = SEMANTIC_PIN
        .try_with(Clone::clone)
        .map_err(|_| "semantic identity missing")?;
    if pin.session != session {
        return Err("semantic target session changed; refusing dispatch".into());
    }
    let resolve = |backend| {
        client.send_command(
            "DOM.resolveNode",
            Some(json!({"backendNodeId":backend,"objectGroup":"chrome-use-semantic-locator"})),
            Some(session),
        )
    };
    let scope = resolve(pin.scope)
        .await
        .map_err(|_| "semantic scope identity changed; refusing dispatch")?;
    let target = resolve(pin.target)
        .await
        .map_err(|_| "semantic target identity changed; refusing dispatch")?;
    let scope_id = scope["object"]["objectId"]
        .as_str()
        .ok_or("semantic scope unavailable")?;
    let target_id = target["object"]["objectId"]
        .as_str()
        .ok_or("semantic target unavailable")?;
    let checked = client.send_command("Runtime.callFunctionOn",Some(json!({
        "objectId":scope_id,"functionDeclaration":"function(target,requireVisible){if(!this.isConnected || !target.isConnected || !this.contains(target))throw new Error('semantic target left scope');const r=target.getBoundingClientRect();if(requireVisible && (!(r.width>0 && r.height>0) || (target.checkVisibility && !target.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}))))throw new Error('semantic target hidden');return target;}",
        "arguments":[{"objectId":target_id},{"value":pin.require_visible}],"returnByValue":false,"objectGroup":"chrome-use-semantic-locator"
    })),Some(session)).await?;
    if checked.get("exceptionDetails").is_some() {
        return Err("semantic target changed or left its scope; refusing dispatch".into());
    }
    checked["result"]["objectId"]
        .as_str()
        .map(String::from)
        .ok_or("semantic target unavailable; refusing dispatch".into())
}

/// The `backendNodeId` of the element a remote object handle points at.
pub(crate) async fn object_backend_node_id(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
) -> Result<i64, String> {
    let described = client
        .send_command(
            "DOM.describeNode",
            Some(json!({ "objectId": object_id })),
            Some(session_id),
        )
        .await?;
    described["node"]["backendNodeId"]
        .as_i64()
        .ok_or_else(|| "DOM.describeNode returned no backendNodeId".to_string())
}

/// The element handles of a remote JS array, by index. Reading a handle
/// leaves the page untouched, unlike marking the elements with an attribute
/// and querying it back (a MutationObserver sees both the write and the
/// cleanup).
pub(crate) async fn array_element_objects(
    client: &CdpClient,
    session_id: &str,
    array_object_id: &str,
) -> Result<HashMap<usize, String>, String> {
    let props = client
        .send_command(
            "Runtime.getProperties",
            Some(json!({ "objectId": array_object_id, "ownProperties": true })),
            Some(session_id),
        )
        .await?;
    let mut out = HashMap::new();
    for row in props["result"].as_array().into_iter().flatten() {
        let Some(idx) = row["name"].as_str().and_then(|n| n.parse::<usize>().ok()) else {
            continue;
        };
        if let Some(id) = row["value"]["objectId"].as_str() {
            out.insert(idx, id.to_string());
        }
    }
    Ok(out)
}

/// The `backendNodeId` of every element in a remote JS array, by index.
/// Best-effort: an element that cannot be described is left out.
pub(crate) async fn array_backend_node_ids(
    client: &CdpClient,
    session_id: &str,
    array_object_id: &str,
) -> HashMap<usize, i64> {
    let Ok(objects) = array_element_objects(client, session_id, array_object_id).await else {
        return HashMap::new();
    };
    let described =
        futures_util::future::join_all(objects.into_iter().map(|(idx, object)| async move {
            object_backend_node_id(client, session_id, &object)
                .await
                .ok()
                .map(|id| (idx, id))
        }))
        .await;
    described.into_iter().flatten().collect()
}

/// Discover Monaco editor APIs exposed through the global object or AMD loader.
///
/// Keep this as the single source for both reads and writes so the two paths
/// cannot silently diverge when Monaco's public surface changes.
pub(crate) const MONACO_CANDIDATES_FUNCTION: &str = r#"function() {
    const candidates = [];
    const seen = new Set();
    const add = value => {
        if (!value || seen.has(value)) return;
        seen.add(value);
        if (value.editor) candidates.push(value.editor);
        if (value.monaco && value.monaco.editor) candidates.push(value.monaco.editor);
        if (value.default) add(value.default);
    };
    add(window.monaco);
    if (typeof window.require === 'function') {
        for (const id of ['vs/editor/editor.api', 'vs/editor/editor.main']) {
            try { add(window.require(id)); } catch (e) {}
        }
    }
    return candidates;
}"#;

/// Read the value represented by an editable element.
///
/// Rich editors keep their authoritative value outside the DOM node exposed by
/// the accessibility tree. In particular, Monaco snapshots its hidden
/// `textarea.inputarea` as a textbox even though the textarea value is not the
/// editor model. Resolve the owning editor and return the model value so callers
/// can verify writes instead of treating an empty textarea as success.
const READ_EDITABLE_VALUE_TEMPLATE: &str = r#"function() {
    let el = this;
    const monacoCandidates = __CHROME_USE_MONACO_CANDIDATES__;

    const monacoRoot = (el.closest && el.closest('.monaco-editor'))
        || (el.querySelector && el.querySelector('.monaco-editor'));
    if (monacoRoot) {
        for (const api of monacoCandidates()) {
            try {
                const editors = api.getEditors ? api.getEditors() : [];
                const editor = editors.find(candidate => {
                    const node = candidate.getDomNode && candidate.getDomNode();
                    return node && (node === monacoRoot || node.contains(el));
                });
                if (editor && editor.getValue) {
                    return { ok: true, engine: 'monaco', value: editor.getValue() };
                }

                const models = api.getModels ? api.getModels() : [];
                const roots = document.querySelectorAll('.monaco-editor');
                if (models.length === 1 && roots.length === 1 && models[0].getValue) {
                    return { ok: true, engine: 'monaco', value: models[0].getValue() };
                }
            } catch (e) {}
        }

        return {
            ok: false,
            engine: 'monaco',
            error: 'Monaco model API is not accessible for this editor'
        };
    }

    const cm5 = (el.closest && el.closest('.CodeMirror'))
        || (el.querySelector && el.querySelector('.CodeMirror'));
    if (cm5 && cm5.CodeMirror) {
        return { ok: true, engine: 'codemirror5', value: cm5.CodeMirror.getValue() };
    }

    const aceRoot = el.classList && (el.classList.contains('ace_text-input')
        || el.classList.contains('ace_editor')) ? el.closest('.ace_editor') : null;
    if (aceRoot) {
        const ace = aceRoot.env && aceRoot.env.editor;
        if (ace && ace.getValue) {
            return { ok: true, engine: 'ace', value: ace.getValue() };
        }
        return { ok: false, engine: 'ace', error: 'Ace editor instance is not accessible for this editor' };
    }

    const editable = node => node && (
        node.tagName === 'INPUT'
        || node.tagName === 'TEXTAREA'
        || node.tagName === 'SELECT'
        || node.isContentEditable
    );
    if (!editable(el) && el.querySelector) {
        const inner = el.querySelector('input, textarea, select, [contenteditable]');
        if (inner) el = inner;
    }

    if (typeof el.value === 'string') {
        const engine = el.tagName === 'SELECT' ? 'select' : 'input';
        return { ok: true, engine, value: el.value };
    }
    if (el.isContentEditable) {
        return { ok: true, engine: 'contenteditable', value: el.innerText };
    }
    return { ok: false, engine: 'unknown', error: 'Element does not expose an editable value' };
}"#;

pub(crate) fn read_editable_value_function() -> String {
    READ_EDITABLE_VALUE_TEMPLATE.replace(
        "__CHROME_USE_MONACO_CANDIDATES__",
        MONACO_CANDIDATES_FUNCTION,
    )
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RefEntry {
    pub backend_node_id: Option<i64>,
    pub role: String,
    pub name: String,
    pub nth: Option<usize>,
    pub selector: Option<String>,
    pub frame_id: Option<String>,
    /// AX fingerprint captured at snapshot time, used by adaptive relocation when
    /// the node is gone and the role/name/nth re-query also fails.
    pub fingerprint: Option<ElementFingerprint>,
    /// Minted by the DOM-walk fallback snapshot (issue #206), not the AX tree.
    /// Such a ref is verified against the DOM (the node still exists) rather
    /// than the accessibility tree, which on that page had nothing to compare.
    #[serde(default)]
    pub dom_sourced: bool,
    /// The snapshot that minted it marked the element `[hidden]`: a person
    /// can't see it (opacity 0, off the page, clipped, a 1px sr-only box).
    /// Activating it is refused: a hidden twin of a visible button took
    /// `press Enter` and nothing was saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// What the accessibility tree itself reported for this node, when the
    /// role or name the snapshot published was derived from something else
    /// (a cursor-interactive element's visible text, a nearby label, a hidden
    /// radio the label wraps). Chrome gives a clickable `<div>投稿</div>` the
    /// role `generic` and NO name, so checking the published name against the
    /// live tree refused every such ref straight after the snapshot that
    /// minted it. `None`: the published role + name are the AX ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ax_identity: Option<AxIdentity>,
}

/// The live-tree identity of a ref whose published role or name was derived.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AxIdentity {
    pub role: String,
    pub name: String,
    pub source: DerivedName,
}

/// Where a ref's published name came from when the AX tree had none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DerivedName {
    /// The element's own text (aria-label, title, direct or full text). The
    /// text IS the identity — `投稿` and `充钻石` are both `generic ""` — so it
    /// is re-read from the node before acting.
    OwnText,
    /// Context around the element (a form label, aggregated child text). The
    /// node's own AX identity is what is checked, as for any nameless control.
    Context,
}

impl RefEntry {
    /// The role + name the live accessibility tree reports for this node.
    pub fn ax_role_name(&self) -> (&str, &str) {
        match &self.ax_identity {
            Some(ax) => (ax.role.as_str(), ax.name.as_str()),
            None => (self.role.as_str(), self.name.as_str()),
        }
    }

    /// Whether the published name is the node's own text, read from the DOM
    /// rather than the AX tree.
    fn name_is_own_text(&self) -> bool {
        self.ax_identity
            .as_ref()
            .is_some_and(|ax| ax.source == DerivedName::OwnText)
    }
}

/// Characters a page inserts that render as nothing: rich editors pad lines and
/// mention nodes with U+200B, and some frameworks wrap text in U+FEFF.
pub(crate) const INVISIBLE_CHARS: &[char] = &[
    '\u{FEFF}', // BOM / Zero Width No-Break Space
    '\u{200B}', // Zero Width Space
    '\u{200C}', // Zero Width Non-Joiner
    '\u{200D}', // Zero Width Joiner
    '\u{2060}', // Word Joiner
];

/// Text as a reader sees it: invisible characters dropped, NBSP and every other
/// whitespace run folded to one space, ends trimmed. Used wherever page text is
/// compared with text we recorded or wrote, so a page that re-wraps the same
/// words (Douyin's editor) is not mistaken for a change.
pub(crate) fn visible_text(s: &str) -> String {
    s.replace(INVISIBLE_CHARS, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `Clone` exists for `--observe`: the baseline snapshot must be numbered the
/// way the live map would number it (so the post-action diff shows what changed,
/// not a wholesale renumbering) while leaving the live map untouched (so the
/// `@ref` the action is about to use still resolves).
#[derive(Clone)]
pub struct RefMap {
    map: HashMap<String, RefEntry>,
    next_ref: usize,
    stable_refs: HashMap<StableRefKey, StableRefEntry>,
    snapshot_generation: u64,
    /// The session this map belongs to, for error messages. Empty = unknown.
    session_label: String,
    /// Role + name of refs earlier snapshots of this document published and
    /// the current one dropped, so "Unknown ref" can suggest the closest
    /// current refs. Reset with the identities on navigation.
    retired: HashMap<String, (String, String)>,
    /// Why this map is empty although the agent may hold refs: the daemon was
    /// replaced by an upgrade and the previous one's refs could not be carried
    /// over. Replaces the generic "no snapshot has run" text until the next
    /// snapshot, which is the first moment refs exist again.
    restart_note: Option<String>,
    /// Set when an observed action's post-action capture failed and this map
    /// was kept: its refs come from the snapshot BEFORE that action, and what
    /// the action changed is unknown. Such a ref is never acted on as it is:
    /// [`verify_kept_ref`] must first confirm, live, that the tab, frame and
    /// document are the ones it was minted in and that its node still is the
    /// element it named. Cleared by the next successful snapshot.
    kept: Option<KeptRefs>,
    /// Why this map is empty after a failed post-action capture: the refs
    /// were dropped because the document could not be shown to be the same.
    capture_note: Option<String>,
}

/// Which document each frame of a page held, by CDP `loaderId`. A
/// cross-document navigation gives a frame a new loader, and a replaced
/// iframe is a new frame or a new loader, so two equal identities are the
/// same documents. Same-document changes (`pushState`, a hash) keep it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocumentIdentity {
    /// Frame id → loaderId, for the top frame and every frame read.
    pub frames: HashMap<String, String>,
    /// The top frame's id (a page's top frame id is its target id).
    pub main_frame: String,
}

impl DocumentIdentity {
    /// Whether `now` shows the documents a ref minted in `frame` (None = the
    /// top frame) was minted in. `Err` names what changed.
    pub fn check_same(&self, now: &DocumentIdentity, frame: Option<&str>) -> Result<(), String> {
        if self.main_frame.is_empty() || self.main_frame != now.main_frame {
            return Err(format!(
                "the page is another target now ({} -> {})",
                self.main_frame, now.main_frame
            ));
        }
        let mut wanted = vec![self.main_frame.as_str()];
        if let Some(f) = frame {
            wanted.push(f);
        }
        for f in wanted {
            match (self.frames.get(f), now.frames.get(f)) {
                (Some(a), Some(b)) if !a.is_empty() && a == b => {}
                (Some(a), Some(b)) if a.is_empty() || b.is_empty() => {
                    return Err(format!("frame {f} has no document id to compare"))
                }
                (Some(_), Some(_)) => {
                    return Err(if f == self.main_frame {
                        "the page navigated to a new document since that snapshot".to_string()
                    } else {
                        format!("frame {f} loaded a new document since that snapshot")
                    })
                }
                (None, _) => return Err(format!("frame {f} was not recorded before the action")),
                (_, None) => return Err(format!("frame {f} is gone (the frame was replaced)")),
            }
        }
        Ok(())
    }
}

/// See [`RefMap::kept`].
#[derive(Debug, Clone, PartialEq)]
pub struct KeptRefs {
    /// The documents the refs were last known to belong to (read right
    /// before the action whose capture failed).
    pub identity: DocumentIdentity,
    /// Why the post-action capture failed, as the response reported it.
    pub cause: String,
}

/// A ref map as it is written to disk for an upgrade restart: everything
/// `@ref` resolution and stable numbering need, nothing tied to the process.
/// The suggestions memory (`retired`) is left behind; it only names refs that
/// were already gone before the restart.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PersistedRefMap {
    pub snapshot_generation: u64,
    pub next_ref: usize,
    pub entries: Vec<(String, RefEntry)>,
    #[serde(default)]
    pub stable: Vec<PersistedStableRef>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PersistedStableRef {
    pub backend_node_id: i64,
    pub frame_id: Option<String>,
    pub ref_id: String,
    pub last_seen_generation: u64,
    pub role: String,
    pub name: String,
}

/// Bound on [`RefMap::retired`]; past it the memory starts over.
const MAX_RETIRED_REFS: usize = 4096;

/// Backend node id → current AX role + name, for the live page.
pub type LiveIdentities = HashMap<i64, (String, String)>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StableRefKey {
    backend_node_id: i64,
    frame_id: Option<String>,
}

#[derive(Debug, Clone)]
struct StableRefEntry {
    ref_id: String,
    last_seen_generation: u64,
    /// Role + name the ref was minted for. A reused backend node whose identity
    /// changed must NOT inherit the old ref (issue #162) — the agent holds
    /// `@e273` because the snapshot said it was `button "我的 agent"`, so once
    /// that node is a different control the ref has to be a fresh one.
    role: String,
    name: String,
}

/// Keep identities long enough for normal SPA churn while bounding memory on
/// pages that continuously create and discard DOM nodes.
const STABLE_REF_GENERATIONS: u64 = 32;

impl RefMap {
    /// Whether any snapshot has registered refs in this map yet.
    pub fn has_snapshot(&self) -> bool {
        self.snapshot_generation > 0
    }

    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            next_ref: 1,
            stable_refs: HashMap::new(),
            snapshot_generation: 0,
            session_label: String::new(),
            retired: HashMap::new(),
            restart_note: None,
            kept: None,
            capture_note: None,
        }
    }

    /// A map that knows which session it serves, so "Unknown ref" can name it.
    pub fn with_session_label(session: Option<&str>) -> Self {
        let mut m = Self::new();
        m.session_label = session.unwrap_or("").to_string();
        m
    }

    /// The error for a `@ref` this map does not hold. Says WHICH session
    /// answered and whether it has any refs at all: an agent that `cd`-ed into
    /// another directory (or ran from another terminal) hits a different session
    /// whose map is empty, and a bare "Unknown ref" read like a stale-page
    /// problem — several rounds of re-snapshotting later the working directory
    /// turned out to be the cause (issue #205).
    pub fn unknown_ref_error(&self, ref_id: &str) -> String {
        let session = if self.session_label.is_empty() {
            String::new()
        } else {
            format!(" `{}`", self.session_label)
        };
        if self.map.is_empty() {
            if let Some(note) = &self.capture_note {
                return format!("Unknown ref: {ref_id} — {note}");
            }
            if let Some(note) = &self.restart_note {
                return format!("Unknown ref: {ref_id} — {note}");
            }
            return format!(
                "Unknown ref: {ref_id} — session{session} has NO snapshot refs at all: no `snapshot` \
                 has run in this session yet (or the page navigated since). If you took the \
                 snapshot from another directory or terminal, it lives in a different session: \
                 `session list` shows them; pin one with `--session <name>` or \
                 AGENT_BROWSER_SESSION=<name>. Otherwise run `snapshot -i` here and use its refs."
            );
        }
        let mut ids: Vec<usize> = self
            .map
            .keys()
            .filter_map(|k| k.strip_prefix('e').and_then(|n| n.parse().ok()))
            .collect();
        ids.sort_unstable();
        let range = match (ids.first(), ids.last()) {
            (Some(lo), Some(hi)) if lo != hi => format!(", e{lo}…e{hi}"),
            (Some(lo), _) => format!(", e{lo}"),
            _ => String::new(),
        };
        let mut msg = format!(
            "Unknown ref: {ref_id} — not in the current snapshot of session{session} ({} refs{range}). \
             Refs are re-minted by each `snapshot`; run `snapshot -i` again and use a fresh ref.",
            self.map.len()
        );
        if let Some(kept) = &self.kept {
            msg.push_str(&format!(
                "\nThese refs are from the snapshot before the last action: its post-action \
                 capture failed ({}), so refs that action created were never minted. Run \
                 `snapshot -i` for the current refs.",
                kept.cause
            ));
        }
        // A ref an earlier snapshot minted is still remembered by its role +
        // name, so the refs closest to what it was can be named — never acted on.
        if let Some((role, name)) = self.retired_identity(ref_id) {
            msg.push_str(&format!("\nIt was [{role} \"{name}\"]. "));
            msg.push_str(&ref_hints::format_suggestions(
                &self.suggest_refs(ref_id, &role, &name, None),
            ));
        }
        msg
    }

    /// Role + name an earlier snapshot of this document minted `ref_id` for,
    /// while it is still remembered (until navigation, see [`Self::clear`]).
    fn retired_identity(&self, ref_id: &str) -> Option<(String, String)> {
        self.retired.get(ref_id).cloned()
    }

    /// Refs of the current snapshot closest to `role` + `name`, excluding
    /// `exclude` itself. With `live` (the page's current backend node id →
    /// role + name, read from the frame the ref lives in), only refs that
    /// still resolve to the node they name are offered — a suggestion that is
    /// itself stale would only send the agent round again.
    pub fn suggest_refs(
        &self,
        exclude: &str,
        role: &str,
        name: &str,
        live: Option<(&LiveIdentities, Option<&str>)>,
    ) -> Vec<ref_hints::RefSuggestion> {
        let candidates = self.map.iter().filter(|(id, e)| {
            if id.as_str() == exclude {
                return false;
            }
            match live {
                None => true,
                Some((live, frame_id)) => {
                    e.frame_id.as_deref() == frame_id
                        && e.backend_node_id
                            .and_then(|b| live.get(&b))
                            .is_some_and(|(r, n)| *r == e.role && *n == e.name)
                }
            }
        });
        ref_hints::rank_suggestions(
            role,
            name,
            candidates.map(|(id, e)| (id.as_str(), e.role.as_str(), e.name.as_str())),
        )
    }

    /// Start a new snapshot of the same document.
    ///
    /// Current entries are replaced so removed elements cannot be targeted, but
    /// backend-node identities survive long enough for unchanged DOM nodes to
    /// keep the same `@ref` across modal/list churn (issue #155). Navigation and
    /// tab switches call [`Self::clear`] instead, which hard-resets identities.
    pub fn begin_snapshot(&mut self) {
        self.restart_note = None;
        self.kept = None;
        self.capture_note = None;
        if self.retired.len() + self.map.len() > MAX_RETIRED_REFS {
            self.retired.clear();
        }
        for (id, e) in self.map.drain() {
            self.retired.insert(id, (e.role, e.name));
        }
        self.snapshot_generation = self.snapshot_generation.saturating_add(1);
        let generation = self.snapshot_generation;
        self.stable_refs.retain(|_, entry| {
            generation.saturating_sub(entry.last_seen_generation) <= STABLE_REF_GENERATIONS
        });
    }

    /// Return a stable ref for a snapshot node when CDP exposes a backend node
    /// identity. Nodes without one receive a fresh ref because reusing them by
    /// traversal position would risk silently targeting the wrong element.
    ///
    /// Reuse is conditional on the node still presenting the same role + name:
    /// a reconciler that hands the same DOM node to a different component gets a
    /// new ref rather than inheriting the old one's meaning (issue #162).
    pub fn snapshot_ref(
        &mut self,
        backend_node_id: Option<i64>,
        frame_id: Option<&str>,
        role: &str,
        name: &str,
    ) -> String {
        if let Some(backend_node_id) = backend_node_id {
            let key = StableRefKey {
                backend_node_id,
                frame_id: frame_id.map(str::to_string),
            };
            if let Some(entry) = self.stable_refs.get_mut(&key) {
                if entry.role == role && entry.name == name {
                    entry.last_seen_generation = self.snapshot_generation;
                    return entry.ref_id.clone();
                }
            }

            let ref_id = format!("e{}", self.next_ref);
            self.next_ref += 1;
            self.stable_refs.insert(
                key,
                StableRefEntry {
                    ref_id: ref_id.clone(),
                    last_seen_generation: self.snapshot_generation,
                    role: role.to_string(),
                    name: name.to_string(),
                },
            );
            return ref_id;
        }

        let ref_id = format!("e{}", self.next_ref);
        self.next_ref += 1;
        ref_id
    }

    pub fn add(
        &mut self,
        ref_id: String,
        backend_node_id: Option<i64>,
        role: &str,
        name: &str,
        nth: Option<usize>,
    ) {
        self.add_with_frame(ref_id, backend_node_id, role, name, nth, None);
    }

    pub fn add_with_frame(
        &mut self,
        ref_id: String,
        backend_node_id: Option<i64>,
        role: &str,
        name: &str,
        nth: Option<usize>,
        frame_id: Option<&str>,
    ) {
        self.map.insert(
            ref_id,
            RefEntry {
                backend_node_id,
                role: role.to_string(),
                name: name.to_string(),
                nth,
                selector: None,
                frame_id: frame_id.map(|s| s.to_string()),
                fingerprint: None,
                dom_sourced: false,
                hidden: false,
                ax_identity: None,
            },
        );
    }

    /// Flag a ref whose element the snapshot marked `[hidden]`.
    pub fn mark_hidden(&mut self, ref_id: &str) {
        if let Some(entry) = self.map.get_mut(ref_id) {
            entry.hidden = true;
        }
    }

    /// Flag a ref as minted by the DOM-walk fallback snapshot (#206).
    pub fn mark_dom_sourced(&mut self, ref_id: &str) {
        if let Some(entry) = self.map.get_mut(ref_id) {
            entry.dom_sourced = true;
        }
    }

    /// Record the live AX identity of a ref whose published role or name was
    /// derived (see [`RefEntry::ax_identity`]). No-op if the ref is unknown.
    pub fn set_ax_identity(&mut self, ref_id: &str, ax: AxIdentity) {
        if let Some(entry) = self.map.get_mut(ref_id) {
            entry.ax_identity = Some(ax);
        }
    }

    /// Attach an AX fingerprint to an existing ref (set during snapshot, used by
    /// adaptive relocation). No-op if the ref is unknown.
    pub fn set_fingerprint(&mut self, ref_id: &str, fingerprint: ElementFingerprint) {
        if let Some(entry) = self.map.get_mut(ref_id) {
            entry.fingerprint = Some(fingerprint);
        }
    }

    pub fn add_selector(
        &mut self,
        ref_id: String,
        selector: String,
        role: &str,
        name: &str,
        nth: Option<usize>,
    ) {
        self.map.insert(
            ref_id,
            RefEntry {
                backend_node_id: None,
                role: role.to_string(),
                name: name.to_string(),
                nth,
                selector: Some(selector),
                frame_id: None,
                fingerprint: None,
                dom_sourced: false,
                hidden: false,
                ax_identity: None,
            },
        );
    }

    /// The ref this session already holds for a live node carrying this
    /// identity, if any.
    pub fn known_ref_for(
        &self,
        backend_node_id: i64,
        frame_id: Option<&str>,
        role: &str,
        name: &str,
    ) -> Option<String> {
        let in_map = self.map.iter().find(|(_, e)| {
            e.backend_node_id == Some(backend_node_id)
                && e.frame_id.as_deref() == frame_id
                && e.role == role
                && e.name == name
        });
        if let Some((id, _)) = in_map {
            return Some(id.clone());
        }
        let key = StableRefKey {
            backend_node_id,
            frame_id: frame_id.map(str::to_string),
        };
        self.stable_refs
            .get(&key)
            .filter(|e| e.role == role && e.name == name)
            .map(|e| e.ref_id.clone())
    }

    /// Adopt a ref minted for a suggestion, so `try @eN` resolves next
    /// command — and keeps that number in the next snapshot. A ref id that was
    /// taken in the meantime is left alone.
    pub fn adopt_minted(&mut self, m: ref_hints::MintedRef) {
        if self.map.contains_key(&m.ref_id) {
            return;
        }
        if let Some(n) = m
            .ref_id
            .strip_prefix('e')
            .and_then(|n| n.parse::<usize>().ok())
        {
            self.next_ref = self.next_ref.max(n + 1);
        }
        self.stable_refs.insert(
            StableRefKey {
                backend_node_id: m.backend_node_id,
                frame_id: m.frame_id.clone(),
            },
            StableRefEntry {
                ref_id: m.ref_id.clone(),
                last_seen_generation: self.snapshot_generation,
                role: m.role.clone(),
                name: m.name.clone(),
            },
        );
        self.map.insert(
            m.ref_id,
            RefEntry {
                backend_node_id: Some(m.backend_node_id),
                role: m.role,
                name: m.name,
                nth: None,
                selector: None,
                frame_id: m.frame_id,
                fingerprint: m.fingerprint,
                dom_sourced: false,
                hidden: false,
                ax_identity: None,
            },
        );
    }

    pub fn get(&self, ref_id: &str) -> Option<&RefEntry> {
        self.map.get(ref_id)
    }

    /// Whether `selector_or_ref` is a `@ref` whose snapshot entry lives inside an
    /// iframe (has a `frame_id`). Pointer interactions use this to choose
    /// DOM-dispatch over coordinates for OOPIF elements (issue #36).
    pub fn ref_is_in_iframe(&self, selector_or_ref: &str) -> bool {
        parse_ref(selector_or_ref)
            .and_then(|r| self.map.get(&r).map(|e| e.frame_id.is_some()))
            .unwrap_or(false)
    }

    pub fn entries_sorted(&self) -> Vec<(String, RefEntry)> {
        let mut entries = self
            .map
            .iter()
            .map(|(ref_id, entry)| (ref_id.clone(), entry.clone()))
            .collect::<Vec<_>>();

        entries.sort_by_key(|(ref_id, _)| {
            ref_id
                .strip_prefix('e')
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(usize::MAX)
        });

        entries
    }

    pub fn remove(&mut self, ref_id: &str) {
        self.map.remove(ref_id);
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.retired.clear();
        self.next_ref = 1;
        self.stable_refs.clear();
        self.snapshot_generation = 0;
        self.kept = None;
        self.capture_note = None;
    }

    /// The post-action capture failed but the refs may still be good: keep
    /// them, marked as unverified (see [`Self::kept`]). An already kept map
    /// keeps the identity it was first kept with — its refs are no newer.
    pub fn keep_after_failed_capture(&mut self, identity: DocumentIdentity, cause: &str) {
        let identity = match self.kept.take() {
            Some(k) => k.identity,
            None => identity,
        };
        self.kept = Some(KeptRefs {
            identity,
            cause: cause.to_string(),
        });
    }

    /// The post-action capture failed and the document cannot be shown to be
    /// the one the refs belong to: drop them, and say why in "Unknown ref".
    pub fn drop_after_failed_capture(&mut self, cause: &str, why: &str) {
        self.clear();
        self.capture_note = Some(format!(
            "the last action ran, but its post-action capture failed ({cause}), and {why}, so \
             the refs of the earlier snapshot were dropped rather than risk acting on another \
             page. Do not repeat the action. Run `snapshot -i` and use its refs."
        ));
    }

    /// Whether these refs are kept from before a failed capture (unverified).
    pub fn kept(&self) -> Option<&KeptRefs> {
        self.kept.as_ref()
    }

    /// Frames other than the top one that hold refs of this map.
    pub fn ref_frames(&self) -> Vec<String> {
        let mut frames: Vec<String> = self
            .map
            .values()
            .filter_map(|e| e.frame_id.clone())
            .collect();
        frames.sort();
        frames.dedup();
        frames
    }

    pub fn next_ref_num(&self) -> usize {
        self.next_ref
    }

    pub fn set_next_ref_num(&mut self, n: usize) {
        self.next_ref = n;
    }

    /// Explain an empty map by an upgrade restart (see `restart_note`).
    pub fn set_restart_note(&mut self, note: String) {
        self.restart_note = Some(note);
    }

    /// The map in the form an upgrade restart carries to the next daemon.
    /// `None` when no snapshot has run: there is nothing to carry.
    pub fn export(&self) -> Option<PersistedRefMap> {
        // Unverified refs are not carried: the next daemon would hold them
        // without the mark that keeps them from being acted on unchecked.
        if !self.has_snapshot() || self.map.is_empty() || self.kept.is_some() {
            return None;
        }
        let mut stable: Vec<PersistedStableRef> = self
            .stable_refs
            .iter()
            .map(|(key, entry)| PersistedStableRef {
                backend_node_id: key.backend_node_id,
                frame_id: key.frame_id.clone(),
                ref_id: entry.ref_id.clone(),
                last_seen_generation: entry.last_seen_generation,
                role: entry.role.clone(),
                name: entry.name.clone(),
            })
            .collect();
        stable.sort_by(|a, b| a.ref_id.cmp(&b.ref_id));
        Some(PersistedRefMap {
            snapshot_generation: self.snapshot_generation,
            next_ref: self.next_ref,
            entries: self.entries_sorted(),
            stable,
        })
    }

    /// Rebuild a map from [`Self::export`] output. The session label is the
    /// new daemon's; everything else is what the previous daemon held.
    pub fn import(persisted: PersistedRefMap, session: Option<&str>) -> Self {
        let mut map = Self::with_session_label(session);
        map.snapshot_generation = persisted.snapshot_generation.max(1);
        map.next_ref = persisted.next_ref.max(1);
        for (ref_id, entry) in persisted.entries {
            if let Some(n) = ref_id
                .strip_prefix('e')
                .and_then(|n| n.parse::<usize>().ok())
            {
                map.next_ref = map.next_ref.max(n + 1);
            }
            map.map.insert(ref_id, entry);
        }
        for s in persisted.stable {
            map.stable_refs.insert(
                StableRefKey {
                    backend_node_id: s.backend_node_id,
                    frame_id: s.frame_id,
                },
                StableRefEntry {
                    ref_id: s.ref_id,
                    last_seen_generation: s.last_seen_generation,
                    role: s.role,
                    name: s.name,
                },
            );
        }
        map
    }
}

impl Default for RefMap {
    fn default() -> Self {
        Self::new()
    }
}

pub fn parse_ref(input: &str) -> Option<String> {
    let trimmed = input.trim();

    if let Some(stripped) = trimmed.strip_prefix('@') {
        if stripped.starts_with('e') && stripped[1..].chars().all(|c| c.is_ascii_digit()) {
            return Some(stripped.to_string());
        }
    }

    if let Some(stripped) = trimmed.strip_prefix("ref=") {
        if stripped.starts_with('e') && stripped[1..].chars().all(|c| c.is_ascii_digit()) {
            return Some(stripped.to_string());
        }
    }

    if trimmed.starts_with('e')
        && trimmed.len() > 1
        && trimmed[1..].chars().all(|c| c.is_ascii_digit())
    {
        return Some(trimmed.to_string());
    }

    None
}

/// When a saved `@ref`'s node is gone and the role/name/nth re-query also failed,
/// try to relocate the element by AX fingerprint similarity. Returns the chosen
/// backend node id only when confident (high score + clear margin over the
/// runner-up). Opt out with `AGENT_BROWSER_ADAPTIVE_REF=0`.
async fn relocate_stale_ref(
    client: &CdpClient,
    ref_id: &str,
    entry: &RefEntry,
    session_id: &str,
    iframe_sessions: &HashMap<String, String>,
) -> AdaptiveOutcome {
    if std::env::var("AGENT_BROWSER_ADAPTIVE_REF").as_deref() == Ok("0") {
        return AdaptiveOutcome::Nothing;
    }
    let Some(baseline) = entry.fingerprint.as_ref() else {
        return AdaptiveOutcome::Nothing;
    };
    let Ok(candidates) = super::snapshot::collect_current_fingerprints(
        client,
        session_id,
        entry.frame_id.as_deref(),
        iframe_sessions,
    )
    .await
    else {
        return AdaptiveOutcome::Nothing;
    };
    match adaptive::pick_best(
        baseline,
        &candidates,
        adaptive::ADAPTIVE_THRESHOLD,
        adaptive::ADAPTIVE_MARGIN,
    ) {
        Ok(reloc) => {
            // The fingerprint's tag/text are the candidate's AX role/name.
            let fingerprint = candidates
                .iter()
                .find(|(id, _)| *id == reloc.backend_node_id)
                .map(|(_, fp)| fp.clone());
            let (role, name) = fingerprint
                .as_ref()
                .map(|fp| (fp.tag.clone(), fp.text.clone()))
                .unwrap_or_default();
            if !ref_hints::same_identity(&entry.role, &entry.name, &role, &name) {
                // A confident match by shape, but a different label: never
                // act on it — hand it to the agent as a suggestion.
                eprintln!(
                    "[adaptive] refused {ref_id} ({} \"{}\") -> ({role} \"{name}\") score={:.2}: name differs",
                    entry.role, entry.name, reloc.score
                );
                return AdaptiveOutcome::Refused(Box::new(Guess {
                    backend_node_id: reloc.backend_node_id,
                    role,
                    name,
                    how: RelocationHow::Adaptive,
                    score: Some(reloc.score),
                    fingerprint,
                }));
            }
            eprintln!(
                "[adaptive] relocated {ref_id} ({} \"{}\") score={:.2} second={:.2} -> backendNodeId {}",
                entry.role, entry.name, reloc.score, reloc.second_score, reloc.backend_node_id
            );
            ref_hints::record_relocation(RefRelocation {
                ref_id: ref_id.to_string(),
                how: RelocationHow::Adaptive,
                score: Some(reloc.score),
                was_role: entry.role.clone(),
                was_name: entry.name.clone(),
                role,
                name,
            });
            AdaptiveOutcome::Found(reloc.backend_node_id)
        }
        Err(_) => AdaptiveOutcome::Nothing,
    }
}

/// What adaptive relocation concluded.
enum AdaptiveOutcome {
    /// The same control (role + normalised name), re-found: act on it.
    Found(i64),
    /// A confident match whose name differs: offer it, do not act.
    Refused(Box<Guess>),
    /// Nothing usable (disabled, no fingerprint, no confident match).
    Nothing,
}

/// Outcome of the cached-ref identity check.
enum RefCheck {
    /// The cached node still carries the snapshot's role + name.
    Confirmed,
    /// The node is a different control now, or we could not confirm it is the
    /// same one. Carries the error to surface if re-anchoring also fails.
    Suspect(String),
}

/// How long to wait for the identity probe before treating the ref as
/// unconfirmed.
///
/// The relay transport (CLI → daemon → native host → extension →
/// `chrome.debugger`) adds several hops per CDP round-trip, so the direct-CDP
/// budget is far too tight there. That mattered because a timeout used to mean
/// "skip the check and click the cached node anyway" — precisely the silent
/// mis-target the guard exists to prevent (issue #162).
/// Recovery reads the whole AX tree, so it gets a multiple of the probe budget
/// rather than the same one — but still a bound, not the 30s CDP default.
const RECOVERY_BUDGET_FACTOR: u32 = 4;

fn identity_probe_budget() -> std::time::Duration {
    if let Some(ms) = std::env::var("AGENT_BROWSER_VERIFY_REF_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return std::time::Duration::from_millis(ms);
    }
    if crate::connect::relay_url().is_some() {
        std::time::Duration::from_secs(5)
    } else {
        std::time::Duration::from_secs(2)
    }
}

/// What re-anchoring found, so the caller can tell "it is gone" from "there are
/// several and they are indistinguishable" — two situations with two different
/// fixes, which the old wording collapsed into "no element with that role and
/// name is on the page now" (issue #224).
struct Reanchor {
    /// The node to act on, when exactly one could be identified.
    target: Option<i64>,
    /// How many nodes carry the ref's role + name right now.
    candidates: usize,
    /// Every live node with the ref's role, and its current name — the pool
    /// the failure message draws usable locators from (#356).
    same_role: Vec<(i64, String)>,
    /// Every live node's backend id → role + name, so ref suggestions can be
    /// limited to refs that still resolve.
    live: LiveIdentities,
}

/// Backend node id → current AX role + name, for every non-ignored node.
fn live_identities(nodes: &[AXNode]) -> LiveIdentities {
    nodes
        .iter()
        .filter(|n| !n.ignored.unwrap_or(false))
        .filter_map(|n| {
            n.backend_d_o_m_node_id
                .map(|id| (id, (extract_ax_string(&n.role), extract_ax_string(&n.name))))
        })
        .collect()
}

/// [`live_identities`] for the frame a ref lives in, read fresh.
async fn read_live_identities(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
) -> Option<LiveIdentities> {
    let (ax_params, effective_session_id) =
        resolve_ax_session(frame_id, session_id, iframe_sessions);
    let tree: GetFullAXTreeResult = client
        .send_command_typed(
            "Accessibility.getFullAXTree",
            &ax_params,
            Some(effective_session_id),
        )
        .await
        .ok()?;
    Some(live_identities(&tree.nodes))
}

/// Read the full accessibility tree and return the node the ref names.
///
/// Prefers `cached` when that node still carries the ref's role + name — the
/// bounded probe in [`verify_ref_identity`] can run out of budget on a busy page
/// even though nothing changed, and re-anchoring a still-correct ref onto a
/// different same-labelled element would trade one mis-target for another.
/// Otherwise falls back to the ref's `nth` match, the same rule the snapshot
/// used to number duplicates.
///
/// For a control with **no accessible name** — a bare `<select>`, an icon
/// button — role + name matches every one of its kind on the page, so this
/// second step has nothing to discriminate with, and a nameless ref whose node
/// was replaced had no recovery path at all (issue #224). Those get one more
/// signal before being given up on: the value the snapshot recorded. It is only
/// ever used to narrow to exactly one candidate; narrowing to none, or still to
/// several, keeps the refusal — the point is to recover the right element, not
/// to relax the guard that stops us acting on the wrong one (#162).
async fn reanchor_ref(
    client: &CdpClient,
    session_id: &str,
    entry: &RefEntry,
    cached: i64,
    iframe_sessions: &HashMap<String, String>,
) -> Option<Reanchor> {
    let (ax_params, effective_session_id) =
        resolve_ax_session(entry.frame_id.as_deref(), session_id, iframe_sessions);
    let tree: GetFullAXTreeResult = client
        .send_command_typed(
            "Accessibility.getFullAXTree",
            &ax_params,
            Some(effective_session_id),
        )
        .await
        .ok()?;

    let (ax_role, ax_name) = entry.ax_role_name();
    let role_nodes: Vec<_> = tree
        .nodes
        .iter()
        .filter(|n| !n.ignored.unwrap_or(false))
        .filter(|n| extract_ax_string(&n.role) == ax_role)
        .collect();
    let same_role: Vec<(i64, String)> = role_nodes
        .iter()
        .filter_map(|n| {
            n.backend_d_o_m_node_id
                .map(|id| (id, extract_ax_string(&n.name)))
        })
        .collect();
    let live: Vec<(i64, String)> = role_nodes
        .iter()
        .filter(|n| extract_ax_string(&n.name) == ax_name)
        .filter_map(|n| {
            n.backend_d_o_m_node_id
                .map(|id| (id, extract_ax_string(&n.value)))
        })
        .collect();

    let matches: Vec<i64> = live.iter().map(|(id, _)| *id).collect();
    if entry.name_is_own_text() {
        // Every clickable `<div>` shares the AX identity `generic ""`, so a
        // match by it says nothing; only the cached node, its text re-read,
        // can be confirmed (the probe may merely have run out of time).
        let target = if matches.contains(&cached) {
            match verify_own_text(client, effective_session_id, cached, "", entry).await {
                RefCheck::Confirmed => Some(cached),
                RefCheck::Suspect(_) => None,
            }
        } else {
            None
        };
        return Some(Reanchor {
            target,
            candidates: usize::from(target.is_some()),
            same_role,
            live: live_identities(&tree.nodes),
        });
    }
    // The snapshot numbered duplicates by the name it published; for a
    // derived name that ordinal means nothing among AX-identity matches.
    let nth = if entry.ax_identity.is_some() {
        None
    } else {
        entry.nth
    };
    if let Some(id) = pick_reanchor_target(&matches, cached, nth) {
        return Some(Reanchor {
            target: Some(id),
            candidates: matches.len(),
            same_role,
            live: HashMap::new(),
        });
    }

    let by_value = entry
        .name
        .is_empty()
        .then(|| fingerprint_value(entry))
        .flatten()
        .and_then(|want| pick_by_value(&live, &want));

    Some(Reanchor {
        target: by_value,
        candidates: matches.len(),
        same_role,
        live: live_identities(&tree.nodes),
    })
}

/// The value the snapshot recorded for a ref, if any — a nameless `<select>`
/// showing "Name (A to Z)" carries its identity there and nowhere else.
fn fingerprint_value(entry: &RefEntry) -> Option<String> {
    entry
        .fingerprint
        .as_ref()
        .and_then(|f| f.attrs.get("value"))
        .filter(|v| !v.is_empty())
        .cloned()
}

/// The one candidate carrying `want` as its value, or `None` when none or
/// several do. Never "the first one": a value shared by two controls has told
/// us nothing, and guessing is the mis-target the identity guard exists to
/// prevent (#162).
fn pick_by_value(live: &[(i64, String)], want: &str) -> Option<i64> {
    let mut hit = None;
    for (id, value) in live {
        if value == want {
            if hit.is_some() {
                return None;
            }
            hit = Some(*id);
        }
    }
    hit
}

/// Selection rule for [`reanchor_ref`], split out so it can be tested directly.
fn pick_reanchor_target(matches: &[i64], cached: i64, nth: Option<usize>) -> Option<i64> {
    if matches.contains(&cached) {
        return Some(cached);
    }
    match nth {
        // The snapshot numbered this identity because it was duplicated then;
        // the same ordinal is the ref's own disambiguator.
        Some(n) => matches.get(n).copied(),
        // No ordinal means the snapshot saw exactly one node with this
        // identity. If several carry it now, any pick is a guess — hand it to
        // fingerprint relocation, or to the error.
        None if matches.len() == 1 => matches.first().copied(),
        None => None,
    }
}

/// Decide which backend node a `@ref` may act on, given the id cached at
/// snapshot time.
///
/// Order: (1) keep the cached node when the AX identity check confirms it;
/// (2) re-anchor by the ref's exact role + name — the identity the snapshot
/// promised the agent; (3) adaptive fingerprint relocation; (4) fail loudly.
/// There is deliberately no "act on the cached node anyway" branch: every
/// unconfirmed path either relocates to the element the ref names or errors.
#[allow(clippy::too_many_arguments)]
async fn confirmed_backend_node_id(
    client: &CdpClient,
    session_id: &str,
    effective_session_id: &str,
    ref_map: &RefMap,
    ref_id: &str,
    entry: &RefEntry,
    backend_node_id: i64,
    iframe_sessions: &HashMap<String, String>,
) -> Result<i64, String> {
    // A ref kept from before a failed post-action capture is held to its
    // exact node: confirmed, or refused. No re-anchoring, healing or
    // fingerprint relocation, and AGENT_BROWSER_VERIFY_REF=0 does not apply.
    if ref_map.kept().is_some() {
        return confirm_kept_node(client, effective_session_id, ref_map, ref_id, entry).await;
    }
    if std::env::var("AGENT_BROWSER_VERIFY_REF").as_deref() == Ok("0") {
        return Ok(backend_node_id);
    }

    // A DOM-fallback ref (#206) came from a page whose accessibility tree was
    // empty, so an AX identity probe would only ever say "not in the tree".
    // Verify against the DOM instead: the node must still exist and be the same
    // kind of element the snapshot listed.
    if entry.dom_sourced {
        return verify_dom_sourced_ref(
            client,
            effective_session_id,
            backend_node_id,
            ref_id,
            entry,
        )
        .await;
    }

    let RefCheck::Suspect(err) =
        verify_ref_identity(client, effective_session_id, backend_node_id, ref_id, entry).await
    else {
        return Ok(backend_node_id);
    };

    // Both recovery steps read the whole accessibility tree, which is heavier
    // than the probe that just timed out — and a page slow enough to exhaust
    // the probe budget is exactly the page where they stall. Bound them too,
    // generously (they legitimately take longer), and treat expiry as "could
    // not recover" so a single ref action can't sit on the default 30s CDP
    // timeout twice over.
    let recovery_budget = identity_probe_budget() * RECOVERY_BUDGET_FACTOR;

    // Re-anchor on the exact role + name the ref was published with. The full
    // tree also re-confirms the cached node itself, so a probe that merely ran
    // out of budget on a busy page doesn't push a still-correct ref onto a
    // different element.
    let reanchor = tokio::time::timeout(
        recovery_budget,
        reanchor_ref(client, session_id, entry, backend_node_id, iframe_sessions),
    )
    .await
    .ok()
    .flatten();
    if let Some(id) = reanchor.as_ref().and_then(|r| r.target) {
        if id != backend_node_id {
            eprintln!(
                "[ref] {ref_id} re-anchored to backendNodeId {id} ({} \"{}\")",
                entry.role, entry.name
            );
            ref_hints::record_relocation(RefRelocation {
                ref_id: ref_id.to_string(),
                how: RelocationHow::RoleName,
                score: None,
                was_role: entry.role.clone(),
                was_name: entry.name.clone(),
                role: entry.role.clone(),
                name: entry.name.clone(),
            });
        }
        return Ok(id);
    }

    // React often throws the input away and mounts a fresh one on re-render
    // (#356: zhihu.com/signin's phone box, rejected right after `snapshot`).
    // The old node lingers detached for a while, so its stable DOM attributes
    // — `name`, `id`, `data-testid`, … — can still be read and matched against
    // the node that replaced it. Only accepted when that match is unique and
    // the AX identity agrees; see [`dom_heal_accepts`].
    let dom_heal = tokio::time::timeout(
        recovery_budget,
        heal_by_dom_identity(client, effective_session_id, backend_node_id),
    )
    .await
    .ok()
    .flatten();
    let mut replaced_by = None;
    let mut guess: Option<Guess> = None;
    if let Some(heal) = dom_heal {
        if dom_heal_accepts(
            &entry.role,
            &entry.name,
            &heal.hint.role,
            &heal.hint.name,
            &heal.hint.selector,
        ) {
            eprintln!(
                "[ref] {ref_id} re-bound to its replacement `{}` -> backendNodeId {} ({} \"{}\")",
                heal.hint.selector, heal.backend_node_id, heal.hint.role, heal.hint.name
            );
            ref_hints::record_relocation(RefRelocation {
                ref_id: ref_id.to_string(),
                how: RelocationHow::DomIdentity,
                score: None,
                was_role: entry.role.clone(),
                was_name: entry.name.clone(),
                role: heal.hint.role.clone(),
                name: heal.hint.name.clone(),
            });
            return Ok(heal.backend_node_id);
        }
        // Same kind of control under a new name: the agent decides, not us.
        if heal.hint.role == entry.role {
            guess = Some(Guess {
                backend_node_id: heal.backend_node_id,
                role: heal.hint.role.clone(),
                name: heal.hint.name.clone(),
                how: RelocationHow::DomIdentity,
                score: None,
                fingerprint: None,
            });
        }
        replaced_by = Some(heal.hint);
    }

    let outcome = tokio::time::timeout(
        recovery_budget,
        relocate_stale_ref(client, ref_id, entry, session_id, iframe_sessions),
    )
    .await
    .unwrap_or(AdaptiveOutcome::Nothing);
    match outcome {
        AdaptiveOutcome::Found(id) => return Ok(id),
        AdaptiveOutcome::Refused(g) => {
            guess.get_or_insert(*g);
        }
        AdaptiveOutcome::Nothing => {}
    }

    // Nothing recovered it. Say which of the two situations this is: the
    // element is gone, or several indistinguishable ones are on the page.
    // "No element with that role and name" reads like the first even when
    // it is the second, which sends the agent looking for something that
    // has not happened (#224).
    let base = match reanchor.as_ref().map(|r| r.candidates) {
        Some(n) if n > 1 => indistinguishable_ref_error(ref_id, entry, n),
        Some(_) => err,
        // The tree read never finished, so "not on the page" is a
        // claim nobody checked.
        None => err.replace(NOT_ON_PAGE, REANCHOR_UNFINISHED),
    };
    // Refs closest to this one that still resolve — the refused guess first
    // — offered, never acted on.
    let live = reanchor
        .as_ref()
        .filter(|r| !r.live.is_empty())
        .map(|r| &r.live);
    let suggestions = ref_suggestions(ref_map, ref_id, entry, live, guess.as_ref());
    let mut block = guess
        .as_ref()
        .map(|g| guess_note(entry, g))
        .unwrap_or_default();
    block.push_str(&ref_hints::format_suggestions(&suggestions));
    let base = ref_hints::insert_before(&base, REF_GUARD_ADVICE_MARKER, &block);
    if !suggestions.is_empty() {
        // Refs are the better way out; CSS selectors would only compete.
        return Err(base);
    }
    // A refusal that only offers "disable the check" leaves the agent
    // nowhere to go (#356). Name locators that work right now. They
    // are CSS selectors against the top document, so a ref inside a
    // frame gets none rather than ones that would miss.
    let mut hints: Vec<LocatorHint> = Vec::new();
    if entry.frame_id.is_none() {
        hints.extend(replaced_by);
        if let Some(r) = reanchor.as_ref() {
            let more = tokio::time::timeout(
                identity_probe_budget(),
                locator_hints(client, effective_session_id, entry, &r.same_role),
            )
            .await
            .unwrap_or_default();
            for h in more {
                if !hints.iter().any(|x| x.selector == h.selector) {
                    hints.push(h);
                }
            }
        }
    }
    Err(insert_locator_hints(&base, &hints))
}

/// A live node a relocation step found but refused to act on, because its
/// accessible name is not the one the snapshot recorded. It is offered as a
/// suggested ref instead.
#[derive(Debug, Clone)]
struct Guess {
    backend_node_id: i64,
    role: String,
    name: String,
    how: RelocationHow,
    score: Option<f64>,
    fingerprint: Option<ElementFingerprint>,
}

/// Explains why the closest match was not acted on.
fn guess_note(entry: &RefEntry, g: &Guess) -> String {
    let score = g
        .score
        .map(|s| format!(", score {s:.2}"))
        .unwrap_or_default();
    format!(
        "The closest match on the page now is [{} \"{}\"] (found by {}{score}), but its name \
         differs from the snapshot's [{} \"{}\"], so it was not acted on.\n",
        g.role,
        g.name,
        g.how.as_str(),
        entry.role,
        entry.name
    )
}

/// Suggested refs for a ref that could not be resolved: the refused guess
/// (given a ref of its own, adopted into the map after the command) first,
/// then the closest refs of the current snapshot that still resolve.
fn ref_suggestions(
    ref_map: &RefMap,
    ref_id: &str,
    entry: &RefEntry,
    live: Option<&LiveIdentities>,
    guess: Option<&Guess>,
) -> Vec<ref_hints::RefSuggestion> {
    let frame_id = entry.frame_id.as_deref();
    let first = guess.and_then(|g| {
        let known = ref_map.known_ref_for(g.backend_node_id, frame_id, &g.role, &g.name);
        ref_hints::mint_ref(
            known,
            ref_map.next_ref_num(),
            g.backend_node_id,
            frame_id,
            &g.role,
            &g.name,
            g.fingerprint.clone(),
        )
        .map(|id| ref_hints::RefSuggestion {
            ref_id: id,
            role: g.role.clone(),
            name: g.name.clone(),
            score: g.score.unwrap_or(1.0),
        })
    });
    let rest = ref_map.suggest_refs(
        ref_id,
        &entry.role,
        &entry.name,
        live.map(|l| (l, frame_id)),
    );
    ref_hints::merge_suggestions(first, rest)
}

/// A CSS selector that addresses one live element, with the AX identity it
/// carries now, so the agent can judge whether it is the one it meant.
#[derive(Debug, Clone, PartialEq)]
struct LocatorHint {
    role: String,
    name: String,
    selector: String,
}

/// The node that replaced a ref's detached one, found by its stable DOM
/// attributes.
struct DomHeal {
    backend_node_id: i64,
    hint: LocatorHint,
}

/// Roles whose accessible name is usually a placeholder or label that the page
/// rewrites as state changes ("手机号" → "手机号或邮箱"), while the control
/// itself stays the same field — the editable roles `fill` / `type` target.
fn is_text_entry_role(role: &str) -> bool {
    matches!(role, "textbox" | "searchbox" | "combobox" | "spinbutton")
}

/// Whether `selector` addresses the element by an attribute that names the
/// control itself rather than its label: `id`, form `name`, or a test id.
/// (`placeholder` / `aria-label` ARE the label, so they do not count.)
fn is_identity_selector(selector: &str) -> bool {
    selector.starts_with('#')
        || ["[name=", "[data-testid=", "[data-test-id=", "[data-test="]
            .iter()
            .any(|a| selector.contains(a))
}

/// Whether a node found by DOM attributes may stand in for a ref.
///
/// The role must match, and so must the (normalised) name — a replaced button
/// with the same `data-testid` but a new label is the #162 hazard ("Add post"
/// became "Post all"). The one exception is a text-entry control matched by an
/// identity attribute (#356): the form submits the field by its `id` / `name`,
/// so that names it more reliably than a placeholder the page rewrites. The
/// label change is still reported in `relocated` (was/now names).
fn dom_heal_accepts(
    want_role: &str,
    want_name: &str,
    role: &str,
    name: &str,
    selector: &str,
) -> bool {
    if role != want_role {
        return false;
    }
    ref_hints::same_identity(want_role, want_name, role, name)
        || (is_text_entry_role(role) && is_identity_selector(selector))
}

/// Run on an element (`this`). Mode `describe` reports whether the element is
/// still in the document, whether it is visible, and — for a connected one —
/// the first stable-attribute selector that matches it and nothing else
/// (`own`), or — for a detached one — the first that matches exactly one
/// other visible, connected element (`heal`). Mode `pick` returns that element.
/// Generated ids (`:r1:`, `react-1234`) are skipped: they do not survive the
/// re-render this exists to bridge.
const STABLE_SELECTOR_JS: &str = r#"function(mode, sel) {
  const el = this;
  if (!el || el.nodeType !== 1) return null;
  const doc = el.ownerDocument;
  const quote = v => '"' + String(v).replace(/["\\]/g, '\\$&') + '"';
  const vis = e => {
    const r = e.getBoundingClientRect();
    if (!(r.width > 0 || r.height > 0)) return false;
    const s = getComputedStyle(e);
    return s.visibility !== 'hidden' && s.display !== 'none';
  };
  const others = s => {
    try { return Array.from(doc.querySelectorAll(s)).filter(e => e !== el && e.isConnected && vis(e)); }
    catch (_) { return []; }
  };
  if (mode === 'pick') { const m = others(sel); return m.length === 1 ? m[0] : null; }
  const tag = el.localName;
  const cands = [];
  const id = el.getAttribute('id');
  if (id && !/\d{3,}|:/.test(id)) cands.push('#' + (window.CSS && CSS.escape ? CSS.escape(id) : id));
  const name = el.getAttribute('name');
  const type = el.getAttribute('type');
  if (name) cands.push(tag + '[name=' + quote(name) + ']');
  if (name && type) cands.push(tag + '[name=' + quote(name) + '][type=' + quote(type) + ']');
  for (const a of ['data-testid', 'data-test-id', 'data-test', 'aria-label', 'placeholder']) {
    const v = el.getAttribute(a);
    if (v) cands.push(tag + '[' + a + '=' + quote(v) + ']');
  }
  if (el.isConnected) {
    for (const s of cands) {
      let all;
      try { all = doc.querySelectorAll(s); } catch (_) { continue; }
      if (all.length === 1 && all[0] === el) return JSON.stringify({ connected: true, visible: vis(el), own: s });
    }
    return JSON.stringify({ connected: true, visible: vis(el), own: null });
  }
  for (const s of cands) if (others(s).length === 1) return JSON.stringify({ connected: false, heal: s });
  return JSON.stringify({ connected: false, heal: null });
}"#;

/// What [`STABLE_SELECTOR_JS`] reports in `describe` mode.
#[derive(Debug, Default, serde::Deserialize)]
struct StableSelector {
    connected: bool,
    #[serde(default)]
    visible: bool,
    own: Option<String>,
    heal: Option<String>,
}

async fn backend_object_id(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
) -> Option<String> {
    let resolved: Value = client
        .send_command(
            "DOM.resolveNode",
            Some(serde_json::json!({
                "backendNodeId": backend_node_id,
                "objectGroup": "chrome-use-ref-heal",
            })),
            Some(session_id),
        )
        .await
        .ok()?;
    resolved
        .pointer("/object/objectId")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

async fn call_stable_selector(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    mode: &str,
    sel: Option<&str>,
    by_value: bool,
) -> Option<Value> {
    client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": STABLE_SELECTOR_JS,
                "arguments": [{"value": mode}, {"value": sel}],
                "returnByValue": by_value,
            })),
            Some(session_id),
        )
        .await
        .ok()
        .and_then(|v| v.get("result").cloned())
}

async fn describe_stable_selector(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
) -> Option<StableSelector> {
    let result =
        call_stable_selector(client, session_id, object_id, "describe", None, true).await?;
    serde_json::from_str(result.get("value")?.as_str()?).ok()
}

/// Current AX role + name of one node.
async fn ax_identity(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
) -> Option<(String, String)> {
    let tree: GetFullAXTreeResult = client
        .send_command_typed(
            "Accessibility.getPartialAXTree",
            &serde_json::json!({ "backendNodeId": backend_node_id, "fetchRelatives": false }),
            Some(session_id),
        )
        .await
        .ok()?;
    let node = tree
        .nodes
        .iter()
        .find(|n| n.backend_d_o_m_node_id == Some(backend_node_id))?;
    Some((extract_ax_string(&node.role), extract_ax_string(&node.name)))
}

/// Find the element that replaced a detached cached node, by the stable DOM
/// attributes the old node still carries. `None` when the cached node is still
/// in the document (a reused node whose identity changed is the #162 case, not
/// a replacement), is gone for good, or no attribute singles out one successor.
async fn heal_by_dom_identity(
    client: &CdpClient,
    session_id: &str,
    cached: i64,
) -> Option<DomHeal> {
    let object_id = backend_object_id(client, session_id, cached).await?;
    let described = describe_stable_selector(client, session_id, &object_id).await?;
    if described.connected {
        return None;
    }
    let selector = described.heal?;
    let picked = call_stable_selector(
        client,
        session_id,
        &object_id,
        "pick",
        Some(&selector),
        false,
    )
    .await?;
    let picked_id = picked.get("objectId")?.as_str()?;
    let node: Value = client
        .send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "objectId": picked_id })),
            Some(session_id),
        )
        .await
        .ok()?;
    let backend_node_id = node.pointer("/node/backendNodeId")?.as_i64()?;
    let (role, name) = ax_identity(client, session_id, backend_node_id).await?;
    Some(DomHeal {
        backend_node_id,
        hint: LocatorHint {
            role,
            name,
            selector,
        },
    })
}

/// How many live same-role elements to offer as alternatives.
const MAX_LOCATOR_HINTS: usize = 3;

/// The same-role candidates most like the ref, closest name first.
fn rank_hint_candidates(want_name: &str, same_role: &[(i64, String)]) -> Vec<(i64, String)> {
    let mut ranked: Vec<(f64, i64, String)> = same_role
        .iter()
        .map(|(id, name)| {
            (
                adaptive::string_similarity(want_name, name),
                *id,
                name.clone(),
            )
        })
        .collect();
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    ranked.into_iter().map(|(_, id, name)| (id, name)).collect()
}

/// Selectors for the visible same-role elements closest to the ref.
async fn locator_hints(
    client: &CdpClient,
    session_id: &str,
    entry: &RefEntry,
    same_role: &[(i64, String)],
) -> Vec<LocatorHint> {
    let mut hints = Vec::new();
    for (id, name) in rank_hint_candidates(&entry.name, same_role) {
        if hints.len() >= MAX_LOCATOR_HINTS {
            break;
        }
        let Some(object_id) = backend_object_id(client, session_id, id).await else {
            continue;
        };
        let Some(d) = describe_stable_selector(client, session_id, &object_id).await else {
            continue;
        };
        if let (true, true, Some(selector)) = (d.connected, d.visible, d.own) {
            hints.push(LocatorHint {
                role: entry.role.clone(),
                name,
                selector,
            });
        }
    }
    hints
}

/// Put usable locators ahead of the guard advice, so the
/// first way out the agent reads is one that keeps the guard on.
fn insert_locator_hints(err: &str, hints: &[LocatorHint]) -> String {
    if hints.is_empty() {
        return err.to_string();
    }
    let mut block = String::from(
        "Usable right now without a ref (CSS selectors that match exactly one element — \
         check the current name is the control you meant):",
    );
    for h in hints {
        block.push_str(&format!(
            "\n  [{} \"{}\"] → `{}`",
            h.role, h.name, h.selector
        ));
    }
    match err.find(REF_GUARD_ADVICE_MARKER) {
        Some(i) => format!("{}{}\n{}", &err[..i], block, &err[i..]),
        None => format!("{err}\n{block}"),
    }
}

/// Error for a ref whose identity several live elements share — the nameless
/// case, where role + name matches every control of its kind.
///
/// Refusing here is right (#162: acting on the wrong node is worse than
/// failing), but the message has to name the real problem and a way out that
/// works. A fresh `snapshot` does help: it numbers duplicates, so the new ref
/// carries the ordinal this one lacked.
fn indistinguishable_ref_error(ref_id: &str, entry: &RefEntry, candidates: usize) -> String {
    let identity = if entry.name.is_empty() {
        format!("{} with no accessible name", entry.role)
    } else {
        format!("{} \"{}\"", entry.role, entry.name)
    };
    let value_hint = match fingerprint_value(entry) {
        Some(v) => format!(
            " Its value was \"{v}\" at snapshot time, which did not single one of them out \
             either — no live candidate carries it, or more than one does."
        ),
        None => String::new(),
    };
    format!(
        "Ref {ref_id} could not be confirmed, and {candidates} elements on the page are \
         [{identity}] — they cannot be told apart, so re-anchoring would be a guess rather than \
         a recovery.{value_hint}\n\
         Fix: take a fresh `snapshot` (it numbers duplicates, so the new ref carries the ordinal \
         this one lacks), or address the element directly by CSS selector — `find` prints \
         `id` / `data-testid` / class anchors for exactly this case."
    )
}

/// A ref whose cached node is unusable (or that never had one): re-find it by
/// role + name (+ nth), then by adaptive fingerprint. A node other than the
/// recorded one is reported as a relocation; when neither finds it, the error
/// names the closest refs of the current snapshot instead of guessing.
async fn requery_stale_ref(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    ref_id: &str,
    entry: &RefEntry,
    iframe_sessions: &HashMap<String, String>,
) -> Result<i64, String> {
    let cause = match find_node_id_by_role_name(
        client,
        session_id,
        &entry.role,
        &entry.name,
        entry.nth,
        entry.frame_id.as_deref(),
        iframe_sessions,
    )
    .await
    {
        Ok(id) => {
            if entry.backend_node_id.is_some_and(|old| old != id) {
                ref_hints::record_relocation(RefRelocation {
                    ref_id: ref_id.to_string(),
                    how: RelocationHow::RoleName,
                    score: None,
                    was_role: entry.role.clone(),
                    was_name: entry.name.clone(),
                    role: entry.role.clone(),
                    name: entry.name.clone(),
                });
            }
            return Ok(id);
        }
        Err(e) => e,
    };
    let guess = match relocate_stale_ref(client, ref_id, entry, session_id, iframe_sessions).await {
        AdaptiveOutcome::Found(id) => return Ok(id),
        AdaptiveOutcome::Refused(g) => Some(*g),
        AdaptiveOutcome::Nothing => None,
    };
    let live = tokio::time::timeout(
        identity_probe_budget() * RECOVERY_BUDGET_FACTOR,
        read_live_identities(
            client,
            session_id,
            entry.frame_id.as_deref(),
            iframe_sessions,
        ),
    )
    .await
    .ok()
    .flatten();
    let suggestions = ref_suggestions(ref_map, ref_id, entry, live.as_ref(), guess.as_ref());
    let cause = match &guess {
        Some(g) => format!("{cause}. {}", guess_note(entry, g).trim_end()),
        None => cause,
    };
    Err(stale_ref_error(ref_id, entry, &cause, &suggestions))
}

/// Error for a ref that neither re-query nor fingerprint relocation could
/// resolve with confidence.
fn stale_ref_error(
    ref_id: &str,
    entry: &RefEntry,
    cause: &str,
    suggestions: &[ref_hints::RefSuggestion],
) -> String {
    format!(
        "Ref {ref_id} [{} \"{}\"] is stale: {cause} — its node is gone and no confident match \
         was found, so nothing was acted on.\n{}",
        entry.role,
        entry.name,
        ref_hints::format_suggestions(suggestions)
    )
}

/// One frame of a `Page.getFrameTree` answer: its id and loaderId, both
/// required and non-empty. Anything else is a bad or partial reply.
fn frame_and_loader(node: &Value) -> Result<(String, String), String> {
    let frame = node
        .get("frame")
        .filter(|f| f.is_object())
        .ok_or("a frame tree node has no frame")?;
    let id = frame
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("a frame in the tree has no id")?;
    let loader = frame
        .get("loaderId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("frame {id} has no loaderId"))?;
    Ok((id.to_string(), loader.to_string()))
}

/// Frame id → loaderId for every frame of a `Page.getFrameTree` answer
/// (`frameTree`), and the top frame's id. Any frame without a valid id and
/// loader — the top one or a child — makes the whole reply unusable.
fn parse_frame_tree(tree: &Value) -> Result<(String, HashMap<String, String>), String> {
    fn walk(node: &Value, out: &mut HashMap<String, String>) -> Result<(), String> {
        let (id, loader) = frame_and_loader(node)?;
        out.insert(id, loader);
        match node.get("childFrames") {
            None | Some(Value::Null) => Ok(()),
            Some(Value::Array(children)) => children.iter().try_for_each(|c| walk(c, out)),
            Some(_) => Err("childFrames is not a list".to_string()),
        }
    }
    let (main, _) = frame_and_loader(tree)?;
    let mut frames = HashMap::new();
    walk(tree, &mut frames)?;
    Ok((main, frames))
}

/// The loader of `frame` from its own out-of-process session's frame tree.
/// The reply's top frame must be `frame` itself: a reply about another frame
/// (a stale or reused session) is refused, never filed under `frame`.
fn oopif_loader(reply: &Value, frame: &str) -> Result<String, String> {
    let (id, loader) = frame_and_loader(&reply["frameTree"])?;
    if id != frame {
        return Err(format!(
            "the session for frame {frame} answered for frame {id}"
        ));
    }
    Ok(loader)
}

/// Read which document the page (and each of `frames` that runs in its own
/// out-of-process session) holds right now. One `Page.getFrameTree`, plus one
/// per such frame. Fails when the page cannot be read — under a
/// `debugger_access_denied` block, for one — or when a reply is malformed or
/// about another frame; then nothing can be confirmed.
pub async fn read_document_identity(
    client: &CdpClient,
    session_id: &str,
    iframe_sessions: &HashMap<String, String>,
    frames: &[String],
) -> Result<DocumentIdentity, String> {
    async fn frame_tree(client: &CdpClient, sid: &str) -> Result<Value, String> {
        tokio::time::timeout(
            identity_probe_budget(),
            client.send_command("Page.getFrameTree", None, Some(sid)),
        )
        .await
        .unwrap_or_else(|_| Err("reading the frame tree timed out".to_string()))
    }
    let main = frame_tree(client, session_id).await?;
    let (main_frame, frames_now) = parse_frame_tree(&main["frameTree"])?;
    let mut identity = DocumentIdentity {
        frames: frames_now,
        main_frame,
    };
    for frame in frames {
        let Some(sid) = iframe_sessions.get(frame) else {
            continue;
        };
        let oopif = frame_tree(client, sid).await?;
        let loader = oopif_loader(&oopif, frame)?;
        identity.frames.insert(frame.clone(), loader);
    }
    Ok(identity)
}

/// The error code that starts every kept-ref refusal: a precondition that
/// failed before any action, never a blocked command to recover and re-run.
pub const KEPT_REF_UNVERIFIED: &str = "kept_ref_unverified:";

/// Why a DOM-walk ref kept from before a failed capture is refused.
const DOM_SOURCED_KEPT: &str = "it came from a DOM-walk snapshot, whose node cannot be \
     confirmed as the same element, so kept DOM refs are never used";

/// The refusal for a kept ref (see [`RefMap::kept`]) that could not be held
/// to the exact element it named.
pub(crate) fn kept_ref_refusal(
    ref_map: &RefMap,
    ref_id: &str,
    entry: &RefEntry,
    why: &str,
) -> String {
    let cause = ref_map
        .kept()
        .map(|k| k.cause.as_str())
        .unwrap_or("post-action capture failed");
    format!(
        "{KEPT_REF_UNVERIFIED} Ref {ref_id} [{} \"{}\"] is from the snapshot taken before the last action, whose \
         post-action capture failed ({cause}). chrome-use could not confirm it still names that \
         element in the same document: {why}. Nothing was acted on. Do not repeat the earlier \
         action; run `snapshot -i` and use its refs.",
        entry.role, entry.name
    )
}

/// [`confirmed_backend_node_id`] for a kept ref: the cached node must still
/// carry the snapshot's role and name. Every other outcome is a refusal.
async fn confirm_kept_node(
    client: &CdpClient,
    effective_session_id: &str,
    ref_map: &RefMap,
    ref_id: &str,
    entry: &RefEntry,
) -> Result<i64, String> {
    if entry.dom_sourced {
        return Err(kept_ref_refusal(ref_map, ref_id, entry, DOM_SOURCED_KEPT));
    }
    let Some(backend_node_id) = entry.backend_node_id else {
        return Err(kept_ref_refusal(
            ref_map,
            ref_id,
            entry,
            "the ref has no node id to check",
        ));
    };
    match verify_ref_identity(client, effective_session_id, backend_node_id, ref_id, entry).await {
        RefCheck::Confirmed => Ok(backend_node_id),
        RefCheck::Suspect(_) => Err(kept_ref_refusal(
            ref_map,
            ref_id,
            entry,
            "its node is gone, could not be checked, or no longer has that role and name",
        )),
    }
}

/// A ref the map kept from before a failed post-action capture
/// ([`RefMap::kept`]) may be acted on only once this confirms, live, that the
/// page is the same target, the ref's frame and the top frame hold the same
/// documents, and its node still is the element the snapshot named. Anything
/// unconfirmed is refused — never re-anchored by role or name, which in a
/// new document would pick an element the agent never saw.
///
/// `Ok` for a map that is not kept and for a ref it does not hold (the
/// resolver reports that one as usual).
pub async fn verify_kept_ref(
    client: &CdpClient,
    session_id: &str,
    iframe_sessions: &HashMap<String, String>,
    ref_map: &RefMap,
    ref_id: &str,
) -> Result<(), String> {
    let Some(kept) = ref_map.kept() else {
        return Ok(());
    };
    let Some(entry) = ref_map.get(ref_id) else {
        return Ok(());
    };
    // Checked before anything is read: a DOM-walk ref has no accessibility
    // identity to confirm, and a node DOM.describeNode still describes may be
    // detached or another element. The resolver refuses them too
    // (`confirm_kept_node`).
    if entry.dom_sourced {
        return Err(kept_ref_refusal(ref_map, ref_id, entry, DOM_SOURCED_KEPT));
    }
    let refuse = |why: &str| kept_ref_refusal(ref_map, ref_id, entry, why);
    let frames: Vec<String> = entry.frame_id.iter().cloned().collect();
    let now = read_document_identity(client, session_id, iframe_sessions, &frames)
        .await
        .map_err(|e| refuse(&format!("the page could not be read ({e})")))?;
    kept.identity
        .check_same(&now, entry.frame_id.as_deref())
        .map_err(|e| refuse(&e))?;
    let Some(backend_node_id) = entry.backend_node_id else {
        return Err(refuse("the ref has no node id to check"));
    };
    let effective = resolve_frame_session(entry.frame_id.as_deref(), session_id, iframe_sessions);
    match verify_ref_identity(client, effective, backend_node_id, ref_id, entry).await {
        RefCheck::Confirmed => Ok(()),
        RefCheck::Suspect(_) => Err(refuse(
            "its node is gone or no longer has that role and name",
        )),
    }
}

/// Resolve a `@ref` or CSS selector to a click point. Returns
/// `(centre_x, centre_y, width, height, session_id)`. Width/height come from the
/// element's box model and feed humanize's in-bounds landing jitter; both paths
/// report the real size.
pub async fn resolve_element_center(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(f64, f64, f64, f64, String), String> {
    resolve_element_center_with(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        false,
    )
    .await
}

/// [`resolve_element_center`] for a pointer click. `clear_hover_layer`: when
/// a hover tooltip covers a top-frame `@ref`, the pointer is moved off it
/// once (trusted, humanized `mouseMoved`) before the occlusion check gives up
/// — see [`verify_click_target`]. Other callers (drag, tap, hover) keep the
/// pointer where it is.
pub(crate) async fn resolve_element_center_with(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
    clear_hover_layer: bool,
) -> Result<(f64, f64, f64, f64, String), String> {
    if semantic_pin_active(selector_or_ref) {
        let object = resolve_semantic_pin(client, session_id).await?;
        let reply = client.send_command("Runtime.callFunctionOn", Some(json!({"objectId":object,"functionDeclaration":"function(){const r=this.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2,w:r.width,h:r.height}}","returnByValue":true})),Some(session_id)).await?;
        let r = &reply["result"]["value"];
        // The box is the element's own frame's; input goes in top-frame
        // coordinates (an option list inside an in-process iframe).
        let (ox, oy) = frame_offset(client, session_id, &object).await?;
        return Ok((
            r["x"].as_f64().ok_or("semantic target has no box")? + ox,
            r["y"].as_f64().ok_or("semantic target has no box")? + oy,
            r["w"].as_f64().unwrap_or(0.0),
            r["h"].as_f64().unwrap_or(0.0),
            session_id.to_string(),
        ));
    }
    if let Some(ref_id) = parse_ref(selector_or_ref) {
        let entry = ref_map
            .get(&ref_id)
            .ok_or_else(|| ref_map.unknown_ref_error(&ref_id))?;

        let effective_session_id =
            resolve_frame_session(entry.frame_id.as_deref(), session_id, iframe_sessions);

        // Try cached backend_node_id first (fast path)
        if let Some(backend_node_id) = entry.backend_node_id {
            // Identity check: React often re-uses the same DOM node when
            // re-rendering — backendNodeId stays the same but accessibleName
            // / role changes. Without this verification, `click @e20` (saved
            // when the button said "Add post") happily clicks the *same*
            // node that now says "Post all", silently submitting the thread.
            //
            // Unconfirmed ids never reach the click: they are re-anchored by
            // role+name, then by fingerprint, then refused. Set
            // AGENT_BROWSER_VERIFY_REF=0 to skip the check (and thus the
            // relocation) entirely.
            let active_id = confirmed_backend_node_id(
                client,
                session_id,
                effective_session_id,
                ref_map,
                &ref_id,
                entry,
                backend_node_id,
                iframe_sessions,
            )
            .await?;

            let result: Result<DomGetBoxModelResult, String> = client
                .send_command_typed(
                    "DOM.getBoxModel",
                    &DomGetBoxModelParams {
                        backend_node_id: Some(active_id),
                        node_id: None,
                        object_id: None,
                    },
                    Some(effective_session_id),
                )
                .await;

            if let Ok(r) = result {
                let (x, y, w, h) = box_model_dims(&r.model);
                // Occlusion check: a transient overlay (X.com's "click
                // outside to close" mask, modal backdrop, sticky banner,
                // etc.) can land on top of our target between snapshot
                // and click. Coordinates are correct, but
                // `document.elementFromPoint(x, y)` returns the overlay
                // — and the click goes to the overlay's handler, not
                // ours. Catch it here so the user gets "occluded by
                // DIV[testid=mask]" instead of "modal silently closed +
                // thread submitted by accident".
                //
                // Set AGENT_BROWSER_VERIFY_CLICK_TARGET=0 to skip.
                if std::env::var("AGENT_BROWSER_VERIFY_CLICK_TARGET").as_deref() != Ok("0") {
                    verify_click_target(
                        client,
                        effective_session_id,
                        active_id,
                        &ref_id,
                        x,
                        y,
                        clear_hover_layer && entry.frame_id.is_none(),
                        // An out-of-process frame's box model is frame-local already.
                        entry.frame_id.is_some() && effective_session_id == session_id,
                    )
                    .await?;
                }
                return Ok((x, y, w, h, effective_session_id.to_string()));
            }
            // backend_node_id is stale; re-query the accessibility tree below
        }

        // A kept ref whose cached node is gone is refused, never re-queried.
        if ref_map.kept().is_some() {
            return Err(kept_ref_refusal(
                ref_map,
                &ref_id,
                entry,
                "its node could not be resolved on the page",
            ));
        }
        // Fallback: re-query the accessibility tree to find a fresh node by role/name.
        // If that fails, try adaptive fingerprint relocation before giving up.
        let fresh_id =
            requery_stale_ref(client, session_id, ref_map, &ref_id, entry, iframe_sessions).await?;
        let result: DomGetBoxModelResult = client
            .send_command_typed(
                "DOM.getBoxModel",
                &DomGetBoxModelParams {
                    backend_node_id: Some(fresh_id),
                    node_id: None,
                    object_id: None,
                },
                Some(effective_session_id),
            )
            .await?;
        let (x, y, w, h) = box_model_dims(&result.model);
        return Ok((x, y, w, h, effective_session_id.to_string()));
    }

    // CSS selector
    // The box size feeds humanize's landing jitter, as on the @ref path:
    // without it every CSS-selector click landed on the exact centre.
    let (x, y, w, h) = resolve_by_selector(client, session_id, selector_or_ref).await?;
    Ok((x, y, w, h, session_id.to_string()))
}

pub async fn resolve_element_object_id(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(String, String), String> {
    if semantic_pin_active(selector_or_ref) {
        return Ok((
            resolve_semantic_pin(client, session_id).await?,
            session_id.to_string(),
        ));
    }
    if let Some(ref_id) = parse_ref(selector_or_ref) {
        let entry = ref_map
            .get(&ref_id)
            .ok_or_else(|| ref_map.unknown_ref_error(&ref_id))?;

        let effective_session_id =
            resolve_frame_session(entry.frame_id.as_deref(), session_id, iframe_sessions);

        // Try cached backend_node_id first (fast path)
        if let Some(backend_node_id) = entry.backend_node_id {
            // Same identity guard as resolve_element_center — see that
            // function for why React DOM-node-reuse breaks ref-based
            // interactions if we skip this, and why an unconfirmed id is
            // re-anchored or refused rather than acted on.
            let active_id = confirmed_backend_node_id(
                client,
                session_id,
                effective_session_id,
                ref_map,
                &ref_id,
                entry,
                backend_node_id,
                iframe_sessions,
            )
            .await?;

            let result: Result<DomResolveNodeResult, String> = client
                .send_command_typed(
                    "DOM.resolveNode",
                    &DomResolveNodeParams {
                        backend_node_id: Some(active_id),
                        node_id: None,
                        object_group: Some("chrome-use".to_string()),
                    },
                    Some(effective_session_id),
                )
                .await;

            if let Ok(r) = result {
                if let Some(object_id) = r.object.object_id {
                    return Ok((object_id, effective_session_id.to_string()));
                }
            }
            // backend_node_id is stale; re-query the accessibility tree below
        }

        // A kept ref whose cached node is gone is refused, never re-queried.
        if ref_map.kept().is_some() {
            return Err(kept_ref_refusal(
                ref_map,
                &ref_id,
                entry,
                "its node could not be resolved on the page",
            ));
        }
        // Fallback: re-query the accessibility tree to find a fresh node by role/name.
        // If that fails, try adaptive fingerprint relocation before giving up.
        let fresh_id =
            requery_stale_ref(client, session_id, ref_map, &ref_id, entry, iframe_sessions).await?;
        let result: DomResolveNodeResult = client
            .send_command_typed(
                "DOM.resolveNode",
                &DomResolveNodeParams {
                    backend_node_id: Some(fresh_id),
                    node_id: None,
                    object_group: Some("chrome-use".to_string()),
                },
                Some(effective_session_id),
            )
            .await?;
        let object_id = result.object.object_id.ok_or_else(|| {
            format!(
                "No objectId for ref {ref_id}: Chrome found its node but would not hand it \
                     out, so nothing was done. Run `snapshot -i` and use a fresh ref; if this \
                     repeats inside an iframe, `frame <n>` then `snapshot -i` addresses that \
                     frame directly"
            )
        })?;
        return Ok((object_id, effective_session_id.to_string()));
    }

    // Selector fallback (CSS or XPath)
    let js = build_find_element_js(selector_or_ref);
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: js,
                return_by_value: Some(false),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;

    // A syntactically-invalid selector makes `document.querySelector` THROW.
    // With returnByValue:false, Runtime.evaluate then returns the thrown
    // DOMException as a remote object *with* an objectId — which would otherwise
    // be mistaken for "the element" and silently no-op a `.click()` on it. Treat
    // any thrown exception as a hard error so a typo'd selector fails loudly.
    if let Some(ex) = result.exception_details {
        return Err(with_coordinate_hint(
            format!("Invalid selector '{}': {}", selector_or_ref, ex.text),
            selector_or_ref,
        ));
    }

    let Some(object_id) = result.result.object_id else {
        if let Some(hint) = coordinate_hint(selector_or_ref) {
            return Err(format!("Element not found: {}\n{}", selector_or_ref, hint));
        }
        // Element not found. If the selector carries a quoted text — most often a
        // `[placeholder="…"]` — Element-Plus-style widgets render that text on an
        // inner <span>, not the real <input>, so the CSS selector matches nothing
        // and the generic "closed shadow root / cross-origin iframe" hint sends
        // people down the wrong path (#90.4). Point at the closest textual match.
        if let Some(hint) = xpath_miss_hint(selector_or_ref) {
            return Err(format!("Element not found: {}\n{}", selector_or_ref, hint));
        }
        if let Some(hint) = suggest_textual_match(client, session_id, selector_or_ref).await {
            return Err(format!("Element not found: {}. {}", selector_or_ref, hint));
        }
        return Err(format!("Element not found: {}", selector_or_ref));
    };
    Ok((object_id, session_id.to_string()))
}

/// On a CSS-selector miss, if the selector carries a quoted string (usually a
/// `placeholder`), scan the page for the closest textual match and describe it,
/// so the error nudges toward `snapshot -i` + `@ref` instead of the misleading
/// shadow/iframe explanation (#90.4). Best-effort: returns None on any failure
/// or when the selector has no quoted text to look for.
async fn suggest_textual_match(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
) -> Option<String> {
    // Pull the first quoted literal out of the selector (e.g. the value of a
    // `placeholder="…"` clause). No quoted text → nothing to search for.
    let want = extract_quoted(selector)?;
    if want.chars().count() < 2 {
        return None;
    }

    let js = format!(
        r#"
(function() {{
    var want = {want};
    function clean(s){{ return (s||'').replace(/\s+/g,' ').trim(); }}
    function vis(el){{ var r = el.getBoundingClientRect(); return r.width>0 || r.height>0; }}
    // 1. An element whose placeholder attribute holds the text (the common case:
    //    Element Plus mirrors it onto an inner span, not the <input>).
    var all = document.querySelectorAll('[placeholder]');
    for (var i = 0; i < all.length; i++) {{
        var p = all[i].getAttribute('placeholder') || '';
        if (p.indexOf(want) >= 0 && vis(all[i]))
            return {{ tag: all[i].tagName.toLowerCase(), via: 'placeholder', input: all[i].tagName === 'INPUT' || all[i].tagName === 'TEXTAREA' }};
    }}
    // 2. Any visible leaf element whose text equals/contains the wanted string.
    var leaves = document.querySelectorAll('span, div, label, button, a, p');
    for (var j = 0; j < leaves.length; j++) {{
        var el = leaves[j];
        if (el.children.length) continue;
        if (clean(el.textContent).indexOf(want) >= 0 && vis(el))
            return {{ tag: el.tagName.toLowerCase(), via: 'text', input: false }};
    }}
    return null;
}})()
"#,
        want = serde_json::to_string(&want).unwrap_or_default(),
    );

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: js,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await
        .ok()?;

    let v = result.result.value?;
    if v.is_null() {
        return None;
    }
    let tag = v.get("tag").and_then(|t| t.as_str()).unwrap_or("element");
    let via = v.get("via").and_then(|t| t.as_str()).unwrap_or("text");
    let is_input = v.get("input").and_then(|b| b.as_bool()).unwrap_or(false);
    if via == "placeholder" && !is_input {
        Some(format!(
            "No <input> matched, but a <{}> carries that placeholder \
             (Element Plus and similar render the placeholder on an inner element, \
             not the <input>). Run `snapshot -i` and act on the @ref instead of a CSS selector.",
            tag
        ))
    } else {
        Some(format!(
            "No element matched that selector, but a <{}> contains that text. \
             Run `snapshot -i` and act on the @ref (it names controls by placeholder/label).",
            tag
        ))
    }
}

/// Extract the first single- or double-quoted literal from a selector string,
/// e.g. `input[placeholder="请选择"]` → `请选择`. Returns None if unquoted.
fn extract_quoted(selector: &str) -> Option<String> {
    let bytes = selector.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if c == b'"' || c == b'\'' {
            let rest = &selector[i + 1..];
            if let Some(end) = rest.find(c as char) {
                let inner = &rest[..end];
                if !inner.is_empty() {
                    return Some(inner.to_string());
                }
            }
            return None;
        }
    }
    None
}

/// Determine which CDP session and parameters to use for an AX tree query.
/// Cross-origin iframes have a dedicated session (no frameId needed);
/// same-origin iframes use the parent session with a frameId parameter.
pub(super) fn resolve_ax_session<'a>(
    frame_id: Option<&str>,
    session_id: &'a str,
    iframe_sessions: &'a HashMap<String, String>,
) -> (serde_json::Value, &'a str) {
    if let Some(frame_id) = frame_id {
        if let Some(iframe_sid) = iframe_sessions.get(frame_id) {
            (serde_json::json!({}), iframe_sid.as_str())
        } else {
            (serde_json::json!({ "frameId": frame_id }), session_id)
        }
    } else {
        (serde_json::json!({}), session_id)
    }
}

/// Resolve the effective CDP session for an element's frame.
/// If the element's frame_id has a dedicated cross-origin iframe session, return it.
/// Otherwise, return the parent session.
fn resolve_frame_session<'a>(
    frame_id: Option<&str>,
    session_id: &'a str,
    iframe_sessions: &'a HashMap<String, String>,
) -> &'a str {
    frame_id
        .and_then(|fid| iframe_sessions.get(fid))
        .map(|s| s.as_str())
        .unwrap_or(session_id)
}

/// DOM-side identity check for a ref minted by the DOM-walk fallback (#206):
/// `DOM.describeNode` must still resolve the backend node, and its tag must be
/// the one the snapshot classified. Anything else means the page re-rendered
/// and the agent needs a fresh `snapshot`.
async fn verify_dom_sourced_ref(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
    ref_id: &str,
    entry: &RefEntry,
) -> Result<i64, String> {
    let described: Result<Value, String> = tokio::time::timeout(
        identity_probe_budget(),
        client.send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            Some(session_id),
        ),
    )
    .await
    .unwrap_or_else(|_| Err("probe timed out".to_string()));
    match described {
        Ok(v) if v.get("node").is_some() => Ok(backend_node_id),
        _ => Err(format!(
            "Ref {ref_id} ({} \"{}\", from the DOM fallback snapshot) is no longer in the \
             document — the page re-rendered. Run `snapshot -i` again and use a fresh ref.",
            entry.role, entry.name
        )),
    }
}

/// Verify that the cached backendNodeId still has the same accessible role
/// and name it had when the snapshot ran. Catches the case where React (or
/// any reconciler) reused the DOM node for a different component instance
/// — same physical node, different semantics.
///
/// Returns [`RefCheck::Confirmed`] only when the live node still matches. Every
/// other outcome — mismatch, probe timeout, CDP failure, node missing from the
/// tree — is [`RefCheck::Suspect`], carrying the error to surface if the caller
/// cannot re-anchor the ref. Treating an unfinished probe as "confirmed" is what
/// let `click @e273` activate an unrelated overflow menu (issue #162), and the
/// slow relay transport made that the *common* path, not a rare one.
/// Ask the page which secondary actions an element currently supports.
///
/// Probed live rather than read back from the snapshot that minted the ref:
/// what an element supports is state, not identity. A disclosure that was
/// collapsed when the tree was taken may be open now, and offering `expand` on
/// it would send the caller to do the opposite of what they asked.
pub async fn element_secondary_actions(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
) -> Result<(String, String, Vec<super::snapshot::SecondaryAction>), String> {
    let params = serde_json::json!({
        "backendNodeId": backend_node_id,
        "fetchRelatives": false,
    });
    let resp: GetFullAXTreeResult = tokio::time::timeout(
        identity_probe_budget(),
        client.send_command_typed("Accessibility.getPartialAXTree", &params, Some(session_id)),
    )
    .await
    .map_err(|_| "the accessibility probe timed out".to_string())??;
    let node = resp
        .nodes
        .iter()
        .find(|n| n.backend_d_o_m_node_id == Some(backend_node_id))
        .ok_or_else(|| "the element is no longer in the accessibility tree".to_string())?;
    let role = extract_ax_string(&node.role);
    let name = extract_ax_string(&node.name);
    let facts = super::snapshot::action_facts_from_properties(&node.properties);
    Ok((role, name, super::snapshot::secondary_actions(&facts)))
}

async fn verify_ref_identity(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
    ref_id: &str,
    entry: &RefEntry,
) -> RefCheck {
    // What the agent was shown, for messages; what the AX tree reports, for
    // the check itself (they differ for a ref whose name was derived).
    let (expected_role, expected_name) = (entry.role.as_str(), entry.name.as_str());
    let (ax_role, ax_name) = entry.ax_role_name();
    let params = serde_json::json!({
        "backendNodeId": backend_node_id,
        "fetchRelatives": false,
    });
    // Bounded probe: the default 30s CDP timeout was the dominant factor in the
    // "click hangs 5+ minutes" report — three CDP calls (verify + resolveNode +
    // paint-settle) at 30s each, multiplied by parallel click invocations
    // queueing on the daemon, totalled multi-minute user-visible hangs. Cap our
    // own helper, but treat exhausting the budget as "unconfirmed", not "fine".
    let resp: Result<GetFullAXTreeResult, String> = match tokio::time::timeout(
        identity_probe_budget(),
        client.send_command_typed("Accessibility.getPartialAXTree", &params, Some(session_id)),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            return RefCheck::Suspect(unconfirmed_ref_error(
                ref_id,
                expected_role,
                expected_name,
                "the accessibility probe timed out, so its identity could not be confirmed",
            ))
        }
    };
    let tree = match resp {
        Ok(tree) => tree,
        Err(_) => {
            return RefCheck::Suspect(unconfirmed_ref_error(
                ref_id,
                expected_role,
                expected_name,
                "the accessibility probe failed — the node was most likely removed",
            ))
        }
    };
    // Find the AXNode for our backendNodeId. fetchRelatives=false still
    // returns ancestors; the target node has the matching backendNodeId.
    let Some(node) = tree
        .nodes
        .iter()
        .find(|n| n.backend_d_o_m_node_id == Some(backend_node_id))
    else {
        return RefCheck::Suspect(unconfirmed_ref_error(
            ref_id,
            expected_role,
            expected_name,
            "the node is no longer in the accessibility tree",
        ));
    };
    let actual_role = extract_ax_string(&node.role);
    let actual_name = extract_ax_string(&node.name);
    if actual_role == ax_role && actual_name == ax_name {
        if !entry.name_is_own_text() {
            return RefCheck::Confirmed;
        }
        // The AX identity of a clickable `<div>` is `generic ""` whatever it
        // says, so on its own it would confirm a node a re-render handed to
        // different content. Its text is the identity: re-read it.
        return verify_own_text(client, session_id, backend_node_id, ref_id, entry).await;
    }
    if entry.ax_identity.is_some() {
        // Show the agent the AX side of both, not "was 投稿, now empty" —
        // the empty name is what the tree always said about this node.
        return RefCheck::Suspect(format!(
            "Ref {} no longer matches its snapshot. Was [{} \"{}\"] (accessibility tree: [{} \"{}\"]), \
             now [{} \"{}\"].\n\
             {}",
            ref_id,
            expected_role,
            expected_name,
            ax_role,
            ax_name,
            actual_role,
            actual_name,
            REF_RECOVERY_HINT,
        ));
    }
    RefCheck::Suspect(format!(
        "Ref {} no longer matches its snapshot. Was [{} \"{}\"], now [{} \"{}\"].\n\
         {}",
        ref_id, expected_role, expected_name, actual_role, actual_name, REF_RECOVERY_HINT,
    ))
}

/// Reads the text a cursor-interactive element was named from, the same way
/// the snapshot did (`aria-label`, `title`, its direct text, its full text) and,
/// for a label promoted to the radio it wraps, its full text. An editable
/// region is confirmed without it: what an editor holds is its state, and the
/// agent's own `type` changes it between snapshot and the next action.
const OWN_TEXT_JS: &str = r#"function() {
    const el = this;
    if (!el.isConnected) return { connected: false };
    if (el.isContentEditable) return { connected: true, editable: true };
    const text = (el.textContent || '').trim().slice(0, 100);
    const direct = Array.from(el.childNodes || [])
        .filter(n => n.nodeType === Node.TEXT_NODE)
        .map(n => n.textContent || '')
        .join(' ')
        .replace(/\s+/g, ' ')
        .trim()
        .slice(0, 100);
    const own = (el.getAttribute('aria-label') || el.getAttribute('title') || direct || text || '')
        .trim()
        .slice(0, 100);
    return { connected: true, editable: false, own: own, text: text };
}"#;

/// Whether a node's re-read text still names it as the snapshot did.
fn own_text_matches(recorded: &str, own: &str, text: &str) -> bool {
    let want = visible_text(recorded);
    !want.is_empty() && (visible_text(own) == want || visible_text(text) == want)
}

/// Confirm a ref whose name is its own visible text (see [`OWN_TEXT_JS`]).
async fn verify_own_text(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
    ref_id: &str,
    entry: &RefEntry,
) -> RefCheck {
    let unconfirmed =
        |why: &str| RefCheck::Suspect(unconfirmed_ref_error(ref_id, &entry.role, &entry.name, why));
    let read = tokio::time::timeout(identity_probe_budget(), async {
        let object_id = backend_object_id(client, session_id, backend_node_id).await?;
        let reply = client
            .send_command(
                "Runtime.callFunctionOn",
                Some(serde_json::json!({
                    "objectId": object_id,
                    "functionDeclaration": OWN_TEXT_JS,
                    "returnByValue": true,
                })),
                Some(session_id),
            )
            .await
            .ok();
        let _ = client
            .send_command(
                "Runtime.releaseObjectGroup",
                Some(serde_json::json!({ "objectGroup": "chrome-use-ref-heal" })),
                Some(session_id),
            )
            .await;
        reply?.pointer("/result/value").cloned()
    })
    .await;
    let Ok(Some(v)) = read else {
        return unconfirmed("its text could not be read to confirm it is the same element");
    };
    if v.get("connected").and_then(Value::as_bool) != Some(true) {
        return unconfirmed("the node is no longer in the document");
    }
    if v.get("editable").and_then(Value::as_bool) == Some(true) {
        return RefCheck::Confirmed;
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let (own, text) = (s("own"), s("text"));
    if own_text_matches(&entry.name, &own, &text) {
        return RefCheck::Confirmed;
    }
    let now = if own.is_empty() { text } else { own };
    RefCheck::Suspect(format!(
        "Ref {} no longer matches its snapshot. Was [{} \"{}\"], the same node now reads \"{}\" — \
         the page re-used it for different content.\n\
         {}",
        ref_id,
        entry.role,
        entry.name,
        visible_text(&now),
        REF_RECOVERY_HINT,
    ))
}

/// Error for a ref whose cached node could not be confirmed *and* could not be
/// re-anchored by role+name or fingerprint.
fn unconfirmed_ref_error(
    ref_id: &str,
    expected_role: &str,
    expected_name: &str,
    why: &str,
) -> String {
    format!(
        "Ref {} could not be resolved to the element it named [{} \"{}\"]: {}, \
         {NOT_ON_PAGE}.\n\
         {}",
        ref_id, expected_role, expected_name, why, REF_RECOVERY_HINT,
    )
}

const NOT_ON_PAGE: &str = "and no element with that role and name is on the page now";
const REANCHOR_UNFINISHED: &str =
    "and re-reading the accessibility tree to re-anchor it did not finish in time";
const REF_GUARD_ADVICE_MARKER: &str = "Keep ref verification enabled";

const REF_RECOVERY_HINT: &str =
    "The element identity changed or could not be confirmed. Nothing was acted on. \
     Take a fresh `snapshot -i` and use the current ref. On dynamic forms, narrow to \
     the current dialog and use a unique stable CSS selector or a scoped semantic \
     locator. Keep ref verification enabled; do not retry a stale ref or replace \
     trusted input with a DOM click.";

/// At the moment we'd dispatch the click, ask the page itself which element
/// occupies (x, y). If it's not our target (and not a descendant or
/// ancestor), an overlay has appeared between snapshot and click — we'd
/// silently click the overlay otherwise. Returns Err with details about
/// the occluding element so the caller can wait + re-snapshot.
///
/// Implemented as a single Runtime.callFunctionOn: resolve the cached
/// backendNodeId to a remote object, then run a function on it that
/// compares with elementFromPoint. The function returns null when the
/// click is safe and a JSON string with diagnostic info when it isn't.
///
/// A hover tooltip (`role=tooltip`, `popover=hint`) is shown because the
/// pointer still rests on the control it describes, often the neighbour the
/// previous action clicked (#847); waiting never clears it. With
/// `clear_hover_layer` the pointer is moved once, through the ordinary
/// humanized trusted `Input.dispatchMouseEvent` path, to a point the probe
/// found outside the tooltip, the target and that control, then the check
/// runs again. The probe only reads layout (isolated world, as every
/// `DOM.resolveNode` object is); nothing is written to the page.
/// Where the frame holding `object_id` sits in the top frame's viewport, in
/// CSS px; `(0, 0)` for a node of the top frame (or when it cannot be read).
/// Input events and `DOM.getBoxModel` use top-frame coordinates, while a
/// hit-test (`elementFromPoint`) in a child frame's own document needs
/// frame-local ones. Matters for an in-process child frame (same-site,
/// cross-origin: login.aliexpress.com inside www.aliexpress.com), whose
/// nodes share the page's session.
pub(crate) async fn frame_offset(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
) -> Result<(f64, f64), String> {
    // The rect is the axis-aligned box, so the top frame's side is the box
    // around the border quad (a rotated node's first vertex is not its
    // corner). Each read is bounded: a stalled page must not hold a click.
    const LOCAL_ORIGIN_JS: &str =
        "function(){const w=this.ownerDocument&&this.ownerDocument.defaultView;\
        if(!w||w===w.top)return null;const e=this.nodeType===1?this:this.parentElement;\
        if(!e)return null;const r=e.getBoundingClientRect();return [r.left,r.top]}";
    const BUDGET: std::time::Duration = std::time::Duration::from_millis(1000);
    let failed = |what: &str| format!("could not place the target inside its frame ({what})");
    let local = tokio::time::timeout(
        BUDGET,
        client.send_command(
            "Runtime.callFunctionOn",
            Some(json!({"objectId": object_id, "functionDeclaration": LOCAL_ORIGIN_JS, "returnByValue": true})),
            Some(session_id),
        ),
    )
    .await
    .map_err(|_| failed("its frame did not answer"))?
    .map_err(|e| failed(&e))?;
    let value = &local["result"]["value"];
    if value.is_null() {
        return Ok((0.0, 0.0));
    }
    let (lx, ly) = value
        .as_array()
        .and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)))
        .ok_or_else(|| failed("no box in its frame"))?;
    let model = tokio::time::timeout(
        BUDGET,
        client.send_command(
            "DOM.getBoxModel",
            Some(json!({"objectId": object_id})),
            Some(session_id),
        ),
    )
    .await
    .map_err(|_| failed("the page did not answer"))?
    .map_err(|e| failed(&e))?;
    let quad: Vec<f64> = model["model"]["border"]
        .as_array()
        .map(|q| q.iter().filter_map(|v| v.as_f64()).collect())
        .unwrap_or_default();
    if quad.len() != 8 {
        return Err(failed("no box in the page"));
    }
    let bx = quad
        .iter()
        .step_by(2)
        .copied()
        .fold(f64::INFINITY, f64::min);
    let by = quad
        .iter()
        .skip(1)
        .step_by(2)
        .copied()
        .fold(f64::INFINITY, f64::min);
    Ok((bx - lx, by - ly))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn verify_click_target(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
    ref_id: &str,
    x: f64,
    y: f64,
    clear_hover_layer: bool,
    in_child_frame: bool,
) -> Result<(), String> {
    use serde::Deserialize;

    // Resolve once. backendNodeId is stable across renders; only the
    // element under (x, y) is what changes when an overlay flickers.
    let resolve_params = DomResolveNodeParams {
        backend_node_id: Some(backend_node_id),
        node_id: None,
        object_group: Some("chrome-use-occlusion".to_string()),
    };
    let resolve_fut = client.send_command_typed::<_, serde_json::Value>(
        "DOM.resolveNode",
        &resolve_params,
        Some(session_id),
    );
    let Ok(resolve_resp) =
        tokio::time::timeout(std::time::Duration::from_millis(500), resolve_fut).await
    else {
        return Ok(());
    };
    let Ok(resolved) = resolve_resp else {
        return Ok(());
    };
    let Some(object_id) = resolved
        .get("object")
        .and_then(|o| o.get("objectId"))
        .and_then(|v| v.as_str())
    else {
        return Ok(());
    };

    // Auto-retry on transient occlusion. Many real-world overlays
    // (modal backdrops, focus rings, click-outside masks) blink in for
    // a frame or two during state transitions and clear on their own.
    // Without retries the user gets an "occluded" error and has to
    // wrap every click in their own retry loop. With retries the
    // common case is invisible — only persistent overlays surface.
    //
    // AGENT_BROWSER_OCCLUSION_RETRIES         (default 3, 0 disables)
    // AGENT_BROWSER_OCCLUSION_RETRY_DELAY_MS  (default 200)
    let max_retries: u32 = std::env::var("AGENT_BROWSER_OCCLUSION_RETRIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let retry_delay_ms: u64 = std::env::var("AGENT_BROWSER_OCCLUSION_RETRY_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);

    #[derive(Deserialize)]
    struct Occluder {
        tag: Option<String>,
        testid: Option<String>,
        role: Option<String>,
        #[serde(rename = "ariaLabel")]
        aria_label: Option<String>,
        text: Option<String>,
        reason: Option<String>,
        /// The occluder is (inside) a hover layer such as a tooltip.
        #[serde(default)]
        hover: bool,
        /// Where the pointer can rest off that layer, when the probe found one.
        rest: Option<RestPoint>,
    }
    #[derive(Deserialize)]
    struct RestPoint {
        x: f64,
        y: f64,
    }

    // function(x, y, px, py) { ... } where `this` is the target element and
    // (px, py) is where the pointer last landed.
    // Return null  → click is safe.
    // Return JSON  → describes the occluding element.
    let function_decl = OCCLUSION_PROBE_JS;

    let mut last_occ: Option<Occluder>;
    let mut moved_off: Option<(f64, f64)> = None;
    let mut retries_left = max_retries;
    // The probe hit-tests in the target's own document: a child frame's
    // needs frame-local coordinates (x, y and the cursor are top-frame).
    // An offset that cannot be read skips the probe, as a probe that cannot
    // run does: the click point itself comes from the box model.
    let (ox, oy) = if in_child_frame {
        match frame_offset(client, session_id, object_id).await {
            Ok(offset) => offset,
            Err(_) => return Ok(()),
        }
    } else {
        (0.0, 0.0)
    };
    let (x, y) = (x - ox, y - oy);
    loop {
        let (px, py) = super::humanize::last_cursor();
        let (px, py) = (px - ox, py - oy);
        let call_params = serde_json::json!({
            "objectId": object_id,
            "functionDeclaration": function_decl,
            "arguments": [{"value": x}, {"value": y}, {"value": px}, {"value": py}],
            "returnByValue": true,
        });
        let call_fut = client.send_command_typed::<_, serde_json::Value>(
            "Runtime.callFunctionOn",
            &call_params,
            Some(session_id),
        );
        let Ok(call_resp) =
            tokio::time::timeout(std::time::Duration::from_millis(500), call_fut).await
        else {
            return Ok(()); // probe itself stalled — fall through to click
        };
        let Ok(call_result) = call_resp else {
            return Ok(());
        };
        let value = call_result.get("result").and_then(|r| r.get("value"));
        let json_str = match value {
            Some(serde_json::Value::String(s)) => s.clone(),
            // null / undefined → element at point IS our target. Safe.
            _ => return Ok(()),
        };
        let occ: Occluder = match serde_json::from_str(&json_str) {
            Ok(v) => v,
            Err(_) => return Ok(()),
        };
        let rest = occ.rest.as_ref().map(|p| (p.x + ox, p.y + oy));
        let hover = occ.hover;
        last_occ = Some(occ);
        if let (true, true, None, Some((rx, ry))) = (clear_hover_layer, hover, moved_off, rest) {
            super::interaction::move_pointer(client, session_id, rx, ry)
                .await
                .map_err(|e| {
                    format!(
                        "click stopped before press: moving the pointer off the tooltip over \
                         {ref_id} failed ({e}); no mouse button was sent"
                    )
                })?;
            moved_off = Some((rx, ry));
            // The tooltip hides on its own leave delay and fade.
            retries_left = max_retries.max(1);
            tokio::time::sleep(std::time::Duration::from_millis(retry_delay_ms)).await;
            continue;
        }
        if retries_left == 0 {
            break;
        }
        retries_left -= 1;
        tokio::time::sleep(std::time::Duration::from_millis(retry_delay_ms)).await;
    }

    // All retries exhausted — overlay is sticky. Build the descriptive error.
    let occ = last_occ.expect("loop ran at least once");
    if let Some(reason) = occ.reason {
        return Err(format!(
            "Ref {} cannot be clicked at its computed position: {}. \
             The element may have moved off-screen — re-run snapshot.",
            ref_id, reason
        ));
    }
    let mut desc = occ.tag.unwrap_or_else(|| "unknown".to_string());
    if let Some(t) = occ.testid {
        desc.push_str(&format!("[testid={}]", t));
    }
    if let Some(r) = occ.role {
        desc.push_str(&format!("[role={}]", r));
    }
    if let Some(a) = occ.aria_label {
        desc.push_str(&format!("[aria-label=\"{}\"]", a));
    }
    if let Some(t) = occ.text {
        if !t.is_empty() {
            desc.push_str(&format!(" text=\"{}\"", t));
        }
    }
    let waited_ms = (max_retries as u64) * retry_delay_ms;
    let moved = match moved_off {
        Some((rx, ry)) => format!(
            " The pointer was moved off it to ({rx:.0}, {ry:.0}) first and it stayed, so it \
             is not just a hover tooltip of the control under the pointer."
        ),
        None => String::new(),
    };
    Err(format!(
        "Ref {} is occluded by {} at the click point (still occluded after \
         {} retries / {}ms).{} A persistent overlay is in the way — \
         re-run snapshot, dismiss the overlay, or set \
         AGENT_BROWSER_VERIFY_CLICK_TARGET=0 to bypass.",
        ref_id, desc, max_retries, waited_ms, moved,
    ))
}

/// The occlusion probe run on the target (`this`) by [`verify_click_target`].
/// Read-only: `elementFromPoint` and layout reads, no DOM writes, no listeners.
/// For an occluder inside a hover layer it also reports `hover` and, when it
/// finds one, a `rest` point for the pointer: inside the viewport, outside the
/// layer, the target and the control under the last pointer position, and on
/// nothing interactive (which could open another tooltip).
///
/// A document reports the shadow host for a point over anything in its shadow
/// tree, and `contains` stops at a shadow root, so a button inside a custom
/// element used to look covered by its own host (#905). The probe follows the
/// target's chain of shadow roots down from that host, open or closed, and
/// reports a cover only when something else is on top inside one of them.
///
/// The host is also what every tree reports for a point over text the page
/// put in the element (`<ve-button>Label</ve-button>` around
/// `<button><slot></slot></button>`): the text is the host's child, laid out
/// inside the target (#992). So inside a root the probe takes the topmost
/// element of that root, and none means only the host itself is there. A
/// slotted element is a child of the host too; it counts as part of the
/// target when the slot it is assigned to is inside the target.
pub(crate) const OCCLUSION_PROBE_JS: &str = r#"function(x, y, px, py) {
    const doc = this.ownerDocument || document;
    let at = doc.elementFromPoint(x, y);
    if (!at) return JSON.stringify({reason:'no-element-at-point'});
    const slots = [];
    for (let r = this.getRootNode ? this.getRootNode() : null; r && r.host; r = r.host.getRootNode()) slots.push(...r.querySelectorAll('slot'));
    const slottedInside = (node) => {
        for (let n = node, hops = 0; n && hops < 256; hops++) {
            if (n === this) return true;
            const slot = slots.find((s) => s.assignedNodes().includes(n));
            n = slot || n.parentNode || n.host;
        }
        return false;
    };
    for (let depth = 0; depth < 16; depth++) {
        if (at === this || this.contains(at) || at.contains(this) || slottedInside(at)) return null;
        let root = this.getRootNode ? this.getRootNode() : null;
        while (root && root.host && root.host !== at) root = root.host.getRootNode();
        if (!root || root.host !== at || typeof root.elementsFromPoint !== 'function') break;
        const inner = root.elementsFromPoint(x, y).find((e) => e !== at && e.getRootNode() === root);
        if (!inner) return null;
        at = inner;
    }
    const out = {
        tag: at.tagName,
        testid: (at.dataset && at.dataset.testid) || null,
        role: at.getAttribute('role'),
        ariaLabel: at.getAttribute('aria-label'),
        text: ((at.textContent||'').trim().slice(0, 60))
    };
    const hoverSel = '[role="tooltip"],[popover="hint"]';
    const layer = at.closest(hoverSel);
    const el = this.nodeType === 1 ? this : this.parentElement;
    if (!layer || !el || layer.contains(el)) return JSON.stringify(out);
    out.hover = true;
    const w = doc.defaultView, vw = w.innerWidth, vh = w.innerHeight;
    const t = layer.getBoundingClientRect(), r = el.getBoundingClientRect();
    const controls = 'a,button,input,select,textarea,summary,label,iframe,[contenteditable],[tabindex],[title],[aria-describedby],[role="button"],[role="link"],[role="menuitem"],[role="tab"],[role="option"],[role="checkbox"],[role="radio"],[role="switch"],[role="slider"]';
    let trigger = null;
    if (Number.isFinite(px) && Number.isFinite(py)) {
        const under = doc.elementFromPoint(px, py);
        if (under && under !== doc.body && under !== doc.documentElement) trigger = (under.closest(controls) || under).getBoundingClientRect();
    }
    const inside = (q, qx, qy, pad) => !!q && qx >= q.left - pad && qx <= q.right + pad && qy >= q.top - pad && qy <= q.bottom + pad;
    const cx = r.left + r.width / 2, cy = r.top + r.height / 2;
    const dirs = [[0,1],[0,-1],[1,0],[-1,0],[1,1],[-1,1],[1,-1],[-1,-1]];
    for (const d of [24, 48, 96, 160]) for (const [dx, dy] of dirs) {
        const qx = dx ? (dx > 0 ? r.right + d : r.left - d) : cx;
        const qy = dy ? (dy > 0 ? r.bottom + d : r.top - d) : cy;
        if (qx < 2 || qy < 2 || qx > vw - 2 || qy > vh - 2) continue;
        if (inside(t, qx, qy, 8) || inside(r, qx, qy, 4) || inside(trigger, qx, qy, 8)) continue;
        const hit = doc.elementFromPoint(qx, qy);
        if (!hit || hit.closest(controls) || hit.closest(hoverSel) || hit.closest('[popover],dialog')) continue;
        out.rest = {x: qx, y: qy};
        break;
    }
    return JSON.stringify(out);
}"#;

/// Re-query the accessibility tree to find a node matching role+name+nth,
/// returning its fresh backendDOMNodeId. This uses the same data source
/// (Accessibility.getFullAXTree) that built the ref map during snapshot,
/// so role/name matching is guaranteed to be consistent.
async fn find_node_id_by_role_name(
    client: &CdpClient,
    session_id: &str,
    role: &str,
    name: &str,
    nth: Option<usize>,
    frame_id: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<i64, String> {
    let (ax_params, effective_session_id) =
        resolve_ax_session(frame_id, session_id, iframe_sessions);
    let ax_tree: GetFullAXTreeResult = client
        .send_command_typed(
            "Accessibility.getFullAXTree",
            &ax_params,
            Some(effective_session_id),
        )
        .await?;

    let nth_index = nth.unwrap_or(0);
    let mut match_count: usize = 0;

    for node in &ax_tree.nodes {
        if node.ignored.unwrap_or(false) {
            continue;
        }
        let node_role = extract_ax_string(&node.role);
        let node_name = extract_ax_string(&node.name);
        if node_role == role && node_name == name {
            if match_count == nth_index {
                return node.backend_d_o_m_node_id.ok_or_else(|| {
                    format!(
                        "AX node has no backendDOMNodeId for role={} name={}",
                        role, name
                    )
                });
            }
            match_count += 1;
        }
    }

    Err(format!(
        "Could not locate element with role={} name={}",
        role, name
    ))
}

pub(super) fn extract_ax_string(value: &Option<AXValue>) -> String {
    match value {
        Some(v) => match &v.value {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        },
        None => String::new(),
    }
}

/// Build a JS expression that finds a DOM element by CSS selector or XPath.
/// The XPath expression a selector denotes, if it is one. An explicit `xpath=`
/// prefix always wins; a bare selector that starts like a location path (`//`,
/// `/`, `(`, `./`, `..`) is XPath too — none of those can begin a CSS
/// selector, and feeding `//*[contains(text(),'x')]` to `querySelector` used to
/// throw, fall through to the visible-text matcher, and report the row as
/// "not found" even though it was right there (issue #202).
pub(crate) fn xpath_of(selector: &str) -> Option<&str> {
    if let Some(x) = selector.strip_prefix("xpath=") {
        return Some(x);
    }
    let t = selector.trim_start();
    if t.starts_with('/') || t.starts_with('(') || t.starts_with("./") || t.starts_with("..") {
        return Some(selector);
    }
    None
}

/// A "selector" that is really a viewport coordinate (`767`, `767 340`,
/// `767,340`, `x=50 y=50`) names no element; say how to pass a point (#662).
pub(crate) fn coordinate_hint(selector: &str) -> Option<String> {
    let s = selector.trim();
    let numeric = |t: &str| {
        let t = t.trim_start_matches("x=").trim_start_matches("y=");
        !t.is_empty() && t.parse::<f64>().is_ok()
    };
    let parts: Vec<&str> = s
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 2 || !parts.iter().all(|p| numeric(p)) {
        return None;
    }
    Some(format!(
        "Hint: `{s}` is a coordinate, not a selector. `click` and `hover` take a viewport point \
         as two numbers: `click <x> <y>` / `hover <x> <y>` (e.g. `hover 767 340`); in MCP pass \
         `x` and `y` instead of `selector`."
    ))
}

fn with_coordinate_hint(error: String, selector: &str) -> String {
    match coordinate_hint(selector) {
        Some(hint) => format!("{error}\n{hint}"),
        None => error,
    }
}

/// The XPath `text()` gotcha, spelled out for the error message. `text()` is a
/// node-set; `contains(text(), …)` string-converts only its FIRST node, so a
/// row rendered as `<div>{a} - {b}</div>` (three sibling text nodes) or a label
/// nested in a child element never matches — the row is visible, open, in the
/// light DOM, and the selector still misses (issue #202).
pub(crate) fn xpath_miss_hint(selector: &str) -> Option<String> {
    let xpath = xpath_of(selector)?;
    if !xpath.contains("text()") {
        return None;
    }
    Some(
        "Hint: XPath `text()` matches only the FIRST direct text node of an element, so text \
         split across nodes (React `{a} - {b}`) or nested in a child never matches. Use \
         `contains(normalize-space(.), '…')` on the element instead, or skip XPath: `find \
         \"<label>\"` / `text=<label>` / `snapshot -i` and act on the @ref."
            .to_string(),
    )
}

fn build_find_element_js(selector: &str) -> String {
    if let Some(xpath) = xpath_of(selector) {
        return format!(
            "document.evaluate({}, document, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue",
            serde_json::to_string(xpath).unwrap_or_default()
        );
    }
    // Bare string (or explicit `text=`): try CSS first, then fall back to
    // matching an interactive element by its VISIBLE TEXT. snapshot exposes
    // buttons/links by their name, so `click "購入手続きへ"` should resolve by
    // that label — previously it was fed straight to `querySelector` as CSS and
    // failed as an invalid selector even though the button was right there
    // (issue #24-B). CSS still wins when it matches, so existing selectors are
    // unaffected; nested/non-ASCII labels now resolve too.
    let text_only = selector.strip_prefix("text=");
    let force_text = text_only.is_some();
    let sel_json = serde_json::to_string(selector).unwrap_or_default();
    let want_json = serde_json::to_string(text_only.unwrap_or(selector)).unwrap_or_default();
    format!(
        r#"(() => {{
  const sel = {sel};
  const css = {force_text} ? null : (() => {{ try {{ return document.querySelector(sel); }} catch (_e) {{ return null; }} }})();
  if (css) return css;
  const norm = s => (s == null ? '' : String(s)).replace(/\s+/g, ' ').trim();
  const w = norm({want}); if (!w) return null;
  const wl = w.toLowerCase();
  const interactive = Array.from(document.querySelectorAll(
    'button,a,[role=button],[role=link],[role=menuitem],[role=tab],[role=option],input[type=submit],input[type=button],input[type=reset],summary,label,[onclick]'));
  const textOf = e => norm(e.innerText || e.textContent) || norm(e.value) ||
    norm(e.getAttribute && e.getAttribute('aria-label')) || norm(e.getAttribute && e.getAttribute('title'));
  let hit = interactive.find(e => textOf(e) === w) || interactive.find(e => textOf(e).toLowerCase().includes(wl));
  if (hit) return hit;
  const leaves = Array.from(document.querySelectorAll('*')).filter(e => !e.children.length);
  return leaves.find(e => norm(e.textContent) === w) || leaves.find(e => norm(e.textContent).toLowerCase().includes(wl)) || null;
}})()"#,
        sel = sel_json,
        want = want_json,
        force_text = force_text
    )
}

/// Prefix of the refusal for a selector that matches several elements; the
/// error envelope maps it to the `selector_ambiguous` code.
pub const SELECTOR_AMBIGUOUS_PREFIX: &str = "selector_ambiguous:";

/// How many of an ambiguous selector's matches the refusal describes.
const AMBIGUOUS_SHOWN: usize = 5;

/// Count what a CSS selector or XPath matches and describe the first few
/// matches. `null` when it matches at most one element or does not parse (the
/// action reports that itself).
fn build_ambiguity_probe_js(selector: &str) -> String {
    let list = match xpath_of(selector) {
        Some(xpath) => format!(
            "(() => {{ const r = document.evaluate({}, document, null, \
             XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null); const a = []; \
             for (let i = 0; i < r.snapshotLength; i++) a.push(r.snapshotItem(i)); return a; }})()",
            serde_json::to_string(xpath).unwrap_or_default()
        ),
        None => format!(
            "Array.from(document.querySelectorAll({}))",
            serde_json::to_string(selector).unwrap_or_default()
        ),
    };
    format!(
        r#"(() => {{
  let els;
  try {{ els = {list}; }} catch (_e) {{ return null; }}
  els = els.filter(e => e && e.nodeType === 1);
  if (els.length < 2) return null;
  const norm = s => (s == null ? '' : String(s)).replace(/[\u200B-\u200D\u2060\uFEFF]/g, '').replace(/\s+/g, ' ').trim();
  const matches = els.slice(0, {shown}).map(e => {{
    const r = e.getBoundingClientRect();
    const st = getComputedStyle(e);
    const text = norm(e.innerText || e.textContent) || norm(e.getAttribute('aria-label')) || norm(e.value);
    return {{
      tag: e.tagName.toLowerCase(),
      text: text.length > 40 ? text.slice(0, 40) + '…' : text,
      x: Math.round(r.x + r.width / 2), y: Math.round(r.y + r.height / 2),
      w: Math.round(r.width), h: Math.round(r.height),
      visible: r.width > 0 && r.height > 0 && st.visibility !== 'hidden' && st.display !== 'none',
    }};
  }});
  return {{ count: els.length, matches }};
}})()"#,
        list = list,
        shown = AMBIGUOUS_SHOWN,
    )
}

/// Whether an action's selector is subject to the one-match rule: a CSS
/// selector or XPath. A `@ref`, a semantic pin and `text=` name one element by
/// construction or have their own matching, and `AGENT_BROWSER_STRICT_SELECTORS=0`
/// (in the daemon's environment, so set when the session starts) restores
/// first-match for scripts written against it.
pub fn selector_needs_unique_match(selector: &str) -> bool {
    if std::env::var("AGENT_BROWSER_STRICT_SELECTORS").as_deref() == Ok("0") {
        return false;
    }
    !(selector.trim().is_empty()
        || parse_ref(selector).is_some()
        || semantic_pin_active(selector)
        || selector.starts_with("text="))
}

/// The refusal text for a selector the probe found several matches for.
pub(crate) fn ambiguous_selector_message(selector: &str, probe: &Value) -> Option<String> {
    let count = probe.get("count").and_then(Value::as_u64)?;
    if count < 2 {
        return None;
    }
    let mut lines = String::new();
    for (i, m) in probe
        .get("matches")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let s = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("");
        let n = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
        let hidden = if m.get("visible").and_then(Value::as_bool) == Some(false) {
            ", hidden"
        } else {
            ""
        };
        lines.push_str(&format!(
            "  [{i}] <{}> {:?} at ({},{}) {}x{}{hidden}\n",
            s("tag"),
            s("text"),
            n("x"),
            n("y"),
            n("w"),
            n("h"),
        ));
    }
    let more = (count as usize)
        .checked_sub(AMBIGUOUS_SHOWN)
        .filter(|n| *n > 0)
        .map(|n| format!("  … and {n} more\n"))
        .unwrap_or_default();
    let quoted = serde_json::to_string(selector).unwrap_or_default();
    Some(format!(
        "{SELECTOR_AMBIGUOUS_PREFIX} `{selector}` matches {count} elements, so nothing was done \
         — acting on the first one is how a click lands on the wrong control.\n\
         {lines}{more}\
         Narrow the selector until it matches one element, act on a @ref from `snapshot -i`, or \
         pick one by its index above: `find nth <index> {quoted} <action>` \
         (`find first` / `find last` for the ends).\n\
         (Scripts written for first-match: AGENT_BROWSER_STRICT_SELECTORS=0, read when the \
         session's daemon starts.)"
    ))
}

/// Refuse a selector that matches more than one element. `Ok` when it matches
/// one, none (the action reports the miss) or cannot be probed.
pub async fn refuse_ambiguous_selector(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
) -> Result<(), String> {
    if !selector_needs_unique_match(selector) {
        return Ok(());
    }
    let Ok(result) = client
        .send_command_typed::<_, EvaluateResult>(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: build_ambiguity_probe_js(selector),
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await
    else {
        return Ok(());
    };
    match result.result.value {
        Some(probe) => match ambiguous_selector_message(selector, &probe) {
            Some(msg) => Err(msg),
            None => Ok(()),
        },
        None => Ok(()),
    }
}

/// Build a JS expression that counts matching DOM elements by CSS selector or XPath.
fn build_count_elements_js(selector: &str) -> String {
    if let Some(xpath) = xpath_of(selector) {
        format!(
            "document.evaluate({}, document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null).snapshotLength",
            serde_json::to_string(xpath).unwrap_or_default()
        )
    } else {
        format!(
            "document.querySelectorAll({}).length",
            serde_json::to_string(selector).unwrap_or_default()
        )
    }
}

fn build_selector_js(selector: &str) -> String {
    let find_expr = build_find_element_js(selector);
    format!(
        r#"(() => {{
            const el = {find_expr};
            if (!el) return null;
            const rect = el.getBoundingClientRect();
            return {{ x: rect.x + rect.width / 2, y: rect.y + rect.height / 2, w: rect.width, h: rect.height }};
        }})()"#,
    )
}

/// Where a `scroll --until` target sits relative to the viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportProbe {
    /// The target exists in the document at all.
    pub found: bool,
    /// Some part of its box intersects the viewport.
    pub in_viewport: bool,
    /// Viewport-relative centre of its box (CSS px); meaningful when `found`.
    pub x: f64,
    pub y: f64,
}

/// Measures `this` against the viewport. Shared by the selector and the @ref
/// paths so both answer "in view" by the same rule.
const VIEWPORT_RECT_FN: &str = "function() { const r = this.getBoundingClientRect(); \
     return { top: r.top, left: r.left, w: r.width, h: r.height, \
              vw: window.innerWidth, vh: window.innerHeight }; }";

/// Whether a box intersects the viewport. A zero-size box (display:none, an
/// empty leaf) never counts: scrolling cannot bring it into view, and saying
/// it was found would hand the agent something it cannot click.
pub(crate) fn rect_in_viewport(top: f64, left: f64, w: f64, h: f64, vw: f64, vh: f64) -> bool {
    w > 0.0 && h > 0.0 && top < vh && top + h > 0.0 && left < vw && left + w > 0.0
}

fn viewport_probe_from(v: &Value) -> ViewportProbe {
    let num = |k: &str| v.get(k).and_then(|x| x.as_f64());
    match (
        num("top"),
        num("left"),
        num("w"),
        num("h"),
        num("vw"),
        num("vh"),
    ) {
        (Some(top), Some(left), Some(w), Some(h), Some(vw), Some(vh)) => ViewportProbe {
            found: true,
            in_viewport: rect_in_viewport(top, left, w, h, vw, vh),
            x: left + w / 2.0,
            y: top + h / 2.0,
        },
        _ => ViewportProbe {
            found: false,
            in_viewport: false,
            x: 0.0,
            y: 0.0,
        },
    }
}

/// Probe whether `selector_or_ref` exists and is in the viewport, for
/// `scroll --until`. CSS / XPath / `text=` / bare-label
/// targets go through the same finder `click` uses; an `@ref` goes through the
/// ref map. A target that is simply absent is `found: false`, not an error —
/// the caller keeps scrolling; only an invalid selector or an unknown ref
/// errors, because no amount of scrolling fixes those.
pub async fn probe_viewport(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<ViewportProbe, String> {
    if parse_ref(selector_or_ref).is_some() || semantic_pin_active(selector_or_ref) {
        let (object_id, effective_session_id) = resolve_element_object_id(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await?;
        let result: EvaluateResult = client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: VIEWPORT_RECT_FN.to_string(),
                    object_id: Some(object_id),
                    arguments: None,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(&effective_session_id),
            )
            .await?;
        return Ok(viewport_probe_from(
            &result.result.value.unwrap_or(Value::Null),
        ));
    }

    let js = format!(
        "(() => {{ const el = {find}; if (!el) return null; return ({rect}).call(el); }})()",
        find = build_find_element_js(selector_or_ref),
        rect = VIEWPORT_RECT_FN,
    );
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: js,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;
    if let Some(ex) = result.exception_details {
        return Err(format!(
            "Invalid selector '{}': {}",
            selector_or_ref, ex.text
        ));
    }
    Ok(viewport_probe_from(
        &result.result.value.unwrap_or(Value::Null),
    ))
}

async fn resolve_by_selector(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
) -> Result<(f64, f64, f64, f64), String> {
    let js = build_selector_js(selector);

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: js,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;

    // A syntactically-invalid CSS selector makes querySelector throw — surface
    // that as "invalid selector" rather than a misleading "element not found".
    if let Some(ex) = result.exception_details {
        return Err(with_coordinate_hint(
            format!("Invalid selector '{}': {}", selector, ex.text),
            selector,
        ));
    }

    let val = result.result.value.unwrap_or(Value::Null);
    let x = val.get("x").and_then(|v| v.as_f64());
    let y = val.get("y").and_then(|v| v.as_f64());

    let w = val.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let h = val.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
    match (x, y) {
        (Some(x), Some(y)) => Ok((x, y, w, h)),
        _ => match xpath_miss_hint(selector).or_else(|| coordinate_hint(selector)) {
            Some(hint) => Err(format!("Element not found: {}\n{}", selector, hint)),
            None => Err(format!("Element not found: {}", selector)),
        },
    }
}

fn box_model_center(model: &BoxModel) -> (f64, f64) {
    // content quad: [x1,y1, x2,y2, x3,y3, x4,y4]
    if model.content.len() >= 8 {
        let x = (model.content[0] + model.content[2] + model.content[4] + model.content[6]) / 4.0;
        let y = (model.content[1] + model.content[3] + model.content[5] + model.content[7]) / 4.0;
        (x, y)
    } else {
        (0.0, 0.0)
    }
}

/// Centre plus width/height of the content box, derived from the quad's
/// bounding extent. Width/height feed humanize's in-bounds landing jitter; a
/// degenerate quad yields zero size, which the jitter treats as "land on
/// centre" (no jitter).
fn box_model_dims(model: &BoxModel) -> (f64, f64, f64, f64) {
    let (cx, cy) = box_model_center(model);
    if model.content.len() >= 8 {
        let xs = [
            model.content[0],
            model.content[2],
            model.content[4],
            model.content[6],
        ];
        let ys = [
            model.content[1],
            model.content[3],
            model.content[5],
            model.content[7],
        ];
        let w = xs.iter().cloned().fold(f64::MIN, f64::max)
            - xs.iter().cloned().fold(f64::MAX, f64::min);
        let h = ys.iter().cloned().fold(f64::MIN, f64::max)
            - ys.iter().cloned().fold(f64::MAX, f64::min);
        (cx, cy, w.max(0.0), h.max(0.0))
    } else {
        (cx, cy, 0.0, 0.0)
    }
}

pub async fn get_element_text(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration:
                    "function() { return this.innerText || this.textContent || ''; }".to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result
        .result
        .value
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default())
}

/// [`get_element_text`] with text a person can't see left out (#781).
pub async fn get_element_visible_text(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(String, super::visibility::HiddenStats), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    let reply = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": super::visibility::SCAN_FN,
                "arguments": [{ "value": "text" }],
                "returnByValue": true,
                "awaitPromise": false,
            })),
            Some(&effective_session_id),
        )
        .await?;
    if let Some(details) = reply.get("exceptionDetails") {
        return Err(format!("hidden-text scan failed: {details}"));
    }
    let value = &reply["result"]["value"];
    Ok((
        value["text"].as_str().unwrap_or_default().to_string(),
        super::visibility::HiddenStats::from_scan(value),
    ))
}

/// Text content collected from a single frame of the page.
#[derive(Debug, Clone)]
pub struct FrameText {
    pub frame_id: String,
    pub url: String,
    /// "top" | "inline" (same-process child frame) | "oopif" (out-of-process).
    pub kind: &'static str,
    pub text: String,
    /// What the hidden-text filter left out of `text` (#781); empty when
    /// the frame was read unfiltered.
    pub hidden: super::visibility::HiddenStats,
}

// The expression we run in every frame to read its visible text. innerText
// honors CSS visibility (skips display:none), textContent is the fallback.
const FRAME_INNERTEXT_JS: &str = "(function(){try{var b=document.body||document.documentElement;return b?(b.innerText||b.textContent||''):'';}catch(e){return '';}})()";

async fn eval_text_default(client: &CdpClient, session_id: &str) -> String {
    let res = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": FRAME_INNERTEXT_JS,
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await;
    res.ok()
        .and_then(|v| v.get("result").and_then(|r| r.get("value")).cloned())
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default()
}

/// A frame's text: plain `innerText`, or with text a person can't see cut
/// out when `filter` is set (#781). `context` pins a same-process frame's
/// isolated world.
async fn eval_frame_text(
    client: &CdpClient,
    session_id: &str,
    context: Option<i64>,
    filter: bool,
) -> (String, super::visibility::HiddenStats) {
    let expression = if filter {
        super::visibility::body_text_expression()
    } else {
        FRAME_INNERTEXT_JS.to_string()
    };
    let mut params = serde_json::json!({ "expression": expression, "returnByValue": true });
    if let Some(ctx) = context {
        params["contextId"] = serde_json::json!(ctx);
    }
    let value = client
        .send_command("Runtime.evaluate", Some(params.clone()), Some(session_id))
        .await
        .ok()
        .and_then(|v| v.get("result").and_then(|r| r.get("value")).cloned())
        .unwrap_or(Value::Null);
    match value {
        Value::String(text) => (text, Default::default()),
        Value::Object(_) => (
            value["text"].as_str().unwrap_or_default().to_string(),
            super::visibility::HiddenStats::from_scan(&value),
        ),
        _ if filter => {
            // The filtered read failed outright: read the frame plain and
            // say so, rather than return an empty frame.
            params["expression"] = serde_json::json!(FRAME_INNERTEXT_JS);
            let text = client
                .send_command("Runtime.evaluate", Some(params), Some(session_id))
                .await
                .ok()
                .and_then(|v| v["result"]["value"].as_str().map(String::from))
                .unwrap_or_default();
            (text, super::visibility::HiddenStats::failed())
        }
        _ => (String::new(), Default::default()),
    }
}

pub(super) async fn isolated_frame_context(
    client: &CdpClient,
    session_id: &str,
    frame_id: &str,
) -> Option<i64> {
    client
        .send_command(
            "Page.createIsolatedWorld",
            Some(serde_json::json!({ "frameId": frame_id, "worldName": "chrome_use_text" })),
            Some(session_id),
        )
        .await
        .ok()
        .and_then(|v| v.get("executionContextId").and_then(|c| c.as_i64()))
}

// Same-process child frames share the top renderer but live in their own
// execution context. Page.createIsolatedWorld hands us a context id bound to
// that frame so Runtime.evaluate reads the child document, not the parent.
async fn eval_text_in_frame(client: &CdpClient, session_id: &str, frame_id: &str) -> String {
    let ctx = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(serde_json::json!({ "frameId": frame_id, "worldName": "chrome_use_text" })),
            Some(session_id),
        )
        .await
        .ok()
        .and_then(|v| v.get("executionContextId").and_then(|c| c.as_i64()));
    let Some(ctx_id) = ctx else {
        return String::new();
    };
    let res = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": FRAME_INNERTEXT_JS,
                "returnByValue": true,
                "contextId": ctx_id,
            })),
            Some(session_id),
        )
        .await;
    res.ok()
        .and_then(|v| v.get("result").and_then(|r| r.get("value")).cloned())
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default()
}

pub(crate) fn flatten_frame_tree(
    node: &Value,
    is_top: bool,
    out: &mut Vec<(String, String, bool)>,
) {
    if let Some(frame) = node.get("frame") {
        if let Some(id) = frame.get("id").and_then(|v| v.as_str()) {
            let url = frame
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            out.push((id.to_string(), url, is_top));
        }
    }
    if let Some(children) = node.get("childFrames").and_then(|v| v.as_array()) {
        for child in children {
            flatten_frame_tree(child, false, out);
        }
    }
}

/// Collect visible text from every frame reachable in the active session,
/// including out-of-process iframes (which never appear in the top frame's
/// `Page.getFrameTree` and so are invisible to `document.body.innerText`).
///
/// Same-process child frames are read through `Page.createIsolatedWorld`;
/// OOPIFs are read through their own auto-attached debugger session
/// (`iframe_sessions`, keyed by frameId == targetId). This is the engine
/// behind `get text --all-frames` and `chrome-use frames` — the fix for
/// listing/marketplace pages whose description lives in a child frame (#27).
pub async fn collect_all_frames_text(
    client: &CdpClient,
    top_session: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Vec<FrameText>, String> {
    collect_frames_text(client, top_session, iframe_sessions, false).await
}

/// [`collect_all_frames_text`] with text a person can't see left out of
/// every frame (`get text`, #781).
pub async fn collect_all_frames_visible_text(
    client: &CdpClient,
    top_session: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Vec<FrameText>, String> {
    collect_frames_text(client, top_session, iframe_sessions, true).await
}

async fn collect_frames_text(
    client: &CdpClient,
    top_session: &str,
    iframe_sessions: &HashMap<String, String>,
    filter: bool,
) -> Result<Vec<FrameText>, String> {
    let mut out: Vec<FrameText> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    // 1. Top session: the top frame plus its same-process descendants. OOPIF
    //    frames that happen to surface here are skipped — they're read via
    //    their dedicated session in step 2 (cross-process isolated worlds fail).
    let tree = client
        .send_command_no_params("Page.getFrameTree", Some(top_session))
        .await?;
    let mut frames: Vec<(String, String, bool)> = Vec::new();
    flatten_frame_tree(&tree["frameTree"], true, &mut frames);
    for (fid, url, is_top) in frames {
        if iframe_sessions.contains_key(&fid) {
            continue;
        }
        if !seen.insert(fid.clone()) {
            continue;
        }
        let (kind, (text, hidden)) = if !filter {
            let text = if is_top {
                eval_text_default(client, top_session).await
            } else {
                eval_text_in_frame(client, top_session, &fid).await
            };
            (
                if is_top { "top" } else { "inline" },
                (text, Default::default()),
            )
        } else if is_top {
            (
                "top",
                eval_frame_text(client, top_session, None, true).await,
            )
        } else {
            match isolated_frame_context(client, top_session, &fid).await {
                Some(ctx) => (
                    "inline",
                    eval_frame_text(client, top_session, Some(ctx), true).await,
                ),
                None => ("inline", (String::new(), Default::default())),
            }
        };
        out.push(FrameText {
            frame_id: fid,
            url,
            kind,
            text,
            hidden,
        });
    }

    // 2. Each out-of-process iframe, read through its own session.
    for (fid, sid) in iframe_sessions {
        if !seen.insert(fid.clone()) {
            continue;
        }
        let url = client
            .send_command_no_params("Page.getFrameTree", Some(sid))
            .await
            .ok()
            .and_then(|t| {
                t.get("frameTree")
                    .and_then(|ft| ft.get("frame"))
                    .and_then(|f| f.get("url"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        let (text, hidden) = if filter {
            eval_frame_text(client, sid, None, true).await
        } else {
            (eval_text_default(client, sid).await, Default::default())
        };
        out.push(FrameText {
            frame_id: fid.clone(),
            url,
            kind: "oopif",
            text,
            hidden,
        });
    }

    Ok(out)
}

// Readability-lite: prefer the page's semantic main-content region over the
// whole body so global header/nav/footer chrome (and, on many listing pages,
// the "related items" sidebar) doesn't drown out the actual content. Runs on
// the live, rendered tree (innerText needs layout — a detached clone returns
// empty), so we pick the densest <main>/<article> region rather than cloning
// and stripping. Falls back to <body> when no substantial main region exists.
const MAIN_CONTENT_JS: &str = r#"(function(){
  function txt(el){try{return (el.innerText||'').trim();}catch(e){return '';}}
  var sels=['main','[role=main]','article','#main','#contents','#l-content'];
  var best=null,bestLen=0;
  for(var i=0;i<sels.length;i++){
    var els=document.querySelectorAll(sels[i]);
    for(var j=0;j<els.length;j++){var l=txt(els[j]).length;if(l>bestLen){bestLen=l;best=els[j];}}
  }
  if(best&&bestLen>200)return txt(best);
  return txt(document.body);
})()"#;

/// [`MAIN_CONTENT_JS`]'s choice of region, as an element, for the filtered
/// read: the same `<main>`/`<article>` pick, then the hidden-text scan.
fn main_content_visible_js() -> String {
    format!(
        r#"(function(){{
  function txt(el){{try{{return (el.innerText||'').trim();}}catch(e){{return '';}}}}
  var sels=['main','[role=main]','article','#main','#contents','#l-content'];
  var best=null,bestLen=0;
  for(var i=0;i<sels.length;i++){{
    var els=document.querySelectorAll(sels[i]);
    for(var j=0;j<els.length;j++){{var l=txt(els[j]).length;if(l>bestLen){{bestLen=l;best=els[j];}}}}
  }}
  var root=(best&&bestLen>200)?best:document.body;
  if(!root)return {{text:''}};
  try{{var r=({scan}).call(root,'text');r.text=(r.text||'').trim();return r;}}
  catch(e){{return {{text:txt(root),scanError:String(e)}};}}
}})()"#,
        scan = super::visibility::SCAN_FN
    )
}

/// `get text --main` with text a person can't see left out (#781).
pub async fn get_main_content_visible_text(
    client: &CdpClient,
    session_id: &str,
) -> Result<(String, super::visibility::HiddenStats), String> {
    let res = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": main_content_visible_js(),
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await?;
    if res.get("exceptionDetails").is_some() {
        // Never an empty page in place of a failed filter: read it plain.
        let text = get_main_content_text(client, session_id).await?;
        return Ok((text, super::visibility::HiddenStats::failed()));
    }
    let value = res
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(Value::Null);
    Ok((
        value["text"].as_str().unwrap_or_default().to_string(),
        super::visibility::HiddenStats::from_scan(&value),
    ))
}

/// Extract the page's main-content text (readability-lite), preferring a
/// semantic `<main>`/`<article>` region over the full body. Used by
/// `get text --main` to avoid header/nav/sidebar boilerplate (#27).
pub async fn get_main_content_text(client: &CdpClient, session_id: &str) -> Result<String, String> {
    let res = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": MAIN_CONTENT_JS,
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await?;
    Ok(res
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string())
}

// Text nodes whose parent is one of these carry no visible content.
fn is_noise_tag(name: &str) -> bool {
    matches!(name, "SCRIPT" | "STYLE" | "NOSCRIPT" | "TEMPLATE" | "HEAD")
}

// Walk a CDP DOM.Node tree, collecting text-node values. Unlike `innerText`
// (JS, blocked by CLOSED shadow roots), the CDP DOM tree from
// `DOM.getDocument(pierce:true)` includes closed shadow roots and child
// documents — so this reaches text JS can't. `parent_noise` carries whether an
// ancestor was <script>/<style>/etc so their text is skipped.
fn collect_dom_text(node: &Value, parent_noise: bool, out: &mut String) {
    let node_type = node.get("nodeType").and_then(|v| v.as_i64()).unwrap_or(0);
    let node_name = node.get("nodeName").and_then(|v| v.as_str()).unwrap_or("");
    if node_type == 3 {
        if !parent_noise {
            if let Some(t) = node.get("nodeValue").and_then(|v| v.as_str()) {
                let t = t.trim();
                if !t.is_empty() {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(t);
                }
            }
        }
        return;
    }
    let noise = parent_noise || is_noise_tag(node_name);
    if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
        for child in children {
            collect_dom_text(child, noise, out);
        }
    }
    if let Some(shadow) = node.get("shadowRoots").and_then(|v| v.as_array()) {
        for sr in shadow {
            collect_dom_text(sr, noise, out);
        }
    }
    if let Some(doc) = node.get("contentDocument") {
        collect_dom_text(doc, noise, out);
    }
}

/// Extract text from the page via the CDP DOM tree with `pierce:true`, which
/// reaches into CLOSED shadow roots and child documents that `innerText`/`eval`
/// cannot. Lets an agent read content rendered into a closed shadow DOM (e.g. an
/// extension's injected debug panel) without any extra Chrome permission — it
/// rides the per-tab debugger session that's already attached (#30).
pub async fn get_pierced_text(client: &CdpClient, session_id: &str) -> Result<String, String> {
    let doc = client
        .send_command(
            "DOM.getDocument",
            Some(serde_json::json!({ "depth": -1, "pierce": true })),
            Some(session_id),
        )
        .await?;
    let mut out = String::new();
    if let Some(root) = doc.get("root") {
        collect_dom_text(root, false, &mut out);
    }
    Ok(out)
}

/// Why an action that ran left the tree unchanged (issue #274).
///
/// "Nothing changed" has at least three causes and they need opposite
/// responses: the action legitimately changes no visible structure (a toggle
/// of internal state, a request that has not answered), the action never
/// reached its target (gone, disabled, covered), or the result is still on its
/// way. Reporting the tree delta alone makes all three look identical, and a
/// caller that reads "no change" as failure will retry something that worked.
///
/// This runs ONLY when the delta was empty, so it costs nothing on the path
/// where the action visibly did something. `None` when there is nothing useful
/// to say — never a guess.
pub async fn diagnose_unchanged(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Option<Value> {
    use serde_json::json;

    let resolved = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await;
    let (object_id, effective_session_id) = match resolved {
        Ok(v) => v,
        // The element the action named is not on the page any more. That is a
        // fact worth reporting: it also means this diagnosis cannot say
        // whether the action worked before it went.
        Err(_) => {
            return Some(json!({
                "target": "unresolvable",
                "note": "the element this action named cannot be resolved now — it may have                          been replaced by the very change you are looking for, or it may be                          gone. Re-read the page rather than repeating the action."
            }))
        }
    };

    let func = r#"function() {
        const el = this;
        if (!el || !el.getBoundingClientRect) return null;
        const r = el.getBoundingClientRect();
        const disabled = !!(el.disabled || el.getAttribute?.('aria-disabled') === 'true');
        const rendered = r.width > 0 && r.height > 0;
        const inViewport = rendered && r.bottom > 0 && r.right > 0 &&
            r.top < (innerHeight || 0) && r.left < (innerWidth || 0);
        let covering = null;
        if (inViewport) {
            const x = r.left + r.width / 2, y = r.top + r.height / 2;
            const at = document.elementFromPoint(x, y);
            if (at && at !== el && !el.contains(at) && !at.contains(el)) {
                const id = at.id ? '#' + at.id : '';
                const cls = (at.className && typeof at.className === 'string')
                    ? '.' + at.className.trim().split(/\s+/).slice(0, 2).join('.') : '';
                covering = (at.tagName || '').toLowerCase() + id + cls;
            }
        }
        const hidden = document.visibilityState === 'hidden';
        return JSON.stringify({ disabled, rendered, inViewport, covering, hidden });
    }"#;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: func.to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await
        .ok()?;
    if result.exception_details.is_some() {
        return None;
    }
    let raw = result.result.value.as_ref()?.as_str()?;
    let probe: Value = serde_json::from_str(raw).ok()?;

    let disabled = probe
        .get("disabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let rendered = probe
        .get("rendered")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let in_viewport = probe
        .get("inViewport")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let covering = probe
        .get("covering")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    let hidden = probe
        .get("hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let note = unchanged_note(disabled, rendered, in_viewport, covering, hidden);
    Some(json!({
        "target": "present",
        "disabled": disabled,
        "rendered": rendered,
        "inViewport": in_viewport,
        "coveredBy": covering,
        "pageHidden": hidden,
        "note": note,
    }))
}

/// The sentence that goes with the probe. Split out so the wording is testable
/// without a browser, and so each state says something different — "unknown"
/// repeated four ways would just move the guessing back to the caller.
pub fn unchanged_note(
    disabled: bool,
    rendered: bool,
    in_viewport: bool,
    covering: Option<&str>,
    hidden: bool,
) -> String {
    if disabled {
        return "the target is disabled, so the action could not have taken effect. Enable it                 (usually by filling whatever it depends on) and repeat."
            .to_string();
    }
    if !rendered {
        return "the target has no box (display:none or zero-sized), so nothing could receive                 this action. Re-read the page: the control you want is probably a different                 element now."
            .to_string();
    }
    if let Some(what) = covering {
        return format!(
            "the target is covered by <{what}> at its centre, so the action most likely went to              that instead. Dismiss the overlay (a cookie banner, a modal backdrop) and repeat."
        );
    }
    if hidden {
        // Not "bring it forward": the input WAS delivered. A hidden page runs
        // its timers late (at most once a second) and paints nothing, so a
        // result driven by a setTimeout or a fetch routinely lands after this
        // observation closed. Telling agents to `--activate` here sent them to
        // steal the foreground from other sessions sharing the window and to
        // repeat submissions that had already gone through.
        return "the page is in a background tab (document.visibilityState is `hidden`). \
                The input was delivered, but a hidden page runs its timers late (about once a \
                second) and does not paint, so the result often arrives after this \
                observation. Do NOT repeat the action yet, especially a submit: wait for its \
                result (`wait --text <expected>` or `wait 2000`), then `snapshot -i`. Only if \
                it still has not reacted does this page ignore input while hidden; then hand \
                the step to the user, or use `tab select <this tab> --activate`, which \
                changes the tab the user sees and is refused while another session's tab is \
                in front of that window."
            .to_string();
    }
    if !in_viewport {
        return "the target is outside the viewport. The action was still dispatched to it, but                 a page that acts on visibility may have ignored it — `scroll` it into view and                 repeat if nothing happened."
            .to_string();
    }
    "the target is present, enabled and unobstructed — no visible result was observed. The action may have had no visible effect, may have been ignored, or its result has not arrived yet. Do NOT treat an empty delta as failure; re-read      before repeating anything."
        .to_string()
}

pub async fn get_element_attribute(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    attribute: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Value, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: format!(
                    "function() {{ return this.getAttribute({}); }}",
                    serde_json::to_string(attribute).unwrap_or_default()
                ),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result.result.value.unwrap_or(Value::Null))
}

pub async fn is_element_visible(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<bool, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    const rect = this.getBoundingClientRect();
                    const style = window.getComputedStyle(this);
                    return rect.width > 0 && rect.height > 0 &&
                           style.visibility !== 'hidden' &&
                           style.display !== 'none' &&
                           parseFloat(style.opacity) > 0;
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result
        .result
        .value
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

pub async fn is_element_enabled(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<bool, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { return !this.disabled; }".to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result
        .result
        .value
        .and_then(|v| v.as_bool())
        .unwrap_or(true))
}

pub async fn is_element_checked(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<bool, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    // Mirrors Playwright's getChecked() with follow-label retargeting:
    // 1. If element is a native checkbox/radio input, return .checked
    // 2. If element has an ARIA checked role, return aria-checked
    // 3. Follow label → input association (label.control)
    // 4. Check for nested checkbox/radio input as last resort
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    var el = this;
                    // Native checkbox/radio input
                    var tag = el.tagName && el.tagName.toUpperCase();
                    if (tag === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) {
                        return el.checked;
                    }
                    // ARIA role-based checked state
                    var role = el.getAttribute && el.getAttribute('role');
                    var ariaCheckedRoles = ['checkbox','radio','switch','menuitemcheckbox','menuitemradio','option','treeitem'];
                    if (role && ariaCheckedRoles.indexOf(role) !== -1) {
                        return el.getAttribute('aria-checked') === 'true';
                    }
                    // Follow label association (Playwright follow-label retarget)
                    var label = el;
                    if (tag !== 'LABEL') {
                        label = el.closest && el.closest('label');
                    }
                    if (label && label.tagName && label.tagName.toUpperCase() === 'LABEL' && label.control) {
                        var ctrl = label.control;
                        if (ctrl.type === 'checkbox' || ctrl.type === 'radio') {
                            return ctrl.checked;
                        }
                    }
                    // Check for nested native input
                    var input = el.querySelector && el.querySelector('input[type="checkbox"], input[type="radio"]');
                    if (input) return input.checked;
                    return false;
                }"#.to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result
        .result
        .value
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

pub async fn get_element_inner_text(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { return this.innerText || ''; }".to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result
        .result
        .value
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default())
}

pub async fn get_element_inner_html(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { return this.innerHTML || ''; }".to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result
        .result
        .value
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default())
}

/// Whether the element is a card / password / one-time-code field, whose value
/// `get value` masks unless `--reveal-values` (#372).
pub async fn is_element_sensitive(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> bool {
    if let Some(entry) = parse_ref(selector_or_ref).and_then(|r| ref_map.get(&r)) {
        if super::sensitive::sensitive_by_name(&entry.name) {
            return true;
        }
    }
    // Deny by default: if the element cannot be resolved or read, mask.
    let Ok((object_id, effective)) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await
    else {
        return true;
    };
    super::sensitive::is_sensitive_object(client, &effective, &object_id).await
}

pub async fn get_element_input_value(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    // Monaco / CodeMirror keep the value in page JS: read it from the main world.
    let object_id =
        super::interaction::rich_editor_main_twin(client, &effective_session_id, &object_id)
            .await
            .unwrap_or(object_id);

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: read_editable_value_function(),
                object_id: Some(object_id.clone()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    if let Some(ex) = result.exception_details {
        return Err(format!("get value failed: {}", ex.text));
    }

    let data = result.result.value.unwrap_or(Value::Null);
    if !data.get("ok").and_then(Value::as_bool).unwrap_or(false)
        && data.get("engine").and_then(Value::as_str) == Some("monaco")
    {
        return super::interaction::read_hidden_monaco(client, &effective_session_id, &object_id)
            .await;
    }

    if !data.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Err(data
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Element does not expose a readable value")
            .to_string());
    }

    data.get("value")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Element value was not returned as text".to_string())
}

pub async fn set_element_value(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    value: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let js = format!(
        "function() {{ this.value = {}; this.dispatchEvent(new Event('input', {{bubbles: true}})); this.dispatchEvent(new Event('change', {{bubbles: true}})); }}",
        serde_json::to_string(value).unwrap_or_default()
    );

    client
        .send_command_typed::<_, EvaluateResult>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js,
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn get_element_bounding_box(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Value, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    const r = this.getBoundingClientRect();
                    const inViewport = r.bottom > 0 && r.right > 0
                        && r.top < (innerHeight || document.documentElement.clientHeight)
                        && r.left < (innerWidth || document.documentElement.clientWidth);
                    return {
                        x: r.x, y: r.y, width: r.width, height: r.height,
                        centerX: Math.round(r.x + r.width / 2),
                        centerY: Math.round(r.y + r.height / 2),
                        inViewport,
                    };
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    result
        .result
        .value
        .ok_or_else(|| format!("Could not get bounding box for: {}", selector_or_ref))
}

pub async fn get_element_count(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
) -> Result<i64, String> {
    let js = build_count_elements_js(selector);

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: js,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;

    Ok(result.result.value.and_then(|v| v.as_i64()).unwrap_or(0))
}

pub async fn get_element_styles(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    properties: Option<Vec<String>>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Value, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let js = match properties {
        Some(props) => {
            let props_json = serde_json::to_string(&props).unwrap_or("[]".to_string());
            format!(
                r#"function() {{
                    const s = window.getComputedStyle(this);
                    const props = {};
                    const result = {{}};
                    for (const p of props) result[p] = s.getPropertyValue(p);
                    return result;
                }}"#,
                props_json
            )
        }
        None => r#"function() {
                    const s = window.getComputedStyle(this);
                    const result = {};
                    for (let i = 0; i < s.length; i++) {
                        const p = s[i];
                        result[p] = s.getPropertyValue(p);
                    }
                    return result;
                }"#
        .to_string(),
    };

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js,
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result.result.value.unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    #[test]
    fn numeric_selectors_point_at_the_coordinate_form() {
        for raw in ["767", "767 340", "767,340", "x=50 y=50", " 12.5 , 3 "] {
            let hint = super::coordinate_hint(raw).unwrap_or_else(|| panic!("{raw}"));
            assert!(hint.contains("hover <x> <y>"), "{raw}");
        }
        for raw in ["#a", "@e3", "button.submit", "1 2 3", "x=a", "//div", ""] {
            assert!(super::coordinate_hint(raw).is_none(), "{raw}");
        }
    }

    /// A fake CDP endpoint that answers every command and records the
    /// object groups it was asked to release.
    async fn release_recorder() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use futures_util::{SinkExt, StreamExt};
        let released = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = released.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let tokio_tungstenite::tungstenite::Message::Text(text) = msg else {
                            continue;
                        };
                        let req: Value = serde_json::from_str(&text).unwrap();
                        if req["method"] == "Runtime.releaseObjectGroup" {
                            seen.lock().unwrap().push(
                                req["params"]["objectGroup"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string(),
                            );
                        }
                        let mut out = json!({ "id": req["id"], "result": {} });
                        if let Some(sid) = req.get("sessionId") {
                            out["sessionId"] = sid.clone();
                        }
                        let reply =
                            tokio_tungstenite::tungstenite::Message::Text(out.to_string().into());
                        if ws.send(reply).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, released)
    }

    #[tokio::test]
    async fn object_groups_are_released_on_error_and_on_cancel() {
        let (url, released) = release_recorder().await;
        let client = std::sync::Arc::new(CdpClient::connect(&url).await.unwrap());

        // The work fails: the group is released all the same.
        let out: Result<(), String> = release_after(client.clone(), "S1", "group-error", async {
            Err("menu still open".into())
        })
        .await;
        assert!(out.is_err());
        assert_eq!(*released.lock().unwrap(), vec!["group-error".to_string()]);

        // The work is cancelled (its future dropped mid-way): released from Drop.
        let pending = release_after(
            client.clone(),
            "S1",
            "group-cancel",
            std::future::pending::<()>(),
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), pending)
                .await
                .is_err()
        );
        for _ in 0..50 {
            if released.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            *released.lock().unwrap(),
            vec!["group-error".to_string(), "group-cancel".to_string()]
        );
    }

    /// Round 6: cancelled while the release itself waits to be sent (the CDP
    /// writer busy), the group is still released, from `Drop`.
    #[tokio::test]
    async fn object_group_is_released_when_the_release_is_cancelled() {
        let (url, released) = release_recorder().await;
        let client = std::sync::Arc::new(CdpClient::connect(&url).await.unwrap());
        let dynamic_group = String::from("group-release-cancel");
        let guard = GroupRelease::new(client.clone(), "S1", &dynamic_group);
        drop(dynamic_group); // The cancellation cleanup must own its request name.
        let writer = client.hold_writer().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), guard.release())
                .await
                .is_err()
        );
        assert!(released.lock().unwrap().is_empty());
        drop(writer);
        for _ in 0..50 {
            if !released.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            *released.lock().unwrap(),
            vec!["group-release-cancel".to_string()]
        );
    }

    /// Each state has to say something different and actionable. Four ways of
    /// saying "unknown" would move the guessing back to the caller, which is
    /// the thing this diagnosis exists to stop (#274).
    #[test]
    fn every_unchanged_state_says_something_different() {
        let disabled = unchanged_note(true, true, true, None, false);
        assert!(disabled.contains("disabled"), "{disabled}");

        let unrendered = unchanged_note(false, false, false, None, false);
        assert!(unrendered.contains("no box"), "{unrendered}");

        let covered = unchanged_note(false, true, true, Some("div#cookie-banner"), false);
        assert!(covered.contains("div#cookie-banner"), "{covered}");
        assert!(covered.contains("covered"), "{covered}");

        let offscreen = unchanged_note(false, true, false, None, false);
        assert!(offscreen.contains("outside the viewport"), "{offscreen}");

        // A background tab (#385). The input was delivered; the first move is
        // to wait and re-read, not to activate (which hides other sessions'
        // tabs) or to repeat a submit that may already have gone through.
        let hidden = unchanged_note(false, true, true, None, true);
        assert!(hidden.contains("background tab"), "{hidden}");
        assert!(hidden.contains("input was delivered"), "{hidden}");
        assert!(hidden.contains("Do NOT repeat"), "{hidden}");
        assert!(hidden.contains("wait --text"), "{hidden}");
        let wait_at = hidden.find("wait --text").unwrap();
        let activate_at = hidden
            .find("--activate")
            .expect("activation stays the last resort");
        assert!(wait_at < activate_at, "{hidden}");
        // ...but a disabled or covered target is still the better answer.
        let covered_hidden = unchanged_note(false, true, true, Some("div.modal"), true);
        assert!(covered_hidden.contains("div.modal"), "{covered_hidden}");

        // The case that matters most: everything is fine, so an empty delta is
        // NOT evidence of failure.
        let fine = unchanged_note(false, true, true, None, false);
        assert!(fine.contains("no visible result was observed"), "{fine}");
        assert!(
            fine.contains("Do NOT treat an empty delta as failure"),
            "{fine}"
        );
    }

    /// Disabled outranks covered: a disabled control could not have acted
    /// whatever is on top of it, and telling the reader to dismiss an overlay
    /// would send them at the wrong thing.
    #[test]
    fn the_most_decisive_reason_wins() {
        let both = unchanged_note(true, true, true, Some("div.modal"), false);
        assert!(both.contains("disabled"), "{both}");
        assert!(!both.contains("div.modal"), "{both}");
    }
    use super::*;

    #[test]
    fn rect_in_viewport_needs_an_intersecting_nonempty_box() {
        // Fully inside.
        assert!(rect_in_viewport(100.0, 10.0, 50.0, 20.0, 1280.0, 800.0));
        // Partly visible at the bottom / top edge still counts.
        assert!(rect_in_viewport(790.0, 10.0, 50.0, 20.0, 1280.0, 800.0));
        assert!(rect_in_viewport(-10.0, 10.0, 50.0, 20.0, 1280.0, 800.0));
        // Below / above / beside the viewport.
        assert!(!rect_in_viewport(800.0, 10.0, 50.0, 20.0, 1280.0, 800.0));
        assert!(!rect_in_viewport(3000.0, 10.0, 50.0, 20.0, 1280.0, 800.0));
        assert!(!rect_in_viewport(-20.0, 10.0, 50.0, 20.0, 1280.0, 800.0));
        assert!(!rect_in_viewport(100.0, 1300.0, 50.0, 20.0, 1280.0, 800.0));
        // A zero-size box (display:none) is never "in view".
        assert!(!rect_in_viewport(100.0, 10.0, 0.0, 0.0, 1280.0, 800.0));
    }

    #[test]
    fn viewport_probe_reads_a_rect_and_treats_null_as_absent() {
        let p = viewport_probe_from(&serde_json::json!({
            "top": 100.0, "left": 20.0, "w": 40.0, "h": 10.0, "vw": 1280.0, "vh": 800.0
        }));
        assert!(p.found && p.in_viewport);
        assert_eq!((p.x, p.y), (40.0, 105.0));

        let below = viewport_probe_from(&serde_json::json!({
            "top": 5000.0, "left": 20.0, "w": 40.0, "h": 10.0, "vw": 1280.0, "vh": 800.0
        }));
        assert!(below.found && !below.in_viewport);

        let absent = viewport_probe_from(&Value::Null);
        assert!(!absent.found && !absent.in_viewport);
    }

    #[test]
    fn test_parse_ref_at_prefix() {
        assert_eq!(parse_ref("@e1"), Some("e1".to_string()));
        assert_eq!(parse_ref("@e123"), Some("e123".to_string()));
    }

    #[test]
    fn test_extract_quoted() {
        // double- and single-quoted placeholder values (the #90.4 case)
        assert_eq!(
            extract_quoted(r#"input[placeholder="请选择试听名字"]"#),
            Some("请选择试听名字".to_string())
        );
        assert_eq!(
            extract_quoted("input[placeholder='hello world']"),
            Some("hello world".to_string())
        );
        // first literal wins when several are present
        assert_eq!(
            extract_quoted(r#"[data-x="a"][title="b"]"#),
            Some("a".to_string())
        );
        // no quotes / empty literal → nothing to search for
        assert_eq!(extract_quoted("div.foo > span"), None);
        assert_eq!(extract_quoted(r#"input[value=""]"#), None);
    }

    #[test]
    fn test_collect_dom_text_pierces_closed_shadow_and_skips_noise() {
        // A CDP DOM.Node tree: a host element whose CLOSED shadow root holds the
        // text, plus a <script> whose text must be skipped.
        let tree = serde_json::json!({
            "nodeType": 1, "nodeName": "BODY",
            "children": [
                { "nodeType": 1, "nodeName": "SCRIPT",
                  "children": [ { "nodeType": 3, "nodeName": "#text", "nodeValue": "var secret=1;" } ] },
                { "nodeType": 1, "nodeName": "DIV",
                  "shadowRoots": [
                    { "nodeType": 11, "nodeName": "#document-fragment",
                      "children": [
                        { "nodeType": 1, "nodeName": "SPAN",
                          "children": [ { "nodeType": 3, "nodeName": "#text", "nodeValue": "DECRYPTED 42" } ] }
                      ] }
                  ] }
            ]
        });
        let mut out = String::new();
        collect_dom_text(&tree, false, &mut out);
        assert_eq!(out, "DECRYPTED 42");
        assert!(!out.contains("secret"), "script text must be skipped");
    }

    #[test]
    fn test_unknown_ref_error_says_whether_the_session_has_any_refs() {
        // Empty map: the agent is talking to a session that never snapshotted —
        // typically after a `cd` moved it onto another session (#205).
        let empty = RefMap::with_session_label(Some("cu-tools-3f9a1c"));
        let e = empty.unknown_ref_error("e240");
        assert!(e.starts_with("Unknown ref: e240"), "{e}");
        assert!(
            e.contains("cu-tools-3f9a1c") && e.contains("NO snapshot refs"),
            "{e}"
        );
        assert!(e.contains("--session"), "{e}");

        let mut m = RefMap::with_session_label(Some("s3"));
        m.add("e1".to_string(), Some(1), "link", "a", None);
        m.add("e7".to_string(), Some(2), "button", "b", None);
        let e = m.unknown_ref_error("e240");
        assert!(e.contains("2 refs, e1…e7"), "{e}");
        assert!(e.contains("snapshot -i"), "{e}");
        // Never seen, so nothing to compare against: no guesses offered.
        assert!(!e.contains("try @"), "{e}");
    }

    #[test]
    fn an_upgrade_restart_note_replaces_the_no_refs_text_until_the_next_snapshot() {
        let mut m = RefMap::with_session_label(Some("upg"));
        m.set_restart_note(
            "chrome-use was upgraded (1 → 2) and its daemon restarted; this session's tab \
             was kept (https://example.com/), but refs from before the upgrade are gone — \
             run `snapshot -i` and use its refs."
                .to_string(),
        );
        let e = m.unknown_ref_error("e135");
        assert!(
            e.starts_with("Unknown ref: e135 — chrome-use was upgraded (1 → 2)"),
            "{e}"
        );
        assert!(!e.contains("NO snapshot refs"), "{e}");

        m.begin_snapshot();
        let e = m.unknown_ref_error("e135");
        assert!(!e.contains("upgraded"), "a snapshot ends the note: {e}");
    }

    #[test]
    fn a_ref_map_survives_export_and_import_with_stable_numbering() {
        let mut m = RefMap::new();
        m.begin_snapshot();
        let link = m.snapshot_ref(Some(10), None, "link", "More information...");
        m.add(link.clone(), Some(10), "link", "More information...", None);
        let btn = m.snapshot_ref(Some(11), Some("F1"), "button", "Go");
        m.add_with_frame(btn.clone(), Some(11), "button", "Go", Some(1), Some("F1"));
        m.set_fingerprint(
            &btn,
            ElementFingerprint {
                tag: "button".into(),
                text: "Go".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            RefMap::new().export(),
            None,
            "nothing to carry before a snapshot"
        );

        let persisted = m.export().expect("exported");
        let json = serde_json::to_string(&persisted).unwrap();
        let back: PersistedRefMap = serde_json::from_str(&json).unwrap();
        assert_eq!(back, persisted);

        let mut restored = RefMap::import(back, Some("upg"));
        assert!(restored.has_snapshot());
        assert_eq!(restored.get(&link), m.get(&link));
        assert_eq!(restored.get(&btn), m.get(&btn));
        assert!(restored.ref_is_in_iframe(&format!("@{btn}")));

        // The next snapshot of the same document keeps the numbers the agent
        // already holds, and mints new ones past them.
        restored.begin_snapshot();
        assert_eq!(
            restored.snapshot_ref(Some(10), None, "link", "More information..."),
            link
        );
        assert_eq!(restored.snapshot_ref(Some(99), None, "link", "New"), "e3");
    }

    #[test]
    fn an_unknown_ref_from_an_earlier_snapshot_gets_the_closest_current_refs() {
        let mut m = RefMap::with_session_label(Some("s3"));
        m.begin_snapshot();
        m.add("e5".to_string(), Some(42), "button", "Save", None);
        m.add("e6".to_string(), Some(43), "button", "Cancel", None);
        // The button was relabelled; the next snapshot minted it a new ref.
        m.begin_snapshot();
        m.add("e6".to_string(), Some(43), "button", "Cancel", None);
        m.add("e14".to_string(), Some(42), "button", "Save changes", None);
        m.add("e15".to_string(), Some(50), "link", "Help", None);

        let e = m.unknown_ref_error("e5");
        assert!(e.starts_with("Unknown ref: e5"), "{e}");
        assert!(e.contains("It was [button \"Save\"]"), "{e}");
        assert!(e.contains("try @e14 [button] \"Save changes\""), "{e}");
        assert!(!e.contains("@e6"), "an unrelated label is not offered: {e}");
        assert!(!e.contains("@e15"), "{e}");

        // Navigation forgets the old document's refs entirely.
        m.clear();
        m.add("e1".to_string(), Some(1), "button", "Save", None);
        assert!(!m.unknown_ref_error("e5").contains("try @"));
    }

    #[test]
    fn stale_ref_suggestions_skip_refs_that_are_stale_themselves() {
        let mut m = RefMap::new();
        m.add("e5".to_string(), Some(42), "button", "Save", None);
        m.add("e9".to_string(), Some(60), "button", "Save draft", None);
        m.add("e10".to_string(), Some(61), "button", "Save as", None);
        let mut live = LiveIdentities::new();
        // e9's node is live and unchanged; e10's node now says something else.
        live.insert(60, ("button".into(), "Save draft".into()));
        live.insert(61, ("button".into(), "Delete".into()));

        let all = m.suggest_refs("e5", "button", "Save", None);
        let ids: Vec<&str> = all.iter().map(|s| s.ref_id.as_str()).collect();
        assert_eq!(ids, vec!["e9", "e10"], "the ref itself is never offered");

        let checked = m.suggest_refs("e5", "button", "Save", Some((&live, None)));
        let ids: Vec<&str> = checked.iter().map(|s| s.ref_id.as_str()).collect();
        assert_eq!(ids, vec!["e9"]);

        // A ref in another frame cannot be checked against this frame's tree.
        let other_frame = m.suggest_refs("e5", "button", "Save", Some((&live, Some("F1"))));
        assert!(other_frame.is_empty());
    }

    #[test]
    fn a_stale_ref_error_names_it_and_never_claims_an_action() {
        let entry = RefEntry {
            backend_node_id: Some(42),
            role: "button".into(),
            name: "Save".into(),
            nth: None,
            selector: None,
            frame_id: None,
            fingerprint: None,
            dom_sourced: false,
            hidden: false,
            ax_identity: None,
        };
        let s = ref_hints::rank_suggestions("button", "Save", [("e14", "button", "Save changes")]);
        let e = stale_ref_error(
            "e5",
            &entry,
            "Could not locate element with role=button name=Save",
            &s,
        );
        assert!(e.starts_with("Ref e5 [button \"Save\"] is stale"), "{e}");
        assert!(e.contains("Could not locate element"), "{e}");
        assert!(e.contains("nothing was acted on"), "{e}");
        assert!(e.contains("try @e14 [button] \"Save changes\""), "{e}");
        let e = stale_ref_error("e5", &entry, "gone", &[]);
        assert!(e.contains("snapshot -i") && !e.contains("try @"), "{e}");
    }

    #[test]
    fn test_parse_ref_equals_prefix() {
        assert_eq!(parse_ref("ref=e1"), Some("e1".to_string()));
    }

    #[test]
    fn test_parse_ref_bare() {
        assert_eq!(parse_ref("e1"), Some("e1".to_string()));
        assert_eq!(parse_ref("e42"), Some("e42".to_string()));
    }

    #[test]
    fn test_parse_ref_invalid() {
        assert_eq!(parse_ref("button"), None);
        assert_eq!(parse_ref("e"), None);
        assert_eq!(parse_ref("1"), None);
        assert_eq!(parse_ref(""), None);
    }

    #[test]
    fn test_ref_map_basic() {
        let mut map = RefMap::new();
        map.add("e1".to_string(), Some(42), "button", "Submit", None);
        assert!(map.get("e1").is_some());
        assert_eq!(map.get("e1").unwrap().role, "button");
        assert!(map.get("e2").is_none());
    }

    #[test]
    fn test_snapshot_refs_stay_stable_for_same_backend_node() {
        let mut map = RefMap::new();
        map.begin_snapshot();
        let first = map.snapshot_ref(Some(42), None, "button", "Submit");
        map.add(first.clone(), Some(42), "button", "Submit", None);

        map.begin_snapshot();
        assert!(
            map.get(&first).is_none(),
            "old live entries must be cleared"
        );
        let second = map.snapshot_ref(Some(42), None, "button", "Submit");
        assert_eq!(second, first);
    }

    #[test]
    fn test_snapshot_refs_do_not_reuse_traversal_position_for_new_nodes() {
        let mut map = RefMap::new();
        map.begin_snapshot();
        let original = map.snapshot_ref(Some(42), None, "button", "Submit");

        map.begin_snapshot();
        let inserted = map.snapshot_ref(Some(99), None, "button", "Cancel");
        let original_again = map.snapshot_ref(Some(42), None, "button", "Submit");

        assert_ne!(inserted, original);
        assert_eq!(original_again, original);
    }

    #[test]
    fn test_snapshot_ref_identity_is_scoped_to_frame() {
        let mut map = RefMap::new();
        map.begin_snapshot();
        let main = map.snapshot_ref(Some(42), None, "button", "Submit");
        let iframe = map.snapshot_ref(Some(42), Some("child-frame"), "button", "Submit");
        assert_ne!(main, iframe);
    }

    #[test]
    fn test_reused_dom_node_with_new_identity_gets_a_fresh_ref() {
        // React handed backendNodeId 42 to a different control between
        // snapshots. Inheriting the old ref is what made `click @e273` open an
        // unrelated overflow menu (issue #162) — the agent holds the ref
        // because of the label it was published with.
        let mut map = RefMap::new();
        map.begin_snapshot();
        let first = map.snapshot_ref(Some(42), None, "button", "我的 agent");

        map.begin_snapshot();
        let after_rerender = map.snapshot_ref(Some(42), None, "button", "More actions");
        assert_ne!(after_rerender, first);

        // …and the fresh identity is the one that now sticks.
        map.begin_snapshot();
        assert_eq!(
            map.snapshot_ref(Some(42), None, "button", "More actions"),
            after_rerender
        );
    }

    fn identity(main_loader: &str, frames: &[(&str, &str)]) -> DocumentIdentity {
        let mut f: HashMap<String, String> = frames
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        f.insert("T1".into(), main_loader.into());
        DocumentIdentity {
            frames: f,
            main_frame: "T1".into(),
        }
    }

    fn form_map() -> RefMap {
        let mut m = RefMap::new();
        m.begin_snapshot();
        m.add("e5".into(), Some(55), "textbox", "Email", None);
        m.add_with_frame("e9".into(), Some(99), "button", "Pay", None, Some("F2"));
        m
    }

    #[test]
    fn a_kept_map_still_holds_its_refs_but_marks_them_unverified() {
        let mut m = form_map();
        m.keep_after_failed_capture(
            identity("L1", &[("F2", "L2")]),
            "post-action capture denied (debugger_access_denied)",
        );
        assert!(
            m.get("e5").is_some(),
            "the ref the next step names survives"
        );
        let kept = m.kept().expect("marked");
        assert!(kept.cause.contains("debugger_access_denied"));
        // A ref the map never held says why newer refs are missing.
        let e = m.unknown_ref_error("e12");
        assert!(e.contains("post-action capture failed"), "{e}");
        // Not carried across an upgrade restart without the mark.
        assert!(m.export().is_none());
        // The next good snapshot makes the map ordinary again.
        m.begin_snapshot();
        assert!(m.kept().is_none());
    }

    #[test]
    fn a_kept_map_keeps_the_identity_it_was_first_kept_with() {
        let mut m = form_map();
        m.keep_after_failed_capture(
            identity("L1", &[]),
            "the post-action capture did not finish",
        );
        m.keep_after_failed_capture(
            identity("L7", &[]),
            "post-action capture denied (debugger_access_denied)",
        );
        let kept = m.kept().unwrap();
        assert_eq!(kept.identity.frames["T1"], "L1");
        assert!(kept.cause.contains("denied"));
    }

    #[test]
    fn dropped_refs_say_the_capture_failed_not_that_no_snapshot_ran() {
        let mut m = form_map();
        m.drop_after_failed_capture(
            "post-action capture denied (debugger_access_denied)",
            "the session is on another tab now",
        );
        assert!(m.get("e5").is_none());
        assert!(!m.has_snapshot());
        let e = m.unknown_ref_error("e5");
        assert!(e.contains("post-action capture failed"), "{e}");
        assert!(e.contains("Do not repeat the action"), "{e}");
        assert!(e.contains("snapshot -i"), "{e}");
        assert!(!e.contains("no `snapshot` has run"), "{e}");
        // A later snapshot replaces the explanation.
        m.begin_snapshot();
        assert!(!m.unknown_ref_error("e5").contains("post-action capture"));
    }

    #[test]
    fn a_navigation_clears_the_kept_mark_with_the_refs() {
        let mut m = form_map();
        m.keep_after_failed_capture(identity("L1", &[]), "x");
        m.clear();
        assert!(m.kept().is_none());
        assert!(m.get("e5").is_none());
    }

    #[test]
    fn document_identity_confirms_only_the_same_documents() {
        let before = identity("L1", &[("F2", "L2")]);
        // Same documents: confirmed, for top-frame and iframe refs.
        assert!(before.check_same(&before.clone(), None).is_ok());
        assert!(before.check_same(&before.clone(), Some("F2")).is_ok());
        // The page navigated: a new loader on the top frame.
        let e = before
            .check_same(&identity("L3", &[("F2", "L2")]), None)
            .unwrap_err();
        assert!(e.contains("navigated"), "{e}");
        // An iframe was replaced: a new loader, or the frame is gone.
        let e = before
            .check_same(&identity("L1", &[("F2", "L9")]), Some("F2"))
            .unwrap_err();
        assert!(e.contains("frame F2"), "{e}");
        let e = before
            .check_same(&identity("L1", &[]), Some("F2"))
            .unwrap_err();
        assert!(e.contains("gone"), "{e}");
        // ...which does not affect a top-frame ref.
        assert!(before.check_same(&identity("L1", &[]), None).is_ok());
        // Another target altogether.
        let mut other = before.clone();
        other.main_frame = "T2".into();
        other.frames.insert("T2".into(), "L1".into());
        assert!(before.check_same(&other, None).is_err());
        // An identity that was never read confirms nothing.
        assert!(DocumentIdentity::default()
            .check_same(&DocumentIdentity::default(), None)
            .is_err());
    }

    #[test]
    fn frame_loaders_are_read_from_the_whole_frame_tree() {
        let tree = json!({"frame": {"id": "T1", "loaderId": "L1"}, "childFrames": [
            {"frame": {"id": "F2", "loaderId": "L2"}, "childFrames": [
                {"frame": {"id": "F3", "loaderId": "L3"}}]}]});
        let (main, frames) = parse_frame_tree(&tree).unwrap();
        assert_eq!(main, "T1");
        assert_eq!(frames.len(), 3);
        assert_eq!(frames["F3"], "L3");
        let m = form_map();
        assert_eq!(m.ref_frames(), vec!["F2".to_string()]);
    }

    #[test]
    fn a_bad_or_partial_frame_tree_is_refused() {
        for (bad, why) in [
            (
                json!({"frame": {"id": "T1", "loaderId": ""}}),
                "empty top loader",
            ),
            (json!({"frame": {"id": "T1"}}), "no top loader"),
            (
                json!({"frame": {"id": "", "loaderId": "L1"}}),
                "empty top id",
            ),
            (json!({}), "no frame"),
            (json!(null), "null tree"),
            (json!({"frame": null}), "null frame"),
            (
                json!({"frame": {"id": "T1", "loaderId": "L1"},
                       "childFrames": [{"frame": {"id": "F2", "loaderId": ""}}]}),
                "empty child loader",
            ),
            (
                json!({"frame": {"id": "T1", "loaderId": "L1"},
                       "childFrames": [{"frame": {"loaderId": "L2"}}]}),
                "child without id",
            ),
            (
                json!({"frame": {"id": "T1", "loaderId": "L1"}, "childFrames": [{}]}),
                "child without frame",
            ),
            (
                json!({"frame": {"id": "T1", "loaderId": "L1"}, "childFrames": {"x": 1}}),
                "childFrames not a list",
            ),
        ] {
            assert!(parse_frame_tree(&bad).is_err(), "{why}: {bad}");
        }
    }

    #[test]
    fn an_oopif_reply_must_be_about_the_frame_that_was_asked() {
        let reply = |id: &str, loader: &str| json!({"frameTree": {"frame": {"id": id, "loaderId": loader}}});
        assert_eq!(oopif_loader(&reply("F2", "L2"), "F2").unwrap(), "L2");
        // A stale or reused session answering for another frame.
        let e = oopif_loader(&reply("F9", "L9"), "F2").unwrap_err();
        assert!(e.contains("answered for frame F9"), "{e}");
        assert!(oopif_loader(&reply("F2", ""), "F2").is_err());
        assert!(oopif_loader(&json!({}), "F2").is_err());
        assert!(oopif_loader(&json!({"frameTree": {"frame": null}}), "F2").is_err());
    }

    #[test]
    fn empty_loaders_never_compare_equal() {
        let before = identity("", &[("F2", "")]);
        assert!(before.check_same(&before.clone(), None).is_err());
        assert!(identity("L1", &[("F2", "")])
            .check_same(&identity("L1", &[("F2", "")]), Some("F2"))
            .is_err());
    }

    #[test]
    fn test_hard_clear_resets_snapshot_identity() {
        let mut map = RefMap::new();
        map.begin_snapshot();
        let first = map.snapshot_ref(Some(42), None, "button", "Submit");
        let other = map.snapshot_ref(Some(99), None, "button", "Cancel");
        assert_ne!(first, other);

        map.clear();
        map.begin_snapshot();
        assert_eq!(map.snapshot_ref(Some(99), None, "button", "Cancel"), "e1");
    }

    #[test]
    fn test_identity_probe_budget_is_larger_over_the_relay() {
        // Explicit override wins, and is what the unit test can assert without
        // reaching for process-wide relay state.
        std::env::set_var("AGENT_BROWSER_VERIFY_REF_TIMEOUT_MS", "1234");
        assert_eq!(
            identity_probe_budget(),
            std::time::Duration::from_millis(1234)
        );
        std::env::remove_var("AGENT_BROWSER_VERIFY_REF_TIMEOUT_MS");
        // Direct CDP default: generous enough that a healthy page never trips
        // it, bounded enough that a wedged one still errors quickly.
        assert!(identity_probe_budget() >= std::time::Duration::from_secs(2));
    }

    #[test]
    fn test_reanchor_prefers_the_cached_node_when_it_still_matches() {
        // A probe that merely ran out of budget must not push a still-correct
        // ref onto a different element that happens to share the label.
        assert_eq!(pick_reanchor_target(&[11, 22, 33], 22, Some(0)), Some(22));
        assert_eq!(pick_reanchor_target(&[11, 22], 22, None), Some(22));
    }

    #[test]
    fn test_reanchor_falls_back_to_the_refs_nth_match() {
        // Cached node no longer carries the identity → take the ref's own nth,
        // the same rule the snapshot used to number duplicates.
        assert_eq!(pick_reanchor_target(&[11, 22, 33], 99, Some(1)), Some(22));
        assert_eq!(pick_reanchor_target(&[11], 99, None), Some(11));
        // Nothing carries that identity, or the nth is gone → refuse.
        assert_eq!(pick_reanchor_target(&[], 99, None), None);
        assert_eq!(pick_reanchor_target(&[11], 99, Some(3)), None);
    }

    #[test]
    fn test_reanchor_refuses_to_guess_between_new_duplicates() {
        // No nth means the snapshot saw exactly one node with this identity.
        // Several carry it now, so picking the first is a guess — exactly the
        // silent mis-target this whole path exists to prevent.
        assert_eq!(pick_reanchor_target(&[11, 22], 99, None), None);
    }

    #[test]
    fn test_unconfirmed_ref_error_names_the_element_and_the_recovery() {
        let err = unconfirmed_ref_error(
            "e273",
            "button",
            "我的 agent",
            "the accessibility probe timed out, so its identity could not be confirmed",
        );
        assert!(err.contains("e273"));
        assert!(err.contains("我的 agent"));
        assert!(err.contains("timed out"));
        assert!(err.contains("fresh `snapshot -i`"));
    }

    /// A nameless control's identity lives in its value, and that is the only
    /// signal left once role + name has matched every `<select>` on the page
    /// (issue #224). It may only ever narrow to exactly one.
    #[test]
    fn a_nameless_ref_is_recovered_by_the_value_the_snapshot_recorded() {
        let live = vec![
            (11, "Name (A to Z)".to_string()),
            (12, "Price (low to high)".to_string()),
        ];
        assert_eq!(pick_by_value(&live, "Price (low to high)"), Some(12));
        // Nothing carries it any more: that is not a licence to pick one.
        assert_eq!(pick_by_value(&live, "Name (Z to A)"), None);
        // Shared by two: the signal has told us nothing.
        let dupes = vec![(11, "same".to_string()), (12, "same".to_string())];
        assert_eq!(pick_by_value(&dupes, "same"), None);
    }

    /// The failure this issue is about is not "the element vanished" but "there
    /// are several and nothing tells them apart". Reporting the second as the
    /// first sends the agent hunting for a disappearance that never happened.
    #[test]
    fn an_indistinguishable_ref_says_so_instead_of_reporting_it_missing() {
        let entry = RefEntry {
            backend_node_id: Some(7),
            role: "combobox".to_string(),
            name: String::new(),
            nth: None,
            selector: None,
            frame_id: None,
            fingerprint: Some(ElementFingerprint {
                tag: "combobox".to_string(),
                attrs: [("value".to_string(), "Name (A to Z)".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            dom_sourced: false,
            hidden: false,
            ax_identity: None,
        };
        let err = indistinguishable_ref_error("e7", &entry, 3);
        assert!(err.contains("e7"), "{err}");
        assert!(err.contains("3 elements"), "{err}");
        assert!(err.contains("no accessible name"), "{err}");
        assert!(err.contains("cannot be told apart"), "{err}");
        // The old wording claimed the element was gone. It must not come back.
        assert!(!err.contains("no element with that role and name"), "{err}");
        // The value it had is worth saying: it is why the last signal failed.
        assert!(err.contains("Name (A to Z)"), "{err}");
        // And the way out has to be one that actually works for this case.
        assert!(
            err.contains("fresh `snapshot`") && err.contains("CSS selector"),
            "{err}"
        );
    }

    /// #356: a replaced node found by its stable DOM attributes may stand in
    /// for the ref only when its AX identity agrees — with one relaxation for
    /// a text field matched by `id` / form `name`, whose placeholder the page
    /// is free to rewrite.
    #[test]
    fn a_replaced_node_found_by_dom_attributes_heals_only_when_identity_agrees() {
        let id = "input[name=\"username\"]";
        // Same role + same name: the plain React remount.
        assert!(dom_heal_accepts(
            "textbox",
            "手机号",
            "textbox",
            "手机号",
            id
        ));
        // Whitespace and case are not identity.
        assert!(dom_heal_accepts(
            "button",
            "Save  changes",
            "button",
            " save changes",
            "#save"
        ));
        // A different kind of control is never the same element.
        assert!(!dom_heal_accepts(
            "textbox",
            "手机号",
            "button",
            "手机号",
            id
        ));
    }

    /// #356: a text field matched by its own id / form name / test id is the
    /// same field even after its placeholder was rewritten — it is acted on.
    #[test]
    fn a_text_field_keeps_its_ref_across_a_relabel_when_its_id_matches() {
        for role in ["textbox", "searchbox", "combobox", "spinbutton"] {
            assert!(
                dom_heal_accepts(role, "手机号", role, "手机号或邮箱", "#phone"),
                "{role}"
            );
        }
        assert!(dom_heal_accepts(
            "textbox",
            "手机号",
            "textbox",
            "手机号或邮箱",
            "input[name=\"username\"]"
        ));
        assert!(dom_heal_accepts(
            "textbox",
            "Email",
            "textbox",
            "",
            "input[data-testid=\"email\"]"
        ));
        // ...but not when only its label (placeholder / aria-label) matched.
        assert!(!dom_heal_accepts(
            "textbox",
            "手机号",
            "textbox",
            "邮箱",
            "input[placeholder=\"邮箱\"]"
        ));
        assert!(!dom_heal_accepts(
            "textbox",
            "手机号",
            "textbox",
            "邮箱",
            "input[aria-label=\"邮箱\"]"
        ));
    }

    /// Everything that is not a text field refuses a new label, whatever
    /// attribute matched it: that is a suggestion, not an action.
    #[test]
    fn a_relabelled_non_text_control_is_refused_even_by_id() {
        for role in ["button", "link", "menuitem", "checkbox"] {
            assert!(
                !dom_heal_accepts(role, "Add post", role, "Post all", "#tweetButton"),
                "{role}"
            );
            assert!(!dom_heal_accepts(
                role,
                "Delete",
                role,
                "Delete all",
                "button[data-testid=\"del\"]"
            ));
        }
    }

    #[test]
    fn a_suggested_ref_is_adopted_and_kept_by_the_next_snapshot() {
        let mut m = RefMap::new();
        m.begin_snapshot();
        let e1 = m.snapshot_ref(Some(10), None, "button", "Save");
        m.add(e1.clone(), Some(10), "button", "Save", None);
        assert_eq!(
            m.known_ref_for(10, None, "button", "Save"),
            Some(e1.clone())
        );
        assert_eq!(m.known_ref_for(10, None, "button", "Save now"), None);

        m.adopt_minted(ref_hints::MintedRef {
            ref_id: "e7".into(),
            backend_node_id: 99,
            frame_id: None,
            role: "button".into(),
            name: "Save now".into(),
            fingerprint: None,
        });
        assert_eq!(m.get("e7").map(|e| e.backend_node_id), Some(Some(99)));
        assert_eq!(m.next_ref_num(), 8);
        // The next snapshot keeps the number the error promised.
        m.begin_snapshot();
        assert_eq!(m.snapshot_ref(Some(99), None, "button", "Save now"), "e7");
        // A taken id is never overwritten.
        m.add("e8".into(), Some(5), "link", "Help", None);
        m.adopt_minted(ref_hints::MintedRef {
            ref_id: "e8".into(),
            backend_node_id: 6,
            frame_id: None,
            role: "button".into(),
            name: "x".into(),
            fingerprint: None,
        });
        assert_eq!(m.get("e8").map(|e| e.role.as_str()), Some("link"));
    }

    #[test]
    fn a_refused_guess_is_explained_and_offered_first() {
        let entry = RefEntry {
            backend_node_id: Some(42),
            role: "button".into(),
            name: "Save".into(),
            nth: None,
            selector: None,
            frame_id: None,
            fingerprint: None,
            dom_sourced: false,
            hidden: false,
            ax_identity: None,
        };
        let g = Guess {
            backend_node_id: 77,
            role: "button".into(),
            name: "Save now".into(),
            how: RelocationHow::Adaptive,
            score: Some(0.8),
            fingerprint: None,
        };
        let note = guess_note(&entry, &g);
        assert!(note.contains("[button \"Save now\"]"), "{note}");
        assert!(note.contains("adaptive, score 0.80"), "{note}");
        assert!(note.contains("not acted on"), "{note}");
        // Outside a command no ref can be minted (nothing would adopt it), so
        // only snapshot refs are offered.
        let mut m = RefMap::new();
        m.add("e9".into(), Some(60), "button", "Save draft", None);
        let s = ref_suggestions(&m, "e5", &entry, None, Some(&g));
        assert_eq!(
            s.iter().map(|x| x.ref_id.as_str()).collect::<Vec<_>>(),
            vec!["e9"]
        );
    }

    /// #356: the refusal must lead with locators that keep the guard on, not
    /// with "disable the check".
    #[test]
    fn a_refusal_offers_usable_selectors_and_preserves_the_guard() {
        let base = unconfirmed_ref_error(
            "e41",
            "textbox",
            "手机号",
            "the node is no longer in the accessibility tree",
        );
        let hints = vec![LocatorHint {
            role: "textbox".to_string(),
            name: "手机号".to_string(),
            selector: "input[name=\"username\"]".to_string(),
        }];
        let err = insert_locator_hints(&base, &hints);
        let hint_at = err
            .find("input[name=\"username\"]")
            .expect("selector offered");
        let guard_at = err
            .find(REF_GUARD_ADVICE_MARKER)
            .expect("guard advice kept");
        assert!(hint_at < guard_at, "{err}");
        assert!(!err.contains("AGENT_BROWSER_VERIFY_REF=0"), "{err}");
        assert!(
            !err.contains("document.querySelector(...).click()"),
            "{err}"
        );
        assert!(err.contains("[textbox \"手机号\"]"), "{err}");
        // No hints: message unchanged.
        assert_eq!(insert_locator_hints(&base, &[]), base);
    }

    #[test]
    fn locator_hint_candidates_are_ranked_by_name_closeness() {
        let pool = vec![
            (1, "搜索".to_string()),
            (2, "手机号或邮箱".to_string()),
            (3, "手机号".to_string()),
        ];
        let ranked: Vec<i64> = rank_hint_candidates("手机号", &pool)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ranked, vec![3, 2, 1]);
    }

    #[test]
    fn an_unfinished_reanchor_does_not_claim_the_element_is_gone() {
        let err = unconfirmed_ref_error("e1", "textbox", "x", "the probe timed out");
        assert!(err.contains(NOT_ON_PAGE));
        let reworded = err.replace(NOT_ON_PAGE, REANCHOR_UNFINISHED);
        assert!(!reworded.contains("is on the page now"), "{reworded}");
    }

    #[test]
    fn test_build_selector_js_css() {
        let js = build_selector_js("#submit-btn");
        // CSS is now tried via a `sel` variable, with a visible-text fallback
        // appended (issue #24-B). It must still use querySelector (not xpath).
        assert!(js.contains("const sel = \"#submit-btn\""));
        assert!(js.contains("document.querySelector(sel)"));
        assert!(!js.contains("document.evaluate"));
    }

    #[test]
    fn test_build_find_element_js_text_fallback() {
        // A bare label gets a text-matching fallback so `click "購入手続きへ"`
        // resolves by visible text, not just CSS (issue #24-B).
        let js = build_find_element_js("購入手続きへ");
        assert!(js.contains("購入手続きへ"));
        assert!(js.contains("interactive")); // the text-match branch
        assert!(js.contains("textOf"));
        // `text=` forces the text path (skips CSS).
        let forced = build_find_element_js("text=Buy now");
        assert!(forced.contains("true ? null")); // force_text => css skipped
                                                 // xpath is unchanged.
        let xp = build_find_element_js("xpath=//button");
        assert!(xp.contains("document.evaluate"));
        assert!(!xp.contains("interactive"));
    }

    #[test]
    fn test_build_selector_js_xpath() {
        let js = build_selector_js("xpath=//button[@id='ok']");
        assert!(js.contains("document.evaluate(\"//button[@id='ok']\", document, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null)"));
        assert!(!js.contains("document.querySelector"));
    }

    #[test]
    fn test_bare_xpath_is_detected_without_prefix() {
        // `//…`, `/…`, `(…)`, `./…`, `..` can't start a CSS selector, so they are
        // XPath even without the `xpath=` prefix (issue #202).
        assert_eq!(
            xpath_of("//*[contains(text(),'x')]"),
            Some("//*[contains(text(),'x')]")
        );
        assert_eq!(xpath_of("(//li)[2]"), Some("(//li)[2]"));
        assert_eq!(xpath_of("./span"), Some("./span"));
        assert_eq!(xpath_of("xpath=//a"), Some("//a"));
        assert_eq!(xpath_of("#id"), None);
        assert_eq!(xpath_of(".class > a"), None);
        assert_eq!(xpath_of("button"), None);
        let js = build_selector_js("//button[@id='ok']");
        assert!(js.contains("document.evaluate(\"//button[@id='ok']\""));
        assert!(build_count_elements_js("//li").contains("snapshotLength"));
    }

    #[test]
    fn test_xpath_text_miss_gets_the_split_text_hint() {
        let hint = xpath_miss_hint("//*[contains(text(),'LudoAdmin')]").unwrap();
        assert!(hint.contains("FIRST direct text node"));
        assert!(hint.contains("normalize-space(.)"));
        // Only XPath that actually uses text() earns the hint.
        assert!(xpath_miss_hint("//button[@id='ok']").is_none());
        assert!(xpath_miss_hint("#missing").is_none());
    }

    #[test]
    fn test_build_selector_js_xpath_empty() {
        let js = build_selector_js("xpath=");
        assert!(js.contains("document.evaluate"));
    }

    #[test]
    fn test_build_selector_js_not_xpath_prefix() {
        // "xpath" without "=" should be treated as CSS selector
        let js = build_selector_js("xpath//div");
        assert!(js.contains("document.querySelector"));
    }

    #[test]
    fn test_build_count_elements_js_css() {
        let js = build_count_elements_js(".item");
        assert!(js.contains("document.querySelectorAll(\".item\").length"));
        assert!(!js.contains("document.evaluate"));
    }

    #[test]
    fn test_build_count_elements_js_xpath() {
        let js = build_count_elements_js("xpath=//li");
        assert!(js.contains("document.evaluate(\"//li\", document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null).snapshotLength"));
        assert!(!js.contains("querySelectorAll"));
    }

    #[test]
    fn test_box_model_center() {
        let model = BoxModel {
            content: vec![10.0, 20.0, 110.0, 20.0, 110.0, 60.0, 10.0, 60.0],
            padding: vec![],
            border: vec![],
            margin: vec![],
            width: 100,
            height: 40,
        };
        let (x, y) = box_model_center(&model);
        assert!((x - 60.0).abs() < 0.01);
        assert!((y - 40.0).abs() < 0.01);
    }

    // -----------------------------------------------------------------------
    // resolve_frame_session tests (Issue #925)
    // Cross-origin iframe elements must resolve to the dedicated session.
    // -----------------------------------------------------------------------

    #[test]
    fn test_cross_origin_element_uses_dedicated_session() {
        let mut iframe_sessions = HashMap::new();
        iframe_sessions.insert(
            "cross-origin-frame".to_string(),
            "iframe-session".to_string(),
        );

        let session = resolve_frame_session(
            Some("cross-origin-frame"),
            "parent-session",
            &iframe_sessions,
        );

        assert_eq!(session, "iframe-session");
    }

    #[test]
    fn test_same_origin_element_uses_parent_session() {
        let iframe_sessions = HashMap::new();

        let session = resolve_frame_session(
            Some("same-origin-frame"),
            "parent-session",
            &iframe_sessions,
        );

        assert_eq!(session, "parent-session");
    }

    #[test]
    fn test_main_frame_element_uses_parent_session() {
        let iframe_sessions = HashMap::new();

        let session = resolve_frame_session(None, "parent-session", &iframe_sessions);

        assert_eq!(session, "parent-session");
    }
}

#[cfg(test)]
mod derived_identity_tests {
    use super::*;

    fn entry(role: &str, name: &str, ax: Option<AxIdentity>) -> RefEntry {
        RefEntry {
            backend_node_id: Some(7),
            role: role.to_string(),
            name: name.to_string(),
            nth: None,
            selector: None,
            frame_id: None,
            fingerprint: None,
            dom_sourced: false,
            hidden: false,
            ax_identity: ax,
        }
    }

    #[test]
    fn visible_text_drops_padding_editors_add() {
        assert_eq!(visible_text("变迁。\u{200B}\n#少帅\u{a0}"), "变迁。 #少帅");
        assert_eq!(visible_text("\u{200B}"), "");
        assert_eq!(visible_text("  a \t b  "), "a b");
    }

    /// Douyin's "投稿" is `generic ""` in the AX tree. The identity check has
    /// to compare against that, while messages keep the name the agent saw.
    #[test]
    fn a_derived_name_is_checked_against_the_ax_identity() {
        let e = entry(
            "generic",
            "投稿",
            Some(AxIdentity {
                role: "generic".into(),
                name: String::new(),
                source: DerivedName::OwnText,
            }),
        );
        assert_eq!(e.ax_role_name(), ("generic", ""));
        assert!(e.name_is_own_text());
        let plain = entry("button", "Save", None);
        assert_eq!(plain.ax_role_name(), ("button", "Save"));
        assert!(!plain.name_is_own_text());
        let label = entry(
            "radio",
            "Express",
            Some(AxIdentity {
                role: "LabelText".into(),
                name: String::new(),
                source: DerivedName::Context,
            }),
        );
        assert_eq!(label.ax_role_name(), ("LabelText", ""));
        assert!(!label.name_is_own_text());
    }

    /// Refs persisted before the field existed still load, and an entry with
    /// no derived identity serializes exactly as before.
    #[test]
    fn ax_identity_is_optional_on_disk() {
        let old = r#"{"backend_node_id":1,"role":"button","name":"Go","nth":null,"selector":null,"frame_id":null,"fingerprint":null}"#;
        let e: RefEntry = serde_json::from_str(old).unwrap();
        assert!(e.ax_identity.is_none());
        let json = serde_json::to_string(&entry("button", "Go", None)).unwrap();
        assert!(!json.contains("ax_identity"), "{json}");
        let derived = entry(
            "generic",
            "投稿",
            Some(AxIdentity {
                role: "generic".into(),
                name: String::new(),
                source: DerivedName::OwnText,
            }),
        );
        let back: RefEntry =
            serde_json::from_str(&serde_json::to_string(&derived).unwrap()).unwrap();
        assert_eq!(back, derived);
    }

    /// The re-read text confirms the same content however the page wraps it,
    /// and refuses a node now showing something else — the wrong-target guard.
    #[test]
    fn own_text_must_still_say_what_the_snapshot_said() {
        assert!(own_text_matches("#少帅302.6亿", "#少帅302.6亿", ""));
        assert!(own_text_matches(
            "#少帅302.6亿",
            "",
            "\n  #少帅302.6亿\u{200B}\u{a0}"
        ));
        assert!(own_text_matches("投稿", "投稿", "投稿"));
        assert!(!own_text_matches("投稿", "充钻石", "充钻石"));
        assert!(!own_text_matches("投稿", "", ""));
        // Nothing recorded to compare with: never a confirmation.
        assert!(!own_text_matches("\u{200B}", "\u{200B}", ""));
    }

    #[test]
    fn only_css_and_xpath_need_a_unique_match() {
        assert!(selector_needs_unique_match(".iLNqted2.DiddnkXT"));
        assert!(selector_needs_unique_match("//div[@role='button']"));
        assert!(!selector_needs_unique_match("@e12"));
        assert!(!selector_needs_unique_match("text=投稿"));
        assert!(!selector_needs_unique_match(""));
    }

    #[test]
    fn the_ambiguity_refusal_lists_matches_and_the_way_out() {
        let probe = json!({
            "count": 7,
            "matches": [
                { "tag": "div", "text": "投稿", "x": 960, "y": 28, "w": 48, "h": 32, "visible": true },
                { "tag": "div", "text": "充钻石", "x": 1040, "y": 28, "w": 60, "h": 32, "visible": true },
                { "tag": "div", "text": "", "x": 0, "y": 0, "w": 0, "h": 0, "visible": false },
            ],
        });
        let msg = ambiguous_selector_message(".iLNqted2.DiddnkXT", &probe).unwrap();
        assert!(msg.starts_with(SELECTOR_AMBIGUOUS_PREFIX), "{msg}");
        assert!(msg.contains("matches 7 elements"), "{msg}");
        assert!(
            msg.contains("[0] <div> \"投稿\" at (960,28) 48x32\n"),
            "{msg}"
        );
        assert!(
            msg.contains("[1] <div> \"充钻石\" at (1040,28) 60x32\n"),
            "{msg}"
        );
        assert!(msg.contains("[2] <div> \"\" at (0,0) 0x0, hidden"), "{msg}");
        assert!(msg.contains("and 2 more"), "{msg}");
        assert!(
            msg.contains("find nth <index> \".iLNqted2.DiddnkXT\" <action>"),
            "{msg}"
        );
        assert!(ambiguous_selector_message(".x", &json!({ "count": 1 })).is_none());
        assert!(ambiguous_selector_message(".x", &Value::Null).is_none());
    }

    #[test]
    fn the_ambiguity_probe_reads_css_and_xpath() {
        let css = build_ambiguity_probe_js(".a > b");
        assert!(
            css.contains(r#"document.querySelectorAll(".a > b")"#),
            "{css}"
        );
        let xp = build_ambiguity_probe_js("//li");
        assert!(xp.contains("ORDERED_NODE_SNAPSHOT_TYPE"), "{xp}");
        assert!(xp.contains(r#""//li""#), "{xp}");
    }
}

#[cfg(test)]
#[path = "click_frame_tests.rs"]
mod click_frame_tests;
#[cfg(test)]
#[path = "click_tooltip_tests.rs"]
mod click_tooltip_tests;
