use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex};

use super::cdp::chrome::{
    auto_connect_cdp, launch_chrome, launches_headless, ChromeProcess, LaunchOptions,
};
use super::cdp::client::CdpClient;
use super::cdp::discovery::discover_cdp_url;
use super::cdp::lightpanda::{launch_lightpanda, LightpandaLaunchOptions, LightpandaProcess};
use super::cdp::types::*;
use super::element::{resolve_element_object_id, RefMap};
use super::first_tab;

#[path = "blank_bootstrap.rs"]
mod blank_bootstrap;

/// The daemon's session name, set once at daemon start. Names the Chrome tab
/// group that abs-created tabs land in when driving the user's real Chrome via
/// the `ab-connect` extension, so each agent/session gets its own group.
pub static DAEMON_SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Unit tests run `execute_command` on a bare `DaemonState`, and every one
/// that needed a browser launched a real Chrome on the machine running
/// `cargo test` (launches are headed unless AGENT_BROWSER_ALLOW_HEADLESS=1).
/// On the build box a plain `cargo test` added bursts of `session=default
/// mode=launched(debug-port)` lines to `~/.chrome-use/connect-mode.log`, and
/// none once this refusal was in. In a build without the `e2e-tests` feature,
/// nothing launches; with that feature, every test in the build (unit tests
/// included) can still launch.
#[cfg(all(test, not(feature = "e2e-tests")))]
const UNIT_TEST_LAUNCH_REFUSAL: Option<&str> =
    Some("unit tests never launch a browser (only the e2e-tests feature does)");
#[cfg(not(all(test, not(feature = "e2e-tests"))))]
const UNIT_TEST_LAUNCH_REFUSAL: Option<&str> = None;

/// How long `close()` may spend closing the tabs this session created before it
/// gives up and lets the process exit (issue #192).
///
/// Sized against the two clocks that bracket it: the relay gives each CDP
/// command 8s (`RELAY_COMMAND_TIMEOUT_MS`), and `kill_stale_daemon` force-kills
/// us [`crate::connection::DAEMON_SHUTDOWN_GRACE`] after SIGTERM. Landing under
/// the grace period means a slow relay costs us some tabs, not the clean exit —
/// and the caller's SIGKILL is no longer what decides whether cleanup ran.
pub const OWNED_TAB_CLEANUP_BUDGET: Duration = Duration::from_secs(5);

/// Object group of the field handles a menu-closing tab cycle refocuses.
const REFOCUS_GROUP: &str = "chrome-use-refocus";

#[cfg(test)]
thread_local! {
    /// Makes [`BrowserManager::save_first_tab_record`] fail on this thread.
    static FIRST_TAB_SAVE_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// Treats every connection made on this thread as the extension relay.
    static RELAY_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn relay_for_test(relay: bool) {
    RELAY_FOR_TEST.with(|r| r.set(relay));
}

#[cfg(test)]
pub(crate) fn first_tab_save_fails_for_test(fails: bool) {
    FIRST_TAB_SAVE_FAILS.with(|f| f.set(fails));
}

/// The contract version of `ABExt.tabPresence` this CLI understands. A relay
/// reply without `tabPresenceVersion` (ab-connect 0.5.32 and older) never
/// proves a tab gone.
const TAB_PRESENCE_VERSION: u64 = 1;

fn untracked_registry_absence(v: &Value, target: &str) -> bool {
    v.get("tabPresenceVersion").and_then(Value::as_u64) == Some(TAB_PRESENCE_VERSION)
        && v.get("targetId").and_then(Value::as_str) == Some(target)
        && v.get("tabId") == Some(&Value::Null)
        && v.get("presence").and_then(Value::as_str) == Some("unknown")
        && v.get("listed").and_then(Value::as_bool) == Some(false)
}

/// Whether Chrome's target registry omits `target` on two `ABExt.tabPresence`
/// reads in a row, asked without a tab id: the proof `close --forget-untracked`
/// takes to drop a record it cannot confirm by tab id. It does not prove a tab
/// was closed.
async fn registry_omits_twice(
    client: &Arc<CdpClient>,
    target: &str,
    deadline: tokio::time::Instant,
) -> bool {
    for _ in 0..2 {
        let reply = within_deadline(
            deadline,
            client.send_command_typed::<_, Value>(
                "ABExt.tabPresence",
                &json!({"targetId": target, "tabId": null}),
                None,
            ),
        )
        .await;
        if !reply.as_ref().is_some_and(|r| {
            r.as_ref()
                .is_ok_and(|v| untracked_registry_absence(v, target))
        }) {
            return false;
        }
    }
    true
}

/// First ab-connect build that answers `ABExt.tabPresence`.
pub const TAB_PRESENCE_MIN_EXTENSION_VERSION: &str = "0.5.33";

/// One deadline for the whole close-and-verify sequence: identity lookups,
/// the closes, and every read-back. Each call gets only what is left of it, so
/// sixteen hanging tabs cost this, not sixteen timeouts in a row; whatever is
/// not confirmed by then stays unverified and keeps its ownership. Well under
/// the CLI's 45 s read budget.
pub const CLOSE_TOTAL_BUDGET: Duration = Duration::from_secs(15);

/// How long a tab Chrome acknowledged closing but still reports is re-read.
/// `Target.closeTarget` answers before Chrome has removed the tab, so one read
/// straight after it is not the verdict. Capped by [`CLOSE_TOTAL_BUDGET`].
pub const CLOSE_VERIFY_BUDGET: Duration = Duration::from_secs(3);

/// The most a single lookup or read-back may take, within the deadline.
const CLOSE_VERIFY_CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// How many lookups or read-backs run at once.
const CLOSE_VERIFY_CONCURRENCY: usize = 8;

/// Whether a tab `close` asked Chrome to remove is gone, by an authoritative
/// source: over the relay, the extension's structured `ABExt.tabPresence`
/// (Chrome's target registry for the exact target, then the exact tab id); on
/// a direct CDP connection, Chrome's own target list. The relay's
/// `Target.getTargets` is its cached, group-scoped list and proves nothing,
/// and neither does an empty `{success: true}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabPresence {
    Absent,
    Present,
    /// No authoritative answer; the tab may still be open.
    Unverified(String),
    /// The extension cannot answer at all (older than
    /// [`TAB_PRESENCE_MIN_EXTENSION_VERSION`]); also unverified.
    Unsupported(String),
}

/// The adopted targets and, of them, those taken by name, as last written to
/// the session's adoption record.
type PersistedAdoptions = (HashSet<String>, HashSet<String>);

/// A tab that left the session's list, as it was last seen there.
#[derive(Debug, Clone)]
struct DroppedTab {
    tab_id: u32,
    label: Option<String>,
    url: String,
    title: String,
    adopted: bool,
}

/// What a close over a saved record found out besides the closed ids.
#[derive(Debug, Default)]
pub struct CloseNotes {
    /// Records taken over from an ended session that Chrome no longer lists
    /// (#937): dropped, not closed.
    pub dropped: Vec<String>,
    /// Per closed target: `title` and `url` as Chrome listed it right before
    /// the close, or `alreadyGone` when it was gone by then (#993).
    pub details: HashMap<String, Value>,
}

/// What `close` did to the tabs the session created, as read back afterwards.
#[derive(Debug, Clone, Default)]
pub struct CloseReport {
    /// A browser this session launched was shut down (and its process reaped).
    pub browser_closed: bool,
    /// The tabs confirmed gone. One with `alreadyGone` was gone before the
    /// close started (the session's record still named it); `to_json` lists
    /// those apart, as `tabsAlreadyGone`.
    pub tabs_closed: Vec<Value>,
    /// Tabs confirmed still open.
    pub still_open: Vec<Value>,
    /// Tabs whose absence could not be confirmed.
    pub unverified: Vec<Value>,
    /// Which source confirmed it: `extension-tabs`, `cdp-targets`,
    /// `browser-exit`; `None` when there was nothing to close.
    pub verified_by: Option<&'static str>,
    /// Records taken over from an ended session (#937) that had no Chrome tab
    /// id and whose target Chrome's registry omitted on two reads: dropped
    /// from the ownership record, not reported closed.
    pub ownership_dropped: Vec<Value>,
}

impl CloseReport {
    /// Every tab the session created is confirmed gone.
    pub fn is_complete(&self) -> bool {
        self.still_open.is_empty() && self.unverified.is_empty()
    }

    /// Fold in tabs closed earlier over another connection (#485).
    pub fn with_closed_ids(mut self, ids: Vec<String>, verified_by: &'static str) -> Self {
        if !ids.is_empty() && self.verified_by.is_none() {
            self.verified_by = Some(verified_by);
        }
        self.tabs_closed.extend(
            ids.into_iter()
                .map(|id| json!({ "targetId": id, "ownership": "created" })),
        );
        self
    }

    /// Fill in what is known about the closed tabs, by target id, without
    /// replacing a field a row already has a value for.
    pub fn with_details(mut self, details: &HashMap<String, Value>) -> Self {
        for row in &mut self.tabs_closed {
            let known = row
                .get("targetId")
                .and_then(Value::as_str)
                .and_then(|t| details.get(t))
                .and_then(Value::as_object);
            if let (Some(known), Some(row)) = (known, row.as_object_mut()) {
                for (key, value) in known {
                    let field = row.entry(key.clone()).or_insert(Value::Null);
                    if field.is_null() || field == "" {
                        *field = value.clone();
                    }
                }
            }
        }
        self
    }

    /// `tabs_closed` as (the ones this close closed, the ones gone before it).
    fn closed_and_already_gone(&self) -> (Vec<Value>, Vec<Value>) {
        let (mut gone, closed): (Vec<Value>, Vec<Value>) = self
            .tabs_closed
            .iter()
            .cloned()
            .partition(|t| t.get("alreadyGone").and_then(Value::as_bool) == Some(true));
        for tab in gone.iter_mut().filter_map(Value::as_object_mut) {
            tab.remove("alreadyGone");
        }
        (closed, gone)
    }

    pub fn to_json(&self) -> Value {
        let (closed, already_gone) = self.closed_and_already_gone();
        let mut out = json!({
            "closed": true,
            "tabsClosed": closed,
            "verifiedAbsent": self.is_complete(),
        });
        if !already_gone.is_empty() {
            out["tabsAlreadyGone"] = json!(already_gone);
        }
        if let Some(by) = self.verified_by {
            out["verifiedBy"] = json!(by);
        }
        if self.browser_closed {
            out["browserClosed"] = json!(true);
        }
        if !self.ownership_dropped.is_empty() {
            let ids: Vec<Value> = self
                .ownership_dropped
                .iter()
                .filter_map(|t| t.get("targetId").cloned())
                .collect();
            out["ownershipDropped"] = json!(ids);
            out["verifiedAbsent"] = json!(false);
            out["tabClosureUnverified"] = json!(true);
        }
        out
    }

    /// The error a `close` that left tabs behind returns. Names each tab and
    /// the next step; the session and its ownership record are kept, so the
    /// retry has everything the first attempt had.
    pub fn incomplete_error(&self, recovery_requested: bool) -> String {
        // An old identity is still evidence of ownership even if the relay
        // could not follow a replacement. Do not offer a target-only recovery.
        let untracked = |t: &Value| t.get("tabId").is_none();
        let replaced = |t: &Value| {
            untracked(t)
                && t.get("reason").and_then(Value::as_str) == Some(REPLACEMENT_NOT_FOLLOWED)
        };
        let has_untracked = self.unverified.iter().any(untracked);
        let cannot_forget = has_untracked
            && (recovery_requested
                || self
                    .unverified
                    .iter()
                    .filter(|t| untracked(t))
                    .all(replaced));
        let session = DAEMON_SESSION.get().map_or("<session>", String::as_str);
        let give_up = format!(
            "`chrome-use session stop {session} --force` ends the session: it tries once more \
             to close its tabs, then drops the record of any it could not close and leaves those \
             open. Look at `chrome-use tab list` first and `chrome-use keep` a tab to save"
        );
        let closed_now = self.closed_and_already_gone().0.len();
        let total = self.tabs_closed.len() + self.still_open.len() + self.unverified.len();
        let mut parts = Vec::new();
        if !self.still_open.is_empty() {
            parts.push(format!(
                "{} of the {total} tab(s) this session created are still open: {}",
                self.still_open.len(),
                describe_tabs(&self.still_open)
            ));
        }
        if !self.unverified.is_empty() {
            parts.push(format!(
                "{} of the {total} tab(s) could not be confirmed closed (unverified): {}",
                self.unverified.len(),
                describe_tabs(&self.unverified)
            ));
            let old_extension = self
                .unverified
                .iter()
                .any(|t| t.get("extensionUpdate").and_then(Value::as_bool) == Some(true));
            if old_extension {
                parts.push(format!(
                    "the ab-connect extension cannot confirm a tab is gone; update it to {} or \
                     newer",
                    TAB_PRESENCE_MIN_EXTENSION_VERSION
                ));
            }
            if !cannot_forget && has_untracked {
                parts.push(
                    "an (untracked tab) is a tab this session's ownership record still lists \
                     but no open tab of this session matches, so only its target id is known \
                     and there is no Chrome tab id to check it by; retrying `close` cannot \
                     confirm it. When its reason says the target is not listed, Chrome's \
                     target registry no longer has it: `chrome-use close --forget-untracked` \
                     reads that registry twice and drops the record only if both reads omit \
                     the target. It closes nothing and does not prove the tab is gone; \
                     `chrome-use tab list` shows what is still open"
                        .into(),
                );
            }
        }
        if !self.ownership_dropped.is_empty() {
            parts.push(format!(
                "{} record(s) taken over from an ended session were dropped, not closed: \
                 Chrome no longer lists their targets",
                self.ownership_dropped.len()
            ));
        }
        // Retrying cannot confirm a record without a tab id; say so rather than
        // send the agent round the same `close` again.
        let only_untracked = self.still_open.is_empty()
            && !self.unverified.is_empty()
            && self.unverified.iter().all(untracked);
        if only_untracked && cannot_forget {
            let next = if self.unverified.iter().any(replaced) {
                format!(
                    "Chrome replaced a tab and its replacement could not be found, so it may \
                     still be open and `close` cannot settle its record. {give_up}"
                )
            } else {
                format!(
                    "the remaining records could not be checked. Retry `chrome-use close` once; \
                     if they are still named, {give_up}"
                )
            };
            return format!(
                "close incomplete: {next}. {}. {} closed and verified absent.",
                parts.join("; "),
                closed_now
            );
        }
        if only_untracked {
            // The one thing to do goes first (#937): agents stopped reading
            // before the end of the explanation and ran `done` again.
            return format!(
                "close incomplete: next, run `chrome-use close --forget-untracked`, which drops \
                 the (untracked tab) records whose targets Chrome no longer lists and then \
                 finishes the close. {}. {} closed and verified absent. \
                 The session and its tab ownership were kept.",
                parts.join("; "),
                closed_now
            );
        }
        let mut next =
            "The session and its tab ownership were kept: retry `chrome-use close`; run \
             `chrome-use tab list` to see the tabs, or `chrome-use tab <id>` then \
             `chrome-use keep` to leave one to the user."
                .to_string();
        if cannot_forget {
            next.push_str(&format!(
                " If only an (untracked tab) is left after that, {give_up}."
            ));
        }
        format!(
            "close incomplete: {}. {} closed and verified absent. {next}",
            parts.join("; "),
            closed_now
        )
    }
}

fn describe_tabs(tabs: &[Value]) -> String {
    tabs.iter()
        .map(|t| {
            let mut s = t
                .get("tabId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| "(untracked tab)".to_string());
            if let Some(label) = t.get("label").and_then(Value::as_str) {
                s.push_str(&format!(" \"{label}\""));
            }
            let target = t.get("targetId").and_then(Value::as_str).unwrap_or("");
            s.push_str(&format!(" (targetId {target}"));
            if let Some(url) = t
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            {
                s.push_str(&format!(", {url}"));
            }
            if let Some(reason) = t.get("reason").and_then(Value::as_str) {
                s.push_str(&format!(", {reason}"));
            }
            s.push(')');
            s
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Read `ABExt.tabPresence`'s structured answer for `target_id`. Only a reply
/// carrying the contract version, naming the same target, says anything:
/// `absent` and `present` are taken as given, with the tab id the target is in
/// now (it changes when Chrome replaces a tab). An error, a reply without the
/// version (an older extension), or one about another target is unverified.
pub(crate) fn presence_from_tab_presence(
    result: &Result<Value, String>,
    target_id: &str,
    asked_tab: Option<i64>,
) -> (TabPresence, Option<i64>) {
    let v = match result {
        Ok(v) => v,
        // The error text is not carried into the reason: it is not evidence,
        // and an older extension's answer to an unknown method can read like
        // a lost tab, which the command layer would treat as one.
        Err(_) => {
            return (
                TabPresence::Unsupported(
                    "the extension did not answer ABExt.tabPresence".to_string(),
                ),
                None,
            )
        }
    };
    match v.get("tabPresenceVersion").and_then(Value::as_u64) {
        Some(TAB_PRESENCE_VERSION) => {}
        None => {
            return (
                TabPresence::Unsupported(
                    "the extension does not report tab presence (no tabPresenceVersion)"
                        .to_string(),
                ),
                None,
            )
        }
        // A contract this CLI does not know: its answers are not evidence.
        Some(other) => {
            return (
                TabPresence::Unverified(format!(
                    "the extension answered tab presence version {other}, which this CLI does \
                     not know"
                )),
                None,
            )
        }
    }
    if v.get("targetId").and_then(Value::as_str) != Some(target_id) {
        return (
            TabPresence::Unverified("the extension answered for another target".to_string()),
            None,
        );
    }
    let tab = v.get("tabId").and_then(Value::as_i64).filter(|id| *id >= 0);
    match v.get("presence").and_then(Value::as_str) {
        // Absence is about one exact tab: the one asked about, named back
        // with a valid id. Anything less is not proof the tab is gone.
        Some("absent") => match (tab, asked_tab) {
            (Some(tab), Some(asked)) if tab == asked => (TabPresence::Absent, Some(tab)),
            _ => (
                TabPresence::Unverified(
                    "the extension reported the tab absent without the exact tab id asked about"
                        .to_string(),
                ),
                asked_tab,
            ),
        },
        Some("present") => (TabPresence::Present, tab),
        _ => (
            TabPresence::Unverified(close_reason(
                v.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("the extension could not tell"),
            )),
            tab,
        ),
    }
}

/// On a direct CDP connection Chrome's own target list is the record.
pub(crate) fn presence_from_targets(
    result: &Result<GetTargetsResult, String>,
    target_id: &str,
) -> TabPresence {
    match result {
        Ok(list) if list.target_infos.iter().any(|t| t.target_id == target_id) => {
            TabPresence::Present
        }
        Ok(_) => TabPresence::Absent,
        Err(e) => TabPresence::Unverified(close_reason(&format!(
            "Chrome's target list could not be read: {e}"
        ))),
    }
}

/// A reason a close could not be confirmed, as it goes into the error. Text
/// that reads like a lost tab or a refused debugger is replaced: the command
/// layer would take the whole `close` error for that and retry or reword it,
/// when the close itself is what failed.
fn close_reason(text: &str) -> String {
    if is_stale_target_error(text) || is_debugger_access_denied(text) {
        "the browser reported an error reading the tab back".to_string()
    } else {
        text.to_string()
    }
}

/// Run `call` with at most [`CLOSE_VERIFY_CALL_TIMEOUT`], and never past
/// `deadline`. `None` when it did not answer in time.
async fn within_deadline<T>(
    deadline: tokio::time::Instant,
    call: impl Future<Output = Result<T, String>>,
) -> Option<Result<T, String>> {
    let cap = std::cmp::min(
        deadline,
        tokio::time::Instant::now() + CLOSE_VERIFY_CALL_TIMEOUT,
    );
    tokio::time::timeout_at(cap, call).await.ok()
}

const NO_ANSWER_IN_BUDGET: &str = "no answer within the close budget";

/// One `ABExt.tabPresence` read for `target_id`, with the tab id it was last
/// known in (or none).
async fn read_tab_presence(
    client: &Arc<CdpClient>,
    target_id: &str,
    tab_id: Option<i64>,
    deadline: tokio::time::Instant,
) -> (TabPresence, Option<i64>) {
    match within_deadline(
        deadline,
        client.send_command_typed::<_, Value>(
            "ABExt.tabPresence",
            &json!({ "targetId": target_id, "tabId": tab_id }),
            None,
        ),
    )
    .await
    {
        Some(read) => presence_from_tab_presence(&read, target_id, tab_id),
        None => (
            TabPresence::Unverified(NO_ANSWER_IN_BUDGET.to_string()),
            tab_id,
        ),
    }
}

/// Close `targets` (deletion rights the caller has already established), then
/// read each one back from an authoritative source, all under one deadline
/// `budget` from now. `chrome_tabs` maps targets to the Chrome tab ids they
/// were last seen in; over the relay each target's current tab is looked up
/// before closing, since a replaced tab moves its target to a new id. Returns
/// each target's presence; one not confirmed by the deadline is unverified.
async fn close_and_verify_targets(
    client: &Arc<CdpClient>,
    targets: &HashSet<String>,
    chrome_tabs: HashMap<String, i64>,
    on_relay: bool,
    budget: Duration,
) -> HashMap<String, TabPresence> {
    close_and_verify_targets_tracking(client, targets, chrome_tabs, on_relay, budget, &|_, _| {})
        .await
        .verdicts
}

/// What [`close_and_verify_targets_tracking`] read.
struct CloseOutcome {
    /// Each target's presence after the close.
    verdicts: HashMap<String, TabPresence>,
    /// The Chrome tab id each target was last seen in.
    chrome_tabs: HashMap<String, i64>,
    /// The targets that read absent before any close was sent. A read that
    /// could not tell leaves its target out.
    already_gone: HashSet<String>,
}

/// Title and url of every tab Chrome lists, by target id, for naming tabs a
/// record holds without a page. Empty when the list cannot be read.
async fn describe_listed_tabs(
    client: &Arc<CdpClient>,
    on_relay: bool,
    deadline: tokio::time::Instant,
) -> HashMap<String, Value> {
    let method = if on_relay {
        "ABRelay.getAllTargets"
    } else {
        "Target.getTargets"
    };
    match within_deadline(
        deadline,
        client.send_command_typed::<_, GetTargetsResult>(method, &json!({}), None),
    )
    .await
    {
        Some(Ok(list)) => list
            .target_infos
            .into_iter()
            .map(|t| {
                let row = json!({ "title": sanitize_title(&t.title), "url": t.url });
                (t.target_id, row)
            })
            .collect(),
        _ => HashMap::new(),
    }
}

/// [`close_and_verify_targets`], also returning which targets were gone before
/// the close and the Chrome tab id each target was last seen in, so a caller
/// that cannot confirm a close yet can pass the same ids to a later read-back
/// (#486). `learned` hears each target → tab id
/// mapping the pre-close lookup confirms, before any close or read-back is
/// awaited, so a caller whose future is dropped mid-way still has it.
async fn close_and_verify_targets_tracking(
    client: &Arc<CdpClient>,
    targets: &HashSet<String>,
    mut chrome_tabs: HashMap<String, i64>,
    on_relay: bool,
    budget: Duration,
    learned: &(dyn Fn(&str, i64) + Sync),
) -> CloseOutcome {
    let mut already_gone = HashSet::new();
    let deadline = tokio::time::Instant::now() + budget;
    let ordered: Vec<String> = targets.iter().cloned().collect();
    if on_relay {
        let lookups: Vec<(String, (TabPresence, Option<i64>))> =
            futures_util::stream::iter(ordered.iter().cloned())
                .map(|target| {
                    let known = chrome_tabs.get(&target).copied();
                    async move {
                        let read = read_tab_presence(client, &target, known, deadline).await;
                        (target, read)
                    }
                })
                .buffer_unordered(CLOSE_VERIFY_CONCURRENCY)
                .collect()
                .await;
        for (target, (presence, tab)) in lookups {
            match (presence, tab) {
                (TabPresence::Present, Some(tab)) => {
                    learned(&target, tab);
                    chrome_tabs.insert(target, tab);
                }
                (TabPresence::Absent, _) => {
                    already_gone.insert(target);
                }
                _ => {}
            }
        }
    } else if let Some(read) = within_deadline(
        deadline,
        client.send_command_typed::<_, GetTargetsResult>("Target.getTargets", &json!({}), None),
    )
    .await
    {
        already_gone.extend(
            ordered
                .iter()
                .filter(|t| presence_from_targets(&read, t) == TabPresence::Absent)
                .cloned(),
        );
    }
    // The acknowledgement decides nothing: the read-back below does, in both
    // directions (an acknowledged tab that is still there, or a refused close
    // of a tab that was already gone).
    let mut unacked = targets.clone();
    let close_cap = std::cmp::min(
        deadline,
        tokio::time::Instant::now() + OWNED_TAB_CLEANUP_BUDGET,
    );
    close_created_targets(client, &mut unacked, close_cap).await;

    let mut verdicts: HashMap<String, TabPresence> = HashMap::new();
    let reread_until = std::cmp::min(deadline, tokio::time::Instant::now() + CLOSE_VERIFY_BUDGET);
    loop {
        let pending: Vec<String> = ordered
            .iter()
            .filter(|t| !matches!(verdicts.get(*t), Some(TabPresence::Absent)))
            .cloned()
            .collect();
        if on_relay {
            let reads: Vec<(String, (TabPresence, Option<i64>))> =
                futures_util::stream::iter(pending)
                    .map(|target| {
                        let known = chrome_tabs.get(&target).copied();
                        async move {
                            let read = read_tab_presence(client, &target, known, deadline).await;
                            (target, read)
                        }
                    })
                    .buffer_unordered(CLOSE_VERIFY_CONCURRENCY)
                    .collect()
                    .await;
            for (target, (presence, tab)) in reads {
                // Follow the target to its current tab (a replacement).
                if let Some(tab) = tab {
                    // A confirmed new home goes to the caller now, before the
                    // next read-back is awaited (#486).
                    if presence == TabPresence::Present {
                        learned(&target, tab);
                    }
                    chrome_tabs.insert(target.clone(), tab);
                }
                verdicts.insert(target, presence);
            }
        } else {
            let read = within_deadline(
                deadline,
                client.send_command_typed::<_, GetTargetsResult>(
                    "Target.getTargets",
                    &json!({}),
                    None,
                ),
            )
            .await
            .unwrap_or_else(|| Err(NO_ANSWER_IN_BUDGET.to_string()));
            for target in pending {
                let presence = presence_from_targets(&read, &target);
                verdicts.insert(target, presence);
            }
        }
        // Only a tab still reported open is worth reading again; an
        // unverifiable one stays unverifiable.
        let waiting = verdicts.values().any(|v| *v == TabPresence::Present);
        let now = tokio::time::Instant::now();
        if !waiting || now + Duration::from_millis(200) >= reread_until {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for target in ordered {
        verdicts.entry(target).or_insert_with(|| {
            TabPresence::Unverified("not read back within the close budget".to_string())
        });
    }
    CloseOutcome {
        verdicts,
        chrome_tabs,
        already_gone,
    }
}

/// How much of [`CLOSE_TOTAL_BUDGET`] `close` gives the extension to follow
/// the tabs Chrome replaced, before it closes them. The extension waits up to
/// 8 s for a discarded tab to reload before it attaches it, and keeps retrying
/// a tab closed in the last 8 s for about 6 s before it answers that the tab
/// is gone.
const FOLLOW_REPLACED_BUDGET: Duration = Duration::from_secs(8);

/// Why a tab whose old identity reads absent is not reported closed.
const REPLACEMENT_NOT_FOLLOWED: &str =
    "its old tab id and target are absent, but Chrome may have put another tab in its place (a \
     discarded tab gets a new id) that could not be followed, so it may still be open";

/// Why `tab close` leaves the session's last tab alone.
const LAST_TAB_CLOSE_REFUSED: &str =
    "Cannot close the session's last tab on its own; run `chrome-use close` to end the session, \
     which closes it and verifies it is gone";

/// What became of a tab whose recorded identity (target and Chrome tab id)
/// Chrome no longer has.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Replacement {
    /// Chrome replaced the tab (a discard gives it a new id and a new
    /// target), and the extension followed it there.
    Followed { target_id: String, tab_id: i64 },
    /// Chrome restored the tab, of a session without a tab group, after its
    /// window was closed. The extension names it and has not attached it.
    Restored { target_id: String, tab_id: i64 },
    /// There is no replacement: the tab was closed.
    Gone,
    /// Neither could be established; a replacement may be open.
    Unknown,
}

/// Over the relay, what became of each tab in `tabs` (target id and the
/// Chrome tab id it was recorded in) that Chrome no longer has under that
/// identity; tabs still there get no entry, and a tab whose presence cannot
/// be read is `Unknown`. The extension keeps a record of the tabs Chrome
/// replaced and follows one when a command names the old tab's session
/// (reloading a discarded replacement in the background first, as it does
/// for any command), but not on a read such as `ABExt.inspectTab`. So one
/// command that changes nothing goes to each such session, then
/// `ABExt.inspectTab` names the tab the session stands for now. Only the
/// extension's answer that the session's tab is gone leaves the absence
/// standing. A command that goes through has reached a tab standing in for
/// the old one, so unless `ABExt.inspectTab` then names that tab, the
/// outcome is `Unknown`, as it is for any other answer, or none in time.
/// A restored tab answers no command before it has loaded, which closing it
/// does not need, so the extension is asked for one first.
async fn follow_replaced_tabs(
    client: &Arc<CdpClient>,
    tabs: Vec<(String, i64)>,
    deadline: tokio::time::Instant,
) -> HashMap<String, Replacement> {
    futures_util::stream::iter(tabs)
        .map(|(target, tab)| async move {
            let (presence, _) = read_tab_presence(client, &target, Some(tab), deadline).await;
            match presence {
                TabPresence::Absent => {}
                TabPresence::Present => return None,
                // A read that cannot tell leaves open whether Chrome replaced the tab.
                _ => return Some((target, Replacement::Unknown)),
            }
            let restored = within_deadline(
                deadline,
                client.send_command_typed::<_, Value>(
                    "ABExt.restoredTab",
                    &json!({ "tabId": tab }),
                    None,
                ),
            )
            .await;
            if let Some(Ok(info)) = restored {
                if let (Some(next), Some(tab_id)) =
                    (info["targetId"].as_str(), info["chromeTabId"].as_i64())
                {
                    let target_id = next.to_string();
                    return Some((target, Replacement::Restored { target_id, tab_id }));
                }
            }
            let session = format!("cb-tab-{tab}");
            let sent = tokio::time::timeout_at(
                deadline,
                client.send_command_no_params("Page.getFrameTree", Some(&session)),
            )
            .await;
            let outcome = match sent {
                Ok(Ok(_)) => {
                    let read = within_deadline(
                        deadline,
                        client.send_command_typed::<_, Value>(
                            "ABExt.inspectTab",
                            &json!({ "sessionId": session, "targetId": target }),
                            None,
                        ),
                    )
                    .await;
                    let named = |info: &Value| match (
                        info["targetId"].as_str(),
                        info["chromeTabId"].as_i64(),
                    ) {
                        (Some(next), Some(id)) if next != target && id > 0 => {
                            Some(Replacement::Followed {
                                target_id: next.to_string(),
                                tab_id: id,
                            })
                        }
                        _ => None,
                    };
                    match read {
                        Some(Ok(info)) => named(&info).unwrap_or(Replacement::Unknown),
                        _ => Replacement::Unknown,
                    }
                }
                // The extension's stale-session answer either says the tab is
                // gone or names a tab still open that it could not attach.
                Ok(Err(error))
                    if is_stale_target_error(&error) && !error.contains("is still open") =>
                {
                    Replacement::Gone
                }
                _ => Replacement::Unknown,
            };
            Some((target, outcome))
        })
        .buffer_unordered(CLOSE_VERIFY_CONCURRENCY)
        .filter_map(|outcome| async move { outcome })
        .collect()
        .await
}

/// The absence of a tab's old identity is no verdict while a replacement of
/// it may be open (`unsure`, from [`follow_replaced_tabs`]).
fn keep_unfollowed_unverified(
    verdicts: &mut HashMap<String, TabPresence>,
    unsure: &HashSet<String>,
) {
    for target in unsure {
        if let Some(verdict) = verdicts.get_mut(target) {
            if *verdict == TabPresence::Absent {
                *verdict = TabPresence::Unverified(REPLACEMENT_NOT_FOLLOWED.to_string());
            }
        }
    }
}

/// Close the targets of a persisted ownership record over `client` and keep in
/// the record only those not confirmed gone. Returns the closed ones' ids, or
/// an error naming how many were left (still open or unverified). With
/// `drop_inherited`, an unverified record this session took over from an ended
/// one (#937), with no tab id, whose target Chrome's registry omits twice,
/// leaves the record too and is named in `notes.dropped`, not among the
/// closed. `notes.details` describes the closed ones.
async fn close_recorded_targets(
    session: &str,
    endpoint: &str,
    client: &Arc<CdpClient>,
    targets: &mut HashSet<String>,
    known_tabs: &HashMap<String, i64>,
    drop_inherited: bool,
    notes: &mut CloseNotes,
) -> Result<Vec<String>, String> {
    let on_relay = crate::connect::is_relay_url(endpoint);
    // The ids the record kept (#899), then the caller's, which are newer.
    let mut chrome_tabs = crate::connection::created_target_chrome_tabs(session, endpoint);
    chrome_tabs.extend(known_tabs.iter().map(|(t, id)| (t.clone(), *id)));
    chrome_tabs.retain(|t, _| targets.contains(t));
    // A tab Chrome replaced is closed where it is now, under the record.
    let started = tokio::time::Instant::now();
    let mut unsure = HashSet::new();
    if on_relay {
        let tabs: Vec<(String, i64)> = chrome_tabs.iter().map(|(t, id)| (t.clone(), *id)).collect();
        let deadline = started + FOLLOW_REPLACED_BUDGET;
        for (old, outcome) in follow_replaced_tabs(client, tabs, deadline).await {
            match outcome {
                Replacement::Followed { target_id, tab_id }
                | Replacement::Restored { target_id, tab_id } => {
                    targets.remove(&old);
                    chrome_tabs.remove(&old);
                    targets.insert(target_id.clone());
                    chrome_tabs.insert(target_id, tab_id);
                }
                Replacement::Unknown => {
                    unsure.insert(old);
                }
                Replacement::Gone => {}
            }
        }
    }
    let mut listed = describe_listed_tabs(client, on_relay, started + FOLLOW_REPLACED_BUDGET).await;
    let inherited = if on_relay && drop_inherited {
        crate::connection::created_target_inherited(session, endpoint)
    } else {
        HashSet::new()
    };
    let CloseOutcome {
        mut verdicts,
        chrome_tabs,
        already_gone,
    } = close_and_verify_targets_tracking(
        client,
        targets,
        chrome_tabs,
        on_relay,
        CLOSE_TOTAL_BUDGET.saturating_sub(started.elapsed()),
        &|_, _| {},
    )
    .await;
    keep_unfollowed_unverified(&mut verdicts, &unsure);
    let total = targets.len();
    let mut closed = Vec::new();
    let mut open = 0usize;
    let mut unverified = 0usize;
    let mut candidates = Vec::new();
    for (target, verdict) in &verdicts {
        match verdict {
            TabPresence::Absent => {
                targets.remove(target);
                let mut row = listed.remove(target).unwrap_or_else(|| json!({}));
                if already_gone.contains(target) {
                    row["alreadyGone"] = json!(true);
                }
                notes.details.insert(target.clone(), row);
                closed.push(target.clone());
            }
            TabPresence::Present => open += 1,
            TabPresence::Unverified(_)
                if inherited.contains(target) && !chrome_tabs.contains_key(target) =>
            {
                candidates.push(target.clone());
            }
            TabPresence::Unverified(_) | TabPresence::Unsupported(_) => unverified += 1,
        }
    }
    if !candidates.is_empty() {
        let deadline = tokio::time::Instant::now() + CLOSE_VERIFY_BUDGET;
        let checks: Vec<(String, bool)> = futures_util::stream::iter(candidates)
            .map(|target| async move {
                let gone = registry_omits_twice(client, &target, deadline).await;
                (target, gone)
            })
            .buffer_unordered(CLOSE_VERIFY_CONCURRENCY)
            .collect()
            .await;
        let mut gone_records = Vec::new();
        for (target, gone) in checks {
            if gone {
                targets.remove(&target);
                gone_records.push(target);
            } else {
                unverified += 1;
            }
        }
        gone_records.sort();
        notes.dropped.extend(gone_records);
    }
    // What is kept is kept with the tab ids the read-back ended on, so a
    // later close can confirm those tabs gone by id (#899).
    crate::connection::write_created_targets_with_tabs(session, endpoint, targets, &chrome_tabs)?;
    if !targets.is_empty() {
        return Err(format!(
            "{} of the {total} tab(s) this session opened are not confirmed closed ({open} still \
             open, {unverified} unverified); their ownership was kept",
            targets.len()
        ));
    }
    closed.sort();
    Ok(closed)
}

/// Close only persisted, endpoint-matched deletion rights without discovering,
/// attaching to, or creating any other tabs. Used after an idle daemon exit.
/// Returns the ids of the tabs confirmed closed.
pub async fn close_persisted_session_tabs_at(
    session: &str,
    endpoint: &str,
) -> Result<Vec<String>, String> {
    close_persisted_session_tabs_reporting(session, endpoint, &mut CloseNotes::default()).await
}

/// [`close_persisted_session_tabs_at`], also dropping the records taken over
/// from an ended session that Chrome no longer lists (#937), named in
/// `notes.dropped`; they are not among the closed.
pub async fn close_persisted_session_tabs_reporting(
    session: &str,
    endpoint: &str,
    notes: &mut CloseNotes,
) -> Result<Vec<String>, String> {
    let mut targets = crate::connection::read_created_targets(session, endpoint);
    if targets.is_empty() {
        return Err(
            "the connected browser does not match the session's saved tab ownership".into(),
        );
    }
    let client = Arc::new(CdpClient::connect(endpoint).await?);
    // Tab ids a failed first-tab cleanup learned on this endpoint (#486).
    let known = first_tab::tab_ids_for(endpoint);
    let closed = close_recorded_targets(
        session,
        endpoint,
        &client,
        &mut targets,
        &known,
        true,
        notes,
    )
    .await;
    if let Ok(ids) = &closed {
        first_tab::forget_tab_ids(endpoint, &ids.iter().cloned().collect());
    }
    closed
}

/// Rediscover the original external browser rather than storing its possibly
/// credential-bearing CDP URL. A mismatch fails closed and keeps deletion rights.
/// Records taken over from an ended session that Chrome no longer lists
/// (#937) are dropped and named in `notes.dropped`.
pub async fn close_persisted_session_tabs(
    session: &str,
    notes: &mut CloseNotes,
) -> Result<Vec<String>, String> {
    let endpoint = auto_connect_cdp().await?;
    close_persisted_session_tabs_reporting(session, &endpoint, notes).await
}

/// Close the tabs this session created, over a new connection to `endpoint`,
/// after the connection that held them died (#485). The tabs are the ones the
/// session's record grants on `endpoint` (the same ownership rules as a fresh
/// daemon's close), plus those the dead manager `held` that the record lacks,
/// but only when `endpoint` is the browser they were opened in: it is the dead
/// connection's own endpoint, or the record re-associated to it. Anything that
/// cannot be confirmed closes nothing. Returns the ids of the tabs confirmed
/// closed; `Err` when any of them was not, with their ownership kept.
pub async fn close_owned_tabs_at(
    session: &str,
    endpoint: &str,
    dead_endpoint: &str,
    held: &HashSet<String>,
    known_tabs: &HashMap<String, i64>,
    notes: &mut CloseNotes,
) -> Result<Vec<String>, String> {
    let mut targets = crate::connection::read_created_targets(session, endpoint);
    if targets.is_empty() && crate::connection::has_created_targets(session) {
        return Err(format!(
            "the session's saved tab ownership does not match the browser at {endpoint}"
        ));
    }
    let same_browser = !targets.is_empty()
        || endpoint.trim_end_matches('/') == dead_endpoint.trim_end_matches('/');
    let unrecorded: Vec<String> = held.difference(&targets).cloned().collect();
    if !unrecorded.is_empty() {
        if !same_browser {
            return Err(format!(
                "{} tab(s) this session opened are not in its saved record, and the browser at \
                 {endpoint} cannot be confirmed to be the one they were opened in",
                unrecorded.len()
            ));
        }
        targets.extend(unrecorded);
    }
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let client = Arc::new(CdpClient::connect(endpoint).await?);
    close_recorded_targets(
        session,
        endpoint,
        &client,
        &mut targets,
        known_tabs,
        false,
        notes,
    )
    .await
}

async fn close_created_targets(
    client: &Arc<CdpClient>,
    targets: &mut HashSet<String>,
    until: tokio::time::Instant,
) {
    // Each future owns its id while completed closes mutate the same set.
    #[allow(clippy::redundant_iter_cloned)]
    let mut closes: FuturesUnordered<_> = targets
        .iter()
        .cloned()
        .map(|target_id| {
            let client = Arc::clone(client);
            async move {
                let result = client
                    .send_command_typed::<_, CloseTargetResult>(
                        "Target.closeTarget",
                        &CloseTargetParams {
                            target_id: target_id.clone(),
                        },
                        None,
                    )
                    .await;
                (target_id, result)
            }
        })
        .collect();
    let _ = tokio::time::timeout_at(until, async {
        while let Some((target_id, result)) = closes.next().await {
            if target_was_closed(&result) {
                targets.remove(&target_id);
            }
        }
    })
    .await;
}

// ---------------------------------------------------------------------------
// Launch validation
// ---------------------------------------------------------------------------

/// Validates launch/connect options for incompatible combinations.
/// Returns `Ok(())` if valid, or `Err(msg)` with a user-friendly error.
pub fn validate_launch_options(
    extensions: Option<&[String]>,
    has_cdp: bool,
    profile: Option<&str>,
    storage_state: Option<&str>,
    allow_file_access: bool,
    executable_path: Option<&str>,
) -> Result<(), String> {
    let has_extensions = extensions.map(|e| !e.is_empty()).unwrap_or(false);

    if has_extensions && has_cdp {
        return Err(
            "Cannot use extensions with cdp_url (extensions require local browser launch)"
                .to_string(),
        );
    }
    if profile.is_some() && has_cdp {
        return Err(
            "Cannot use profile with cdp_url (profile requires local browser launch)".to_string(),
        );
    }
    if storage_state.is_some() && profile.is_some() {
        return Err("Cannot use storage_state with profile".to_string());
    }
    if storage_state.is_some() && has_extensions {
        return Err("Cannot use storage_state with extensions".to_string());
    }
    if allow_file_access {
        if let Some(path) = executable_path {
            let lower = path.to_lowercase();
            if lower.contains("firefox") || lower.contains("webkit") || lower.contains("safari") {
                return Err(
                    "allow_file_access is not supported with non-Chromium browsers".to_string(),
                );
            }
        }
    }
    Ok(())
}

/// Validates that Chrome-only options are not used with Lightpanda.
fn validate_lightpanda_options(options: &LaunchOptions) -> Result<(), String> {
    if options
        .extensions
        .as_ref()
        .map(|e| !e.is_empty())
        .unwrap_or(false)
    {
        return Err("Extensions are not supported with Lightpanda".to_string());
    }
    if options.profile.is_some() {
        return Err("Profiles are not supported with Lightpanda".to_string());
    }
    if options.storage_state.is_some() {
        return Err("Storage state is not supported with Lightpanda".to_string());
    }
    if options.allow_file_access {
        return Err("File access is not supported with Lightpanda".to_string());
    }
    if !options.headless {
        return Err("Headed mode is not supported with Lightpanda (headless only)".to_string());
    }
    if !options.args.is_empty() {
        return Err(
            "Custom Chrome arguments (--args) are not supported with Lightpanda".to_string(),
        );
    }
    Ok(())
}

/// Returns true for Chrome internal targets that should not be selected
/// during auto-connect (e.g. chrome://, chrome-extension://, devtools://).
///
/// Also the test for "a driven web tab can never have navigated here", used
/// when deciding whether a session that answered from an unexpected url was
/// pinned to a page it cannot leave or had simply redirected. Matching is
/// case-insensitive and tolerates surrounding space, because the url comes back
/// from the page rather than from us.
pub(crate) fn is_internal_chrome_target(url: &str) -> bool {
    const INTERNAL: &[&str] = &[
        "chrome://",
        "chrome-extension://",
        "chrome-untrusted://",
        "devtools://",
        "edge://",
    ];
    let lowered = url.trim().to_ascii_lowercase();
    INTERNAL.iter().any(|prefix| lowered.starts_with(prefix))
}

pub(crate) fn should_track_target(target: &TargetInfo) -> bool {
    (target.target_type == "page" || target.target_type == "webview")
        && (target.url.is_empty() || !is_internal_chrome_target(&target.url))
}

/// Origin + path of a URL, dropping the query string and fragment, for
/// `--reuse-tab` matching. SPA/SSO URLs carry volatile `?client_id=…&state=…`
/// and `#/route` parts, so two opens of the "same" page rarely match
/// byte-for-byte; comparing origin+path lands the reuse on the right tab.
/// Returns the input unchanged if it doesn't parse as a URL.
fn normalize_url_for_match(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => format!("{}{}", u.origin().ascii_serialization(), u.path()),
        Err(_) => url.to_string(),
    }
}

fn update_page_target_info_in_pages(pages: &mut [PageInfo], target: &TargetInfo) -> bool {
    if let Some(page) = pages.iter_mut().find(|p| p.target_id == target.target_id) {
        page.url = target.url.clone();
        page.title = sanitize_title(&target.title);
        page.target_type = target.target_type.clone();
        return true;
    }
    false
}

fn active_page_index_after_removal(
    active_page_index: usize,
    removed_index: usize,
    remaining_pages: usize,
) -> usize {
    if remaining_pages == 0 {
        return 0;
    }

    if removed_index < active_page_index {
        return active_page_index - 1;
    }

    if active_page_index >= remaining_pages {
        return remaining_pages - 1;
    }

    active_page_index
}

/// Resolve the active-target pin after a page is removed.
///
/// On the shared extension relay, removing the pinned page must leave a
/// tombstone pin instead of silently selecting a surviving tab. A surviving tab
/// is commonly the session's `about:blank` scratch page, and retargeting reads
/// there unloads the user's SPA state while returning plausible but incorrect
/// data. The tombstone makes strict relay routing fail loudly and lets the stale
/// target retry re-discover the same stable target if the removal was transient.
/// A launched browser has no foreign tabs, so it retains the historical
/// survivor fallback.
fn active_target_after_removal(
    pages: &[PageInfo],
    active_page_index: usize,
    active_target_id: Option<&str>,
    removed_target_id: &str,
    on_relay: bool,
) -> Option<String> {
    if active_target_id != Some(removed_target_id) {
        return active_target_id.map(str::to_string);
    }
    if on_relay {
        return Some(removed_target_id.to_string());
    }
    pages
        .get(active_page_index)
        .map(|page| page.target_id.clone())
}

/// Return the stored target pin for relay session recovery.
///
/// Do not use the lenient resolved active page here: after a relay target is
/// removed, that fallback can point at a surviving `about:blank` page while the
/// stored pin deliberately remains a tombstone for the original target.
fn target_id_for_reattach(active_target_id: Option<&str>) -> Result<String, String> {
    active_target_id
        .map(str::to_string)
        .ok_or_else(|| BOUND_TAB_GONE.to_string())
}

/// Resolve the session's active page index: prefer the pinned `active_target_id`
/// (stable across tab reorder / passive discovery / removal), falling back to the
/// raw `active_page_index` only when nothing is pinned or the pin is gone. Keeping
/// commands anchored to the pinned target is what stops `eval`/`get url`/`snapshot`
/// from drifting onto a foreign tab between commands (issue #14).
fn resolve_active_index(
    pages: &[PageInfo],
    active_target_id: Option<&str>,
    active_page_index: usize,
) -> usize {
    if let Some(tid) = active_target_id {
        if let Some(i) = pages.iter().position(|p| p.target_id == tid) {
            return i;
        }
    }
    active_page_index
}

/// Message when a relay session's pinned tab can no longer be resolved.
const BOUND_TAB_GONE: &str =
    "the tab this session was driving can no longer be resolved (it was closed, or a flaky \
     relay snapshot dropped it). Refusing to silently retarget — that could read/click the \
     wrong tab. Run `tab list`; select it only if ownership is `created` or `adopted`, \
     otherwise use `tab adopt <url|targetId>` without navigating. If it is absent, re-open \
     the target URL with `open <url>`.";

/// Message when a relay session has no tab of its own to route a command to.
const NO_OWNED_TAB: &str =
    "this session owns no resolvable tab in its group. Refusing to run on a tab this session \
     didn't open — on the shared browser that could read/click the user's or another agent's \
     tab. `open <url>` creates your own tab; `tab adopt <url>` explicitly takes an existing one \
     without navigating it.";

/// Strict session-index resolution for routing READ/CLICK commands.
///
/// On a guarded external browser the lenient [`resolve_active_index`] falls
/// back to `active_page_index` when the pinned target isn't found — and after
/// foreign-tab churn that index can point at an unrelated tab, so an
/// `eval`/`snapshot`/`click` would land on it (issue #52, a safety risk).
///
/// The relay keeps a STABLE `target_id` across navigations (verified live), so a
/// present pin resolves on every normal command — a pin that genuinely can't be
/// found means the bound tab is gone, which we surface as a loud error instead of
/// drifting. A browser we launched has no foreign tabs and stays lenient.
fn strict_session_index(
    pages: &[PageInfo],
    active_target_id: Option<&str>,
    active_page_index: usize,
    ownership_guarded: bool,
    drivable_targets: &HashSet<String>,
) -> Result<usize, String> {
    if ownership_guarded {
        // Prefer the pin — it must resolve to a tab this session may drive.
        if let Some(tid) = active_target_id {
            return pages
                .iter()
                .position(|p| p.target_id == tid && drivable_targets.contains(&p.target_id))
                .ok_or_else(|| BOUND_TAB_GONE.to_string());
        }
        // No pin: resolve only to a tab this session may drive. The lenient fallback
        // would return `active_page_index`, which after foreign-tab churn can
        // point at the user's / another agent's tab — and a read/click would land
        // on it (issue #52). Each agent is scoped to its own group; using a tab
        // outside it requires an explicit `adopt`, so refuse to drift here.
        let i = resolve_active_index(pages, None, active_page_index);
        if pages
            .get(i)
            .is_some_and(|p| drivable_targets.contains(&p.target_id))
        {
            return Ok(i);
        }
        return Err(NO_OWNED_TAB.to_string());
    }
    Ok(resolve_active_index(
        pages,
        active_target_id,
        active_page_index,
    ))
}

/// Whether `url` is named by an `adopt` spec: a case-insensitive substring.
/// An empty spec names nothing.
fn url_matches_adopt_spec(url: &str, spec: &str) -> bool {
    let spec = spec.trim();
    !spec.is_empty() && url.to_lowercase().contains(&spec.to_lowercase())
}

/// Set once a `chrome-use adopt <spec>` directive has been carried out.
///
/// The directive arrives as `AGENT_BROWSER_ADOPT` in the daemon's environment,
/// which lives as long as the daemon does. Every later reconnect (relay
/// restart, dead-connection relaunch) re-ran discovery and re-adopted by that
/// spec — and once the adopted page had navigated on (a login redirect), each
/// reconnect failed with `adopt: no open tab matching …`, so the session stayed
/// broken after the page itself had recovered (#357). It applies to the first
/// connect that succeeds, and never again.
static ADOPT_DIRECTIVE_DONE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn pending_adopt_directive() -> Option<String> {
    if ADOPT_DIRECTIVE_DONE.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    std::env::var("AGENT_BROWSER_ADOPT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Set when `chrome-use adopt <spec>` found no tab (#507): the spec that
/// failed. While set the session has NO current tab. Connecting then
/// attaches, chooses, probes and opens nothing, and the daemon refuses every
/// command that acts on "the current tab" until one is opened (`tab new`) or
/// named (`adopt`, `tab <id>`, `--tab <handle> --force`). It is kept in a
/// per-session file too, so a daemon that restarts in between still refuses.
static NO_CURRENT_TAB: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// What the adopt failure, and every refusal after it, says the session can
/// do next.
pub const NO_CURRENT_TAB_NEXT: &str = "Nothing was adopted, and this session has no current \
     tab: commands that act on a page are refused until `chrome-use tab new <url>` opens a tab \
     of its own, or `chrome-use adopt <url>` names a tab that is open. It never falls back to a \
     focused or other open tab. `chrome-use tab list --all` lists every tab; a tab of the \
     user's is acted on only by its exact handle with `--tab <handle> --force`, and only when \
     the user asked for that tab.";

/// The session whose adoption record this daemon keeps: the daemon's own.
fn adoption_session() -> Option<String> {
    #[cfg(test)]
    if let Some(session) = TEST_ADOPTION_SESSION.with_borrow(Clone::clone) {
        return Some(session);
    }
    DAEMON_SESSION.get().cloned()
}

#[cfg(test)]
thread_local! {
    static TEST_ADOPTION_SESSION: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Name the session whose adoption record this test's daemons read and write.
#[cfg(test)]
pub(crate) fn adoption_session_for_test(session: Option<&str>) {
    TEST_ADOPTION_SESSION.set(session.map(str::to_string));
}

tokio::task_local! {
    /// Set around a connect made only to close a tab the command names: a
    /// session with no tab of its own then opens none (#1040).
    static WITHOUT_FIRST_TAB: ();
}

/// Run `connect` without opening a first tab for a session that has none.
pub(crate) async fn without_first_tab<F: Future>(connect: F) -> F::Output {
    WITHOUT_FIRST_TAB.scope((), connect).await
}

/// Whether this connect must not open a first tab.
pub(crate) fn opens_no_first_tab() -> bool {
    WITHOUT_FIRST_TAB.try_with(|_| ()).is_ok()
}

fn no_current_tab_path() -> Option<std::path::PathBuf> {
    let session = DAEMON_SESSION.get()?;
    Some(crate::connection::get_socket_dir().join(format!("{session}.no-current-tab")))
}

/// The adopt spec that left this session with no current tab, if any.
pub fn no_current_tab() -> Option<String> {
    NO_CURRENT_TAB.lock().ok().and_then(|g| g.clone())
}

fn set_no_current_tab(spec: &str) {
    if let Ok(mut g) = NO_CURRENT_TAB.lock() {
        *g = Some(spec.to_string());
    }
    if let Some(path) = no_current_tab_path() {
        let _ = std::fs::write(path, spec);
    }
}

/// A tab was opened or named: the session has a current tab again.
pub fn clear_no_current_tab() {
    if let Ok(mut g) = NO_CURRENT_TAB.lock() {
        *g = None;
    }
    if let Some(path) = no_current_tab_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// At daemon start: take over a no-current-tab state an earlier daemon of
/// this session left, unless this daemon was started for a new `adopt`.
pub fn load_no_current_tab() {
    if pending_adopt_directive().is_some() {
        return;
    }
    let Some(spec) = no_current_tab_path().and_then(|p| std::fs::read_to_string(p).ok()) else {
        return;
    };
    if let Ok(mut g) = NO_CURRENT_TAB.lock() {
        *g = Some(spec.trim().to_string());
    }
}

/// Whether `error` is an `adopt` directive that found no tab (#507). Final:
/// retrying the connect cannot make the tab appear, and must not connect
/// without it.
pub fn is_failed_adopt(error: &str) -> bool {
    error.contains(NO_CURRENT_TAB_NEXT)
}

/// Strip zero-width / invisible / bidi-format Unicode from a page title before
/// we store it. Some sites prepend runs of ZWJ / word-joiner / invisible-times /
/// BOM to `document.title` (badging, watermarking, anti-scrape); left in, they
/// pollute `tab list`, break text matching, and wreck column alignment (#33).
/// The tab group of a `tabs.get` result, if the tab is in one.
fn live_group(tab: &Result<Value, String>) -> Option<i64> {
    tab.as_ref()
        .ok()?
        .get("groupId")
        .and_then(Value::as_i64)
        .filter(|g| *g >= 0)
}

fn sanitize_title(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !matches!(c as u32,
                0x00AD            // soft hyphen
                | 0x200B..=0x200F // ZWSP, ZWNJ, ZWJ, LRM, RLM
                | 0x2028 | 0x2029 // line / paragraph separators
                | 0x202A..=0x202E // bidi embedding/override
                | 0x2060..=0x2064 // word joiner, invisible operators
                | 0x2066..=0x2069 // bidi isolates
                | 0x180E          // Mongolian vowel separator
                | 0xFEFF          // BOM / ZW no-break space
            )
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Best-effort MIME type from a filename extension, for the relay file-upload
/// fallback (the page-constructed `File` needs a sensible `type`). Covers the
/// common upload kinds; anything unknown falls back to a generic binary type.
fn mime_for_path(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Read until `buf` is full or the reader ends; returns the bytes read. Every
/// streamed upload chunk but the last is then exactly `buf.len()`.
fn read_full(reader: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Target ids to prune after a `Target.getTargets` resync: tracked pages whose
/// target is no longer in the live set — EXCEPT the explicitly-pinned active
/// target, which is protected. The relay against a busy real Chrome occasionally
/// returns a different window's tabs for a single `getTargets` call ("tab list
/// hops windows", issue #31); pruning on that transient snapshot would drop the
/// agent's adopted tab and drift subsequent eval/click onto a foreign tab. A
/// genuine close still arrives as `Target.targetDestroyed` (handled in the event
/// drain), which removes the pin properly — so protecting it here only guards
/// against flaky snapshots, not real closures.
fn prunable_target_ids(
    pages: &[PageInfo],
    live_ids: &HashSet<String>,
    pinned: Option<&str>,
) -> Vec<String> {
    pages
        .iter()
        .map(|p| p.target_id.clone())
        .filter(|tid| !live_ids.contains(tid) && pinned != Some(tid.as_str()))
        .collect()
}

/// Consecutive missing `getTargets` snapshots before an owned relay tab is
/// pruned. >1 so a single churning/partial snapshot (other agents opening/closing
/// tabs) or a brief cross-process-nav gap can't drop the tab the agent is driving.
const RELAY_PRUNE_MISSES: u32 = 3;
const RELAY_PRUNE_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Debounced prune for the relay: target ids to drop, mutating per-target miss
/// counters. A tab in `live_ids` resets to 0; an absent (non-pinned) tab
/// increments and is pruned only after `RELAY_PRUNE_MISSES` and three seconds
/// of continuous absence. Pinning a target resets its absence. Counters for
/// no-longer-tracked targets are forgotten. Pure, so the multi-agent churn
/// tolerance is unit-testable without a live browser.
fn debounced_prune_ids(
    pages: &[PageInfo],
    live_ids: &HashSet<String>,
    pinned: Option<&str>,
    misses: &mut HashMap<String, (u32, std::time::Instant)>,
    now: std::time::Instant,
) -> Vec<String> {
    let tracked: HashSet<&str> = pages.iter().map(|p| p.target_id.as_str()).collect();
    misses.retain(|tid, _| tracked.contains(tid.as_str()));
    let mut prune = Vec::new();
    for p in pages {
        let tid = p.target_id.as_str();
        if live_ids.contains(tid) || pinned == Some(tid) {
            misses.remove(tid);
            continue;
        }
        let (count, since) = misses.entry(p.target_id.clone()).or_insert((0, now));
        *count = count.saturating_add(1);
        if *count >= RELAY_PRUNE_MISSES && now.duration_since(*since) >= RELAY_PRUNE_GRACE {
            prune.push(p.target_id.clone());
        }
    }
    prune
}

/// Whether the resolved active page is a tab this session may drive. Pure core
/// of [`BrowserManager::active_is_drivable`] so the relay no-hijack rule is
/// unit-testable without a live browser.
fn active_index_is_drivable(
    pages: &[PageInfo],
    active_target_id: Option<&str>,
    active_page_index: usize,
    drivable_targets: &HashSet<String>,
) -> bool {
    pages
        .get(resolve_active_index(
            pages,
            active_target_id,
            active_page_index,
        ))
        .map(|p| drivable_targets.contains(&p.target_id))
        .unwrap_or(false)
}

/// External Chrome tabs stay user-owned unless this session created them.
/// Adoption grants drive access only; it never grants deletion rights.
fn tab_close_is_allowed(
    browser_is_external: bool,
    target_id: &str,
    created_targets: &HashSet<String>,
) -> bool {
    !browser_is_external || created_targets.contains(target_id)
}

/// External Chrome may switch only to tabs this session created or adopted.
fn tab_switch_is_allowed(
    browser_is_external: bool,
    target_id: &str,
    owned_targets: &HashSet<String>,
) -> bool {
    !browser_is_external || owned_targets.contains(target_id)
}

/// Refusal text for driving a tab this session neither created nor adopted.
///
/// The recovery hint must name the *targetId*, not the `t<N>` ref: `tab adopt`
/// matches a spec against targetIds and URL substrings only (see
/// `adopt_existing_target`), so `tab adopt t1` would just fail with "no open tab
/// matching `t1`" and send the agent in circles.
fn refuse_unowned_tab_message(tab_id: u32, target_id: &str, owner: &TabOwner) -> String {
    format!(
        "Refusing to select tab {} because this session did not create or adopt it; it \
         belongs to {} (run `chrome-use tab adopt {}` to drive it). To act on it in place, \
         without bringing it forward, pass `--tab {} --force`, and only when the user asked \
         you to act on that tab",
        format_tab_id(tab_id),
        owner.label(),
        target_id,
        target_id
    )
}

/// Refusal text for closing a tab this session did not create. Names whose
/// it is and what to do instead: leave the tab open, and end the session with
/// `close`, which never closes it; `--force` only on the user's request.
fn refuse_unowned_tab_close_message(tab_id: u32, adopted: bool, owner: &TabOwner) -> String {
    let whose = if adopted {
        format!(
            "it was adopted, not created, so it stays open for its owner, {}",
            owner.label()
        )
    } else {
        format!(
            "it is not one of this session's tabs; it belongs to {}",
            owner.label()
        )
    };
    format!(
        "Refusing to close tab {} because this session did not create it ({whose}). Leave it \
         open; run `chrome-use close` to end the session (it closes only the tabs this session \
         created), or `chrome-use tab list` to see which tabs are `created`. Only when the \
         user asked you to close that tab: `chrome-use tab close {} --force`",
        format_tab_id(tab_id),
        format_tab_id(tab_id)
    )
}

/// Reports ownership only for external browsers, where deletion rights differ.
fn tab_ownership(
    browser_is_external: bool,
    target_id: &str,
    created_targets: &HashSet<String>,
    adopted_targets: &HashSet<String>,
) -> Option<&'static str> {
    if !browser_is_external {
        None
    } else if created_targets.contains(target_id) {
        Some("created")
    } else if adopted_targets.contains(target_id) {
        Some("adopted")
    } else {
        Some("foreign")
    }
}

/// Adopts relay-scoped targets that appeared after this daemon connected (a
/// pop-up or tab opened from the session's own work).
///
/// A scoped target is not ours just because the relay lists it in our group:
/// the group title is shared by every session of the project and sticks to a
/// tab after any attach, so it can hold the user's own tab. Tabs that were
/// already in the group when the daemon connected and that no record says this
/// session created (`foreign_at_connect`) stay foreign until an explicit
/// `adopt`. A fresh session that inherited such a group once ran `eval` on
/// an unrelated tab the user had open.
fn register_scoped_target_ownership(
    target_ids: &[String],
    created_targets: &HashSet<String>,
    adopted_targets: &mut HashSet<String>,
    foreign_at_connect: &HashSet<String>,
) {
    adopted_targets.extend(
        target_ids
            .iter()
            .filter(|target_id| !created_targets.contains(*target_id))
            .filter(|target_id| !foreign_at_connect.contains(*target_id))
            .filter(|target_id| !is_disowned(target_id))
            .cloned(),
    );
}

/// The relay-scoped targets a connecting daemon has no claim on: not in its
/// creation record and not adopted by this daemon earlier. They are listed,
/// never driven, until an explicit `adopt`.
fn unclaimed_scoped_targets(
    target_ids: &[String],
    created_targets: &HashSet<String>,
    adopted_targets: &HashSet<String>,
) -> HashSet<String> {
    target_ids
        .iter()
        .filter(|id| !created_targets.contains(*id) && !adopted_targets.contains(*id))
        .cloned()
        .collect()
}

/// Chrome's own error page (a navigation it could not complete).
fn is_chrome_error_url(url: &str) -> bool {
    url.trim_start()
        .to_ascii_lowercase()
        .starts_with("chrome-error:")
}

/// Whether the code Chrome's error page shows names a page that never
/// loaded. `HTTP ERROR 404` (an empty error response) means the server
/// answered: that page did load and is not a failed navigation. An unreadable code needs a separate status check.
fn error_page_code_is_failed_load(code: Option<&str>) -> bool {
    !code.is_some_and(|c| {
        c.trim_start()
            .to_ascii_uppercase()
            .starts_with("HTTP ERROR")
    })
}

/// The `navigation_incomplete:` error for a page that did not load. The prefix
/// gives it `code: navigation_incomplete` and exit 1.
pub(crate) fn failed_load_message(
    requested: &str,
    unreachable: Option<&str>,
    code: Option<&str>,
) -> String {
    let why = match code {
        Some(code) => format!("Chrome shows its error page: {code}"),
        None => {
            return format!(
                "navigation_incomplete: Chrome shows its error page for {requested}, but the \
                 code was not readable. The HTTP outcome is unknown. Inspect the tab before retrying."
            )
        }
    };
    let which = match unreachable {
        Some(u) if u != requested => format!(" (it was loading {u})"),
        _ => String::new(),
    };
    format!(
        "navigation_incomplete: Navigation to {requested} failed{which}. {why}. The requested \
         page did not load; the tab is kept on the error page. Check the URL and that the site \
         is reachable before trying again."
    )
}

/// Whether `error` is a confirmed error-page failure produced by
/// [`failed_load_message`] (as opposed to a `navigation_incomplete:` lifecycle
/// timeout whose outcome is unknown).
pub(crate) fn is_failed_load_error(error: &str) -> bool {
    error.starts_with("navigation_incomplete: Navigation to ")
        && error.contains("Chrome shows its error page")
}

/// Tabs this daemon let go of when an `adopt` found nothing (#507): tabs an
/// earlier adopt had tagged into the session's group. They are never taken
/// back as adopted by a later reconnect or resync of this daemon, even when an
/// extension too old to release them keeps them in the group.
static DISOWNED: std::sync::Mutex<Option<HashSet<String>>> = std::sync::Mutex::new(None);

fn disown(target_id: &str) {
    if let Ok(mut g) = DISOWNED.lock() {
        g.get_or_insert_with(HashSet::new)
            .insert(target_id.to_string());
    }
}

fn is_disowned(target_id: &str) -> bool {
    DISOWNED
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|d| d.contains(target_id)))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// `tab list --all`: every tab in the connected profile, by observation only
// ---------------------------------------------------------------------------

/// Rows `tab list --all` returns unless `--limit` says otherwise.
pub const ALL_TABS_DEFAULT_LIMIT: usize = 200;

/// A session daemon's answer to `tab list --all` when it has no browser and
/// no bound endpoint (a refused first `open` leaves exactly that). The CLI
/// then reads the inventory passively itself, as for a fresh session (#610).
pub const ALL_TABS_NO_BOUND_BROWSER: &str =
    "tab list --all: this session has no browser or bound profile yet";
/// The most rows `--limit` may ask for.
pub const ALL_TABS_MAX_LIMIT: usize = 1000;
/// Per-field caps, in characters. A page can set a multi-KB title and a
/// sign-in URL can carry a multi-KB token; past these the field is cut and
/// the row says so (`titleCut` / `urlCut`), so the listing stays bounded.
const ALL_TABS_TITLE_MAX_CHARS: usize = 300;
const ALL_TABS_URL_MAX_CHARS: usize = 2048;
/// How long `tab list --all` waits for one window lookup on direct CDP.
const ALL_TABS_WINDOW_LOOKUP_BUDGET: Duration = Duration::from_millis(1_500);
/// The handle `tab list --all` gives a Chrome tab seen over the relay.
pub const CHROME_TAB_HANDLE_PREFIX: &str = "chrome-tab:";
/// First ab-connect that attaches one tab by its Chrome tab id.
pub const ATTACH_BY_ID_MIN_EXTENSION_VERSION: &str = "0.5.30";
/// The first ab-connect that attaches a named about:blank tab (#1040).
const ATTACH_BLANK_MIN_EXTENSION_VERSION: &str = "0.7.5";
/// First ab-connect that can release (detach from) a tab it did not create.
pub const RELEASE_TAB_MIN_EXTENSION_VERSION: &str = "0.5.34";
/// Extension capability for `ABExt.releaseTab`.
const RELEASE_TAB_CAPABILITY: &str = "releaseTab";
/// What `tab list --all` says about every tab the session does not own.
pub const FORCE_HINT: &str = "acting on a tab this session does not own needs `--tab <handle> \
     --force` (or `tab close <handle> --force`), and only when the user asked for that tab";

/// The Chrome tab id in a `chrome-tab:<id>` handle.
pub fn parse_chrome_tab_handle(spec: &str) -> Option<i64> {
    spec.trim()
        .strip_prefix(CHROME_TAB_HANDLE_PREFIX)?
        .parse::<i64>()
        .ok()
        .filter(|id| *id >= 0)
}

pub fn chrome_tab_handle(chrome_tab_id: i64) -> String {
    format!("{CHROME_TAB_HANDLE_PREFIX}{chrome_tab_id}")
}

/// The first `max` characters of `text`, and whether anything was cut.
fn clip_chars(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((end, _)) => (text[..end].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// Whose a tab is, as far as this session can tell. Only for telling the
/// agent and the user; it never grants or refuses anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabOwner {
    /// This session created or adopted it.
    This,
    /// Another chrome-use session: named when its ownership record names the
    /// tab, with whether its daemon answers right now.
    Session {
        name: Option<String>,
        live: Option<bool>,
    },
    /// Nobody's but the user's.
    User,
}

impl TabOwner {
    /// Sort rank: this session, then other sessions, then the user.
    fn rank(&self) -> u8 {
        match self {
            TabOwner::This => 0,
            TabOwner::Session { .. } => 1,
            TabOwner::User => 2,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::This => "self",
            Self::Session { .. } => "session",
            Self::User => "user",
        }
    }

    /// `{kind: "self"|"session"|"user", session?, live?}`.
    pub fn to_json(&self) -> Value {
        let mut out = json!({ "kind": self.kind() });
        if let Self::Session { name, live } = self {
            out["session"] = json!(name);
            if let Some(live) = live {
                out["live"] = json!(live);
            }
        }
        out
    }

    /// The owner in words: `this session`, `session <name> (live)`, `user`.
    pub fn label(&self) -> String {
        match self {
            TabOwner::This => "this session".to_string(),
            TabOwner::Session { name, live } => {
                let who = match name {
                    Some(name) => format!("session {name}"),
                    None => "another chrome-use session".to_string(),
                };
                match live {
                    Some(true) => format!("{who} (live)"),
                    Some(false) => format!("{who} (not running)"),
                    None => who,
                }
            }
            TabOwner::User => "the user".to_string(),
        }
    }
}

/// The local filters `tab list --all` accepts. Every set filter must match a
/// row (AND); values within one filter match any of them. Filtering happens
/// on the title and url exactly as the browser reports them, before display
/// clipping and before `--limit`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TabListFilter {
    match_terms: Vec<String>,
    hosts: Vec<String>,
    owners: Vec<String>,
}

impl TabListFilter {
    /// Fields an unfiltered listing can carry, including stamp_command_flags
    /// and the transport's private metadata. Scripts use the same boundary
    /// before deciding whether a legacy daemon can safely run a step.
    pub(crate) fn is_unfiltered_field(key: &str) -> bool {
        key.starts_with('_')
            || matches!(
                key,
                "id" | "action"
                    | "all"
                    | "full"
                    | "limit"
                    | "timeout_ms"
                    | "allowFocusRecovery"
                    | "ifPresent"
                    | "observe"
                    | "settleMs"
                    | "withScreenshot"
                    | "newTab"
                    | "tab"
                    | "tabId"
                    | "forceTab"
                    | "label"
            )
    }

    /// Parse and validate the filter fields of a `tab_list` command. Present
    /// fields must be arrays of strings; an absent field means no filter. A
    /// filter without `all: true` is refused rather than silently ignored.
    pub(crate) fn from_command(cmd: &Value) -> Result<Self, String> {
        let fields = cmd.as_object().ok_or("tab list: expected an object")?;
        let filters = ["match", "host", "owner"];
        if let Some(key) = fields
            .keys()
            .find(|key| !Self::is_unfiltered_field(key) && !filters.contains(&key.as_str()))
        {
            return Err(format!("tab list: unknown argument {key:?}"));
        }
        let all = cmd.get("all").and_then(Value::as_bool) == Some(true);
        let mut filter = Self::default();
        for key in filters {
            let Some(field) = cmd.get(key) else { continue };
            let items = field
                .as_array()
                .filter(|items| !items.is_empty())
                .ok_or_else(|| {
                    format!("tab list --all: --{key} needs a non-empty array of strings")
                })?;
            for item in items {
                let value = item
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && !s.starts_with('-'))
                    .ok_or_else(|| format!("tab list --all: --{key} needs a value"))?;
                match key {
                    "match" => filter.match_terms.push(fold_tab_text(value)),
                    "host" => filter.hosts.push(normalize_host_filter(value)?),
                    _ => match value {
                        "self" | "session" | "user" => filter.owners.push(value.to_string()),
                        _ => {
                            return Err(
                                "tab list --all: --owner must be self, session or user".into()
                            )
                        }
                    },
                }
            }
        }
        if !filter.is_empty() && !all {
            return Err(
                "tab list --all: --match, --host and --owner apply only with --all".to_string(),
            );
        }
        Ok(filter)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.match_terms.is_empty() && self.hosts.is_empty() && self.owners.is_empty()
    }

    /// Whether a row's original title and url pass the text and host filters.
    pub(crate) fn matches_text(&self, title: &str, url: &str) -> bool {
        if !self.match_terms.is_empty() {
            let title = fold_tab_text(title);
            let url = fold_tab_text(url);
            if !self
                .match_terms
                .iter()
                .any(|term| title.contains(term) || url.contains(term))
            {
                return false;
            }
        }
        if self.hosts.is_empty() {
            return true;
        }
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        // An IP address has no subdomains, and the pattern matcher would read
        // the colons of an IPv6 address as a port.
        self.hosts.iter().any(|pattern| {
            host == *pattern
                || !pattern.starts_with('[') && super::site_policy::host_matches(pattern, &host)
        })
    }

    fn matches_owner(&self, owner: &TabOwner) -> bool {
        self.owners.is_empty() || self.owners.iter().any(|kind| kind == owner.kind())
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut out = serde_json::Map::new();
        if !self.match_terms.is_empty() {
            out.insert("match".to_string(), json!(self.match_terms));
        }
        if !self.hosts.is_empty() {
            out.insert("host".to_string(), json!(self.hosts));
        }
        if !self.owners.is_empty() {
            out.insert("owner".to_string(), json!(self.owners));
        }
        Value::Object(out)
    }
}

/// Substring matching needs the same mapping at every position. Lowercasing
/// whole strings would turn Σ into ς at the end of ΟΣ but σ on its own.
fn fold_tab_text(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ς' { 'σ' } else { c })
        .collect()
}

/// Validate one `--host` value as a single hostname, not a URL or wildcard.
fn normalize_host_filter(value: &str) -> Result<String, String> {
    let invalid = || {
        format!(
            "tab list --all: --host expects one hostname or IP address (no scheme, port, path or wildcard), got {value:?}"
        )
    };
    // Host::parse accepts percent-encoded input. A literal hostname never
    // needs it, and decoding it could turn an input into a wildcard.
    if value.contains('%') || value.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    // An IPv6 address is accepted with or without the brackets a URL needs.
    if let Ok(ip) = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(value)
        .parse::<std::net::Ipv6Addr>()
    {
        return Ok(url::Host::<String>::Ipv6(ip).to_string());
    }
    let host = url::Host::parse(value).map_err(|_| invalid())?.to_string();
    // Underscores are not valid in DNS hostnames, but browsers open such
    // hosts and internal names use them.
    if host.len() > 253
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
    {
        return Err(invalid());
    }
    Ok(host)
}

/// The owner of a tab this session does not hold: a session whose record
/// names it, else an agent tab (the extension created it, or it sits in an
/// agent tab group) of a session not known by name, else the user.
pub(crate) fn foreign_owner(
    agent_tab: bool,
    other_session: Option<&str>,
    live: impl Fn(&str) -> bool,
) -> TabOwner {
    match (other_session, agent_tab) {
        (Some(name), _) => TabOwner::Session {
            name: Some(name.to_string()),
            live: Some(live(name)),
        },
        (None, true) => TabOwner::Session {
            name: None,
            live: None,
        },
        (None, false) => TabOwner::User,
    }
}

/// Whether a chrome-use session's daemon answers on its socket now.
pub(crate) fn session_is_live(session: &str) -> bool {
    crate::connection::daemon_ready(session)
}

/// What this session holds of one tab, for `tab list --all`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HeldTab {
    /// Only a live page has a session-local tab reference.
    pub tab_ref: Option<String>,
    pub target_id: String,
    /// `created`, `adopted` or `foreign` (seen by the session, not owned).
    pub ownership: &'static str,
    /// Taken with `--force` (a tab the session did not own).
    pub forced: bool,
}

/// Fill a `tab list --all` row's title, url and owner. The url is kept as
/// Chrome reports it, only cut past [`ALL_TABS_URL_MAX_CHARS`]: it may carry
/// tokens, which is why this lists titles and urls and never page content.
pub(crate) fn finish_all_tabs_row(
    row: &mut Value,
    title: &str,
    url: &str,
    held: Option<&HeldTab>,
    foreign: TabOwner,
) {
    let (title, title_cut) = clip_chars(title, ALL_TABS_TITLE_MAX_CHARS);
    let (url, url_cut) = clip_chars(url, ALL_TABS_URL_MAX_CHARS);
    row["title"] = json!(title);
    row["url"] = json!(url);
    if title_cut {
        row["titleCut"] = json!(true);
    }
    if url_cut {
        row["urlCut"] = json!(true);
    }
    let owner = all_tabs_row_owner(held, foreign);
    if let Some(held) = held {
        if let Some(tab_ref) = &held.tab_ref {
            row["tabId"] = json!(tab_ref);
        }
        row["ownership"] = json!(held.ownership);
        if held.ownership != "foreign" && held.forced {
            row["forced"] = json!(true);
        }
    } else {
        row["ownership"] = json!(if owner == TabOwner::This {
            "created"
        } else {
            "foreign"
        });
    }
    if owner != TabOwner::This {
        let handle = row
            .get("handle")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        row["needsForce"] = json!(true);
        row["actOn"] = json!(format!("--tab {handle} --force"));
    }
    row["ownerLabel"] = json!(owner.label());
    row["owner"] = owner.to_json();
}

/// The owner a `tab list --all` row ends up with: a tab this session holds as
/// created or adopted is its own, whatever another session's records say.
fn all_tabs_row_owner(held: Option<&HeldTab>, foreign: TabOwner) -> TabOwner {
    match held {
        Some(held) if held.ownership != "foreign" => TabOwner::This,
        _ => foreign,
    }
}

/// The title and url of a relay `chrome.tabs.Tab`, with the same empty-url
/// fallback the row uses. Kept in one place so filtering sees the exact values
/// that are displayed (before display clipping).
fn chrome_tab_title_url(tab: &Value) -> (&str, &str) {
    let url = tab
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .or_else(|| tab.get("pendingUrl").and_then(Value::as_str))
        .unwrap_or("");
    let title = tab.get("title").and_then(Value::as_str).unwrap_or("");
    (title, url)
}

/// One relay `chrome.tabs.Tab` as a `tab list --all` row. `None` for a record
/// without a tab id (nothing could be done with it, and Chrome always sets
/// one on a real tab).
pub(crate) fn relay_all_tabs_row(
    tab: &Value,
    held: Option<&HeldTab>,
    attached_target: Option<&str>,
    foreign: TabOwner,
) -> Option<Value> {
    let chrome_tab_id = tab.get("id").and_then(Value::as_i64)?;
    let mut row = json!({
        "handle": chrome_tab_handle(chrome_tab_id),
        "chromeTabId": chrome_tab_id,
        "windowId": tab.get("windowId").cloned().unwrap_or(Value::Null),
        "index": tab.get("index").cloned().unwrap_or(Value::Null),
        "active": tab.get("active").and_then(Value::as_bool).unwrap_or(false),
    });
    for key in ["incognito", "pinned", "discarded", "audible"] {
        if let Some(v) = tab.get(key).and_then(Value::as_bool) {
            row[key] = json!(v);
        }
    }
    if let Some(group) = tab
        .get("groupId")
        .and_then(Value::as_i64)
        .filter(|g| *g >= 0)
    {
        row["groupId"] = json!(group);
    }
    if let Some(target) = held.map(|h| h.target_id.as_str()).or(attached_target) {
        row["targetId"] = json!(target);
    }
    let (title, url) = chrome_tab_title_url(tab);
    finish_all_tabs_row(&mut row, title, url, held, foreign);
    Some(row)
}

/// Order rows: this session's tabs, then other sessions' grouped by session
/// name (unnamed last), then the user's; within each, by window, then tab
/// index (Chrome's own order where there is no index). Stable.
pub(crate) fn sort_all_tabs_rows(rows: &mut [Value]) {
    fn key(row: &Value) -> (u8, u8, String, i64, i64) {
        let kind = row.pointer("/owner/kind").and_then(Value::as_str);
        let rank = match kind {
            Some("self") => TabOwner::This.rank(),
            Some("session") => 1,
            _ => TabOwner::User.rank(),
        };
        let session = row.pointer("/owner/session").and_then(Value::as_str);
        (
            rank,
            u8::from(rank == 1 && session.is_none()),
            session.unwrap_or_default().to_string(),
            row.get("windowId")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX),
            row.get("index").and_then(Value::as_i64).unwrap_or(i64::MAX),
        )
    }
    rows.sort_by_key(key);
}

/// Cap the sorted inventory. Direct CDP counts additional matches beyond
/// its window lookup budget in `overflow` without constructing their rows.
fn bound_all_tabs(mut rows: Vec<Value>, limit: usize, source: &str, overflow: usize) -> Value {
    sort_all_tabs_rows(&mut rows);
    let total = rows.len() + overflow;
    let windows_partial = overflow > 0 || rows.iter().any(|row| row["windowId"].is_null());
    let windows: HashSet<String> = rows
        .iter()
        .filter_map(|r| r.get("windowId").filter(|w| !w.is_null()))
        .map(Value::to_string)
        .collect();
    let shown: Vec<Value> = rows.into_iter().take(limit).collect();
    let omitted = total - shown.len();
    let cut = shown
        .iter()
        .filter(|r| r.get("titleCut").is_some() || r.get("urlCut").is_some())
        .count();
    let mut out = json!({
        "all": true,
        "readOnly": true,
        "source": source,
        "total": total,
        "shown": shown.len(),
        "omitted": omitted,
        "windows": windows.len(),
        "forceHint": FORCE_HINT,
        "browserTabs": shown,
    });
    let mut notes = Vec::new();
    if windows_partial {
        out["windowsPartial"] = json!(true);
    }
    if overflow > 0 {
        notes.push(format!(
            "{omitted} tab(s) not listed: only the first {ALL_TABS_MAX_LIMIT} matches in CDP order were checked for windows and sorted, then the {limit}-row limit was applied"
        ));
    } else if omitted > 0 {
        notes.push(format!(
            "{omitted} tab(s) not listed: over the {limit}-row limit (pass --limit <n>, up to \
             {ALL_TABS_MAX_LIMIT})"
        ));
    }
    if cut > 0 {
        notes.push(format!(
            "{cut} row(s) had a title over {ALL_TABS_TITLE_MAX_CHARS} or a url over \
             {ALL_TABS_URL_MAX_CHARS} characters, cut (titleCut / urlCut)"
        ));
    }
    if !notes.is_empty() {
        out["leftOut"] = json!(notes.join("; "));
    }
    out
}

/// Whose a relay Chrome tab is when this session does not hold it: the
/// session whose ownership record names its target, else the session whose
/// tab group it sits in (named by the group, liveness unknown), else an agent
/// tab the extension created for a session not known by name, else the user.
pub(crate) fn classify_relay_owner(
    agent_tab: bool,
    recorded_session: Option<&str>,
    group_name: Option<&str>,
    live: impl Fn(&str) -> bool,
) -> TabOwner {
    if let Some(name) = recorded_session {
        return TabOwner::Session {
            name: Some(name.to_string()),
            live: Some(live(name)),
        };
    }
    if let Some(group) = group_name {
        return TabOwner::Session {
            name: Some(group.to_string()),
            live: None,
        };
    }
    foreign_owner(agent_tab, None, live)
}

/// The facts `ABExt.state` gives about who holds which tab.
#[derive(Debug, Default)]
pub(crate) struct RelayHoldings {
    /// Tabs the extension created for some session.
    pub agent_tabs: HashSet<i64>,
    /// Agent tab groups: group id -> name (the session's display name).
    pub groups: HashMap<i64, String>,
    /// Chrome tab id -> target id of every tab the relay holds attached.
    pub attached: HashMap<i64, String>,
}

impl RelayHoldings {
    pub(crate) fn from_state(state: Option<&Value>) -> Self {
        let Some(state) = state else {
            return Self::default();
        };
        let agent_tabs = state
            .get("ownedTabs")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let groups = state
            .get("groups")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|g| {
                        Some((g.get("id")?.as_i64()?, g.get("name")?.as_str()?.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let attached = state
            .get("attachedTargets")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| {
                        Some((
                            r.get("tabId")?.as_i64()?,
                            r.get("targetId")?.as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        RelayHoldings {
            agent_tabs,
            groups,
            attached,
        }
    }

    /// The owner of Chrome tab `chrome_tab_id` (in tab group `group_id`).
    pub(crate) fn owner_of(
        &self,
        chrome_tab_id: i64,
        group_id: Option<i64>,
        records: &HashMap<String, String>,
        live: impl Fn(&str) -> bool,
    ) -> TabOwner {
        let recorded = self
            .attached
            .get(&chrome_tab_id)
            .and_then(|target| records.get(target))
            .map(String::as_str);
        let group = group_id
            .and_then(|g| self.groups.get(&g))
            .map(String::as_str);
        classify_relay_owner(
            self.agent_tabs.contains(&chrome_tab_id),
            recorded,
            group,
            live,
        )
    }
}

/// What a `--force` took, kept for the result and for `close`.
#[derive(Debug, Clone)]
pub(crate) struct ForcedRecord {
    pub handle: String,
    pub title: String,
    pub url: String,
    pub owner: TabOwner,
}

/// The warning a forced action carries when the tab is another session's.
pub(crate) fn forced_owner_warning(owner: &TabOwner) -> Option<String> {
    match owner {
        TabOwner::Session { live, .. } => Some(format!(
            "this tab belongs to {}{}; acting on it can interfere with that session's work",
            owner.label(),
            if *live == Some(true) {
                ", which is running now and may be driving it"
            } else {
                ""
            }
        )),
        _ => None,
    }
}

/// The `forcedTab` object a forced action reports.
pub(crate) fn forced_tab_json(tab_ref: &str, target_id: &str, record: &ForcedRecord) -> Value {
    json!({
        "tabId": tab_ref,
        "handle": record.handle,
        "targetId": target_id,
        "title": record.title,
        "url": record.url,
        "owner": record.owner.to_json(),
        "ownerLabel": record.owner.label(),
        "activated": false,
    })
}

/// A successful CDP round trip is not enough: the extension reports a missing
/// or unclosable tab as `{ success: false }`.
fn target_was_closed(result: &Result<CloseTargetResult, String>) -> bool {
    result.as_ref().is_ok_and(|result| result.success)
}

/// Whether a CDP error means the bound relay target is gone — the tab was
/// closed, navigated across processes (renderer swap), or lost after an
/// extension/service-worker restart, and the relay could not re-attach. The
/// ab-connect relay surfaces these as `stale sessionId … its tab is gone`,
/// `unknown sessionId …`, or `no attached tab …`. `navigate` keys its
/// auto-reattach recovery off this (issue #35) so a dead session rebinds to a
/// fresh tab instead of erroring on every command until the user runs `tab new`.
pub(crate) fn is_stale_target_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    if is_debugger_url_denied(error) || is_debugger_access_denied(error) {
        return false;
    }
    if lower.contains("action_outcome_unknown:") {
        return false;
    }
    lower.contains("its tab is gone")
        || lower.contains("stale sessionid")
        || lower.contains("unknown sessionid")
        || lower.contains("no attached tab")
        || lower.contains("can no longer be resolved")
}

/// The relay or Chrome no longer knows the tab a command named: inspectTab's
/// "Chrome tab N no longer exists" or Chrome's "No such target" from
/// `Target.attachToTarget`. Takes the lowercased error.
fn is_missing_tab_error(lower: &str) -> bool {
    // A diagnosed relay timeout quotes the probe's answer; it keeps its own
    // diagnosis.
    if lower.contains("still lists the target") || lower.contains("relay timeout") {
        return false;
    }
    (lower.contains("inspecttab: chrome tab") && lower.contains("no longer exists"))
        || (lower.contains("target.attachtotarget") && lower.contains("no such target"))
}

/// Whether the relay says Chrome replaced the session's tab and recorded the
/// replacement only after the relay's recovery looked for it. The replacement
/// is open and was never tried, so the command can be sent again.
fn replaced_after_recovery_looked(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("stale sessionid") && lower.contains("recorded the replacement after")
}

/// What `to_ai_friendly_error` says for such an error. `classify_error` gives
/// an error that starts with it `stale_target` with `retryable: true`; the same
/// words elsewhere in an error, such as in a selector, do not count.
pub(crate) const REPLACED_AFTER_LOOKUP: &str =
    "Chrome replaced the tab this command was driving, and the replacement is still open; the \
     relay learned of it only after this command looked for the tab, so nothing was sent to it. \
     Run the command again.";

/// The relay's reason when the session's tab is still open but could not be
/// re-attached (#847), e.g. `it shows a chrome: page,
/// which extensions may not debug`. `None` for every other error, including a
/// tab that is really gone.
fn still_open_unattachable_reason(error: &str) -> Option<&str> {
    const MARK: &str = "is still open, but the debugger could not re-attach to it (";
    if !error.to_ascii_lowercase().contains("stale sessionid") {
        return None;
    }
    let rest = &error[error.find(MARK)? + MARK.len()..];
    rest.find(')').map(|end| &rest[..end])
}

/// Keep URL refusals separate from extension menu recovery. The quoted
/// address may contain words such as "timeout" or "stale session".
pub(crate) fn is_debugger_url_denied(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("debugger_url_denied:")
        || (lower.contains("cannot access contents of url ")
            && lower.contains("extension manifest must request permission to access this host"))
}

/// A Chrome access decision is not a lost tab and cannot be fixed by reattachment.
pub(crate) fn is_debugger_access_denied(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    // An unfinished `open` quotes its URL and wait error, which can carry
    // these words; it is not a denial, and the #373 recovery (hiding the tab)
    // must not run for it (#502).
    if lower.contains(NAVIGATION_INCOMPLETE_PREFIX) {
        return false;
    }
    lower.contains("debugger_access_denied:")
        || (lower.contains("cannot access a chrome-extension://")
            && lower.contains("different extension"))
}

/// The recovery's error when the blocked tab shares a window with the user's
/// own tabs: hiding it there means switching the user's tab, which chrome-use
/// never does.
const USER_WINDOW_MENU: &str = "the blocked tab is in a window with the user's own tabs, and \
closing the menu from here would switch the tab in front of that window";

/// Whether a `tabs.query` result may hold a tab the user opened: any tab not
/// in `owned`, whatever its URL (a user's blank tab is still theirs), and
/// anything unreadable (no list, a tab without an id), because guessing
/// "agent-only" is how a recovery ends up switching the user's tab.
fn window_has_unowned_tab(tabs: &Value, owned: &HashSet<i64>) -> bool {
    let Some(tabs) = tabs.as_array() else {
        return true;
    };
    tabs.iter()
        .any(|tab| match tab.get("id").and_then(Value::as_i64) {
            Some(id) => !owned.contains(&id),
            None => true,
        })
}

/// The recovery's error when the menu was open again after the tab was shown.
const MENU_STILL_OPEN: &str = "the menu was still open after chrome-use hid the tab for a moment";
/// A menu recovery's error, with why taking focus out of the field (tried
/// first while Chrome is not the window in front) did not close the menu.
fn with_blur_failure(error: String, blur_failure: Option<&str>) -> String {
    match blur_failure {
        Some(why) => {
            format!("{error}. Taking focus out of the field did not close it either: {why}")
        }
        None => error,
    }
}

/// What [`BrowserManager::activate_in_agent_window`] found in the agent window.
struct AgentWindowNudge {
    window: i64,
    /// The tab that was in front there before, to put back afterwards.
    before: Option<i64>,
    /// The blank tab is the window's only tab (a window opened for it).
    only_tab: bool,
    minimized: bool,
}

/// The menu stayed open after a tab was shown in the agent window (see
/// `close_menu_from_agent_window`).
const MENU_STILL_OPEN_ELSEWHERE: &str = "the blocked tab is in the background of a window with \
the user's own tabs; chrome-use activated a blank tab in its agent window, which makes Bitwarden \
close its menu on other tabs, and the menu was still open after 2s. The vault may be locked (a \
locked Bitwarden does not do this), or the frame is another password manager's or its \
\"save login?\" bar";
/// [`MENU_STILL_OPEN`] for a tab in front, which gets a second try.
const MENU_STILL_OPEN_IN_FRONT: &str = "menu still open (tab in front)";
/// The recovery's error when the menu stayed open and Chrome is not the
/// window in front: a covered window's tabs are all hidden already, so
/// switching tabs never makes the page hidden (#449).
const MENU_COVERED_WINDOW: &str = "the menu was still open after chrome-use hid the tab for a \
    moment. Chrome is not the window in front: while another app covers it (or it is on another \
    Space), macOS reports every tab in it as hidden, so hiding the tab closes nothing. Ask the \
    user to bring that Chrome window to the front once; chrome-use then closes the menu by \
    itself on the next command. Once the user allows \
    chrome-use on all sites (right-click the chrome-use icon in Chrome's toolbar → Options → \
    Site access → \"Allow chrome-use on all sites\"), \
    chrome-use closes it without that, except for a key press, which needs the field focused";

/// Password managers whose inline autofill menu is a frame of their own
/// extension, mounted next to a focused login or card field. While that frame
/// is in a tab, Chrome refuses every debugger command on the tab (#373).
const INLINE_MENU_EXTENSIONS: &[(&str, &str)] = &[
    ("nngceckbapebfimnlniiiahkandclblb", "Bitwarden"),
    ("aeblfdkhhhdcdjpifhhbdiojplfjncoa", "1Password"),
    ("hdokiejnpimakedhajhdlcegeplioahd", "LastPass"),
    ("fdjamakpfbbddfjaooikfcpapjohcfmg", "Dashlane"),
    ("fooolghllnmhmmndgjiamiiodkpenpbb", "NordPass"),
    ("ghmbeldphafepmbegfdlkpapadhbakde", "Proton Pass"),
    ("bfogiafebfohielmmehodmfbbebbbpei", "Keeper"),
    ("pnlccmojcmeohlpggmfnbbiapkmbliob", "RoboForm"),
    ("kmcfomidfpdkfieipokbalgegidffkal", "Enpass"),
    ("pejdijmoenmkgeppbflobdenhhabjlaj", "iCloud Passwords"),
];

/// Chrome-family user-data directories on this machine.
fn chrome_user_data_dirs() -> Vec<std::path::PathBuf> {
    let mut roots = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(base) = dirs::data_dir() {
        for d in [
            "Google/Chrome",
            "Google/Chrome Beta",
            "Chromium",
            "Microsoft Edge",
            "BraveSoftware/Brave-Browser",
        ] {
            roots.push(base.join(d));
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(base) = dirs::config_dir() {
        for d in [
            "google-chrome",
            "google-chrome-beta",
            "chromium",
            "microsoft-edge",
            "BraveSoftware/Brave-Browser",
        ] {
            roots.push(base.join(d));
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(base) = dirs::data_local_dir() {
        for d in [
            "Google/Chrome/User Data",
            "Chromium/User Data",
            "Microsoft/Edge/User Data",
            "BraveSoftware/Brave-Browser/User Data",
        ] {
            roots.push(base.join(d));
        }
    }
    roots
}

/// Inline-menu password managers installed in any local Chrome profile, by
/// name. Read from the profiles' `Extensions/<id>` directories: the relay
/// cannot see another extension's frame (webNavigation omits it), so this is
/// the closest it gets to naming the culprit.
pub(crate) fn installed_inline_menu_extensions() -> Vec<&'static str> {
    let mut found: Vec<&'static str> = Vec::new();
    for root in chrome_user_data_dirs() {
        let Ok(profiles) = std::fs::read_dir(&root) else {
            continue;
        };
        for profile in profiles.flatten() {
            let ext = profile.path().join("Extensions");
            for (id, name) in INLINE_MENU_EXTENSIONS {
                if ext.join(id).is_dir() && !found.contains(name) {
                    found.push(name);
                }
            }
        }
    }
    found
}

/// Whether any local Chrome profile has an inline-menu password manager
/// installed. Read once per daemon: it gates a pre-check on every click.
pub(crate) fn inline_menu_manager_installed() -> bool {
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INSTALLED.get_or_init(|| !installed_inline_menu_extensions().is_empty())
}

/// Extension ids the relay listed in a `debugger_access_denied` error, in
/// order, as `chrome://extensions/?id=<id>` links.
fn listed_frame_extensions(error: &str) -> Vec<&str> {
    static ID: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    let re =
        ID.get_or_init(|| regex_lite::Regex::new(r"chrome://extensions/\?id=([a-p]{32})").unwrap());
    let mut ids: Vec<&str> = Vec::new();
    for c in re.captures_iter(error) {
        let id = c.get(1).unwrap().as_str();
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// An extension's name from its manifest in `<profile>/Extensions/<id>/<version>`,
/// with a `__MSG_key__` name resolved through the default locale. The relay
/// cannot ask Chrome for it: `chrome.management` would need a new permission.
fn extension_name_in(ext_dir: &std::path::Path) -> Option<String> {
    let mut versions: Vec<_> = std::fs::read_dir(ext_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    // Chrome versions are numeric components; the suffix distinguishes installs.
    versions.sort_by_key(|path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let (version, install) = name.split_once('_').unwrap_or((&name, "0"));
        let mut parts: Vec<u64> = version.split('.').map(|p| p.parse().unwrap_or(0)).collect();
        parts.resize(4, 0);
        (parts, install.parse::<u64>().unwrap_or(0))
    });
    let dir = versions
        .into_iter()
        .rev()
        .find(|p| p.join("manifest.json").is_file())?;
    let manifest: Value = serde_json::from_str(
        &crate::foreign_file::read_to_string(&dir.join("manifest.json")).ok()?,
    )
    .ok()?;
    let name = manifest.get("name")?.as_str()?;
    let Some(key) = name
        .strip_prefix("__MSG_")
        .and_then(|n| n.strip_suffix("__"))
    else {
        return Some(name.to_string());
    };
    let locale = manifest
        .get("default_locale")
        .and_then(Value::as_str)
        .unwrap_or("en");
    let messages: Value = serde_json::from_str(
        &crate::foreign_file::read_to_string(
            &dir.join("_locales").join(locale).join("messages.json"),
        )
        .ok()?,
    )
    .ok()?;
    // Message keys are case-insensitive in Chrome.
    messages
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))?
        .1
        .get("message")?
        .as_str()
        .map(str::to_string)
}

fn installed_extension_name(id: &str) -> Option<String> {
    for root in chrome_user_data_dirs() {
        let Ok(profiles) = std::fs::read_dir(&root) else {
            continue;
        };
        for profile in profiles.flatten() {
            if let Some(name) = extension_name_in(&profile.path().join("Extensions").join(id)) {
                return Some(name);
            }
        }
    }
    None
}

/// What to tell the reader about a tab blocked by another extension's frame.
/// `error` is the relay's error; the extensions it lists are named from the
/// local profiles, and replace the password-manager guess.
pub(crate) fn foreign_frame_hint(error: &str) -> String {
    foreign_frame_hint_with(error, installed_extension_name)
}

fn foreign_frame_hint_with(error: &str, name_of: impl Fn(&str) -> Option<String>) -> String {
    let listed: Vec<String> = listed_frame_extensions(error)
        .into_iter()
        .map(|id| match name_of(id) {
            Some(name) => format!("{name} ({id})"),
            None => id.to_string(),
        })
        .collect();
    if !listed.is_empty() {
        let candidates = match listed.as_slice() {
            [one] => one.clone(),
            many => many.join(", "),
        };
        let fix = match listed_inline_menu_manager(error) {
            Some(name) => format!(" {}", inline_menu_fix(name)),
            None => String::new(),
        };
        return format!(
            "\nPossible blocking extensions: {candidates}. These frames are listed browser-wide, \
             not attributed to this tab. Check which extension injects a frame into the blocked \
             tab before disabling it for this site or moving its UI out of the page.{fix}"
        );
    }
    let installed = installed_inline_menu_extensions();
    let culprit = if installed.is_empty() {
        "another extension's frame (a password manager's inline autofill menu is the usual one)"
            .to_string()
    } else {
        format!(
            "most likely a frame of {} (installed in this Chrome), such as its inline autofill \
             menu next to a focused login or card field",
            installed.join(" / ")
        )
    };
    let fix = match installed.as_slice() {
        [only] => inline_menu_fix(only),
        many => {
            let one_password = if many.contains(&"1Password") {
                format!(
                    " 1Password can keep a frame in the page with nothing shown; if that is \
                     the one: {ONE_PASSWORD_HIDE}"
                )
            } else {
                String::new()
            };
            format!(
                "To stop it happening, the user can turn off that extension's inline menu for \
                 this site.{one_password}"
            )
        }
    };
    format!(
        "\nCause: {culprit}. While that frame is in the tab Chrome refuses every debugger command \
         on it. chrome-use attempts to close inline menus on its own tabs, and reports recovery \
         only after a protocol read succeeds. Some menus or save-login bars remain blocked, \
         including under stealth mode; close that UI manually if needed. `press Escape` uses \
         the same blocked debugger and may also fail. `get url` and `tab inspect` still read \
         browser metadata. Keep the form in its current tab. {fix}"
    )
}

/// The one known password manager among the extensions a
/// `debugger_access_denied` error lists (#872). `None` when the error lists
/// none of them, or more than one: the list is browser-wide, so naming one
/// of several would be a guess.
pub(crate) fn listed_inline_menu_manager(error: &str) -> Option<&'static str> {
    let mut known = listed_frame_extensions(error).into_iter().filter_map(|id| {
        INLINE_MENU_EXTENSIONS
            .iter()
            .find(|(known, _)| *known == id)
            .map(|(_, name)| *name)
    });
    let first = known.next()?;
    known.all(|other| other == first).then_some(first)
}

/// The password manager most likely behind a `debugger_access_denied` error:
/// the one the error lists, or, when it lists no extension at all, the only
/// inline-menu password manager installed in this Chrome.
pub(crate) fn blocking_inline_menu_manager(error: &str) -> Option<&'static str> {
    blocking_inline_menu_manager_with(error, installed_inline_menu_extensions)
}

fn blocking_inline_menu_manager_with(
    error: &str,
    installed: impl FnOnce() -> Vec<&'static str>,
) -> Option<&'static str> {
    if !listed_frame_extensions(error).is_empty() {
        return listed_inline_menu_manager(error);
    }
    match installed().as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

/// How the user takes 1Password out of a page (support.1password.com,
/// "Hide 1Password on specific web pages"). Also quoted when the blocking
/// manager cannot be told apart.
pub(crate) const ONE_PASSWORD_HIDE: &str = "The user can right-click the page, choose \
    \"1Password - Password Manager\" → \"Hide on this page\" (undone in 1Password's Settings → \
    Autofill & save → Hidden pages), then resume in the same tab.";

/// What the user can do about `name`'s frame blocking a tab. Bitwarden's
/// frame is its inline menu, which is visible and closes on Escape.
/// 1Password can keep its frame in the page with nothing shown (#872), so
/// there is no menu to press Escape on.
pub(crate) fn inline_menu_fix(name: &str) -> String {
    match name {
        "Bitwarden" => "If Bitwarden's inline menu is open in that tab, the user closes it with \
             Escape (or a click on the page outside the field). To stop it opening, turn off \
             Bitwarden's inline autofill menu in its Autofill settings."
            .to_string(),
        "1Password" => format!(
            "If the frame is 1Password's: 1Password can keep its frame in the page after a \
             field was focused with nothing shown, so there may be no menu to close and Escape \
             does not help. {ONE_PASSWORD_HIDE}"
        ),
        other => format!(
            "If {other}'s menu or save bar is visible in that tab, the user closes it; if \
             nothing is visible, {other} keeps a hidden frame there: turn {other} off for this \
             site, then run the command again."
        ),
    }
}

/// Race normal lifecycle waiting against a small number of access checks. A
/// successful check never substitutes for a load event; only a definitive
/// Chrome access denial can end the wait early. Fast pages finish before the
/// first check, and checks that stall cannot hold up the lifecycle future.
async fn wait_with_access_checks<W, C, P>(
    wait: W,
    mut check: C,
    delay: Duration,
) -> Result<(), String>
where
    W: Future<Output = Result<(), String>>,
    C: FnMut() -> P,
    P: Future<Output = Result<(), String>>,
{
    let guard = async {
        tokio::time::sleep(delay).await;
        for _ in 0..3 {
            if let Ok(Err(error)) = tokio::time::timeout(Duration::from_millis(500), check()).await
            {
                if is_debugger_access_denied(&error) {
                    return error;
                }
            }
            tokio::time::sleep(delay).await;
        }
        std::future::pending::<String>().await
    };
    tokio::select! {
        result = wait => result,
        error = guard => Err(error),
    }
}

/// A CDP call that ran to its full time budget without the command promise ever
/// resolving — surfaced as `CDP command timed out: <method>` (see cdp/client.rs).
/// Distinct from a *lifecycle* wait timeout: here the `Page.navigate` command
/// itself never returned (issue #126, heavy server-rendered pages).
pub(crate) fn is_command_timeout_error(error: &str) -> bool {
    error.to_lowercase().contains("command timed out")
}

/// How long the readiness probe after a lifecycle timeout may take. A
/// renderer that cannot answer within this is itself the finding.
const LOAD_PROGRESS_PROBE_MS: u64 = 5_000;

/// What the document in the tab reports when `open` stops waiting for it
/// (#502): its readyState and URL, and the subresources it references that
/// have no Resource Timing record.
///
/// A missing record is only a candidate, never proof that something is
/// still loading: the timing buffer can be full or cleared
/// (`performance.clearResourceTimings()`), and a resource that finished can
/// have no entry. Nor does a pending `async`, `defer` or `module` script
/// block the parser. So the list is reported as candidates, labelled with
/// the script's loading mode, and no mechanism is claimed from it.
pub(crate) const LOAD_PROGRESS_JS: &str = r#"(() => {
  const done = new Set();
  try { for (const e of performance.getEntriesByType('resource')) done.add(e.name); } catch (e) {}
  const pending = [];
  const seen = new Set();
  const add = (kind, url) => {
    if (!url || seen.has(url) || done.has(url)) return;
    if (url.startsWith('data:') || url.startsWith('blob:') || url.startsWith('javascript:')) return;
    seen.add(url);
    pending.push(kind + ' ' + url);
  };
  try {
    for (const s of document.querySelectorAll('script[src]')) {
      const mode = s.type === 'module' ? ' (module)' : s.async ? ' (async)' : s.defer ? ' (defer)' : '';
      add('script' + mode, s.src);
    }
    for (const l of document.querySelectorAll('link[rel~="stylesheet"][href]')) add('stylesheet', l.href);
    for (const i of document.images) if (!i.complete && i.loading !== 'lazy') add('image', i.currentSrc || i.src);
    for (const f of document.querySelectorAll('iframe[src]')) add('iframe', f.src);
  } catch (e) {}
  // What the document shows (#502, option C): a body, its rendered text and
  // content-bearing elements with a box. At most 500 elements are measured.
  let hasBody = false, textChars = 0, visibleElements = 0;
  try {
    const b = document.body;
    if (b) {
      hasBody = true;
      textChars = (b.innerText || '').trim().length;
      let n = 0;
      for (const el of b.querySelectorAll(
          'img,svg,canvas,video,picture,iframe,embed,object,input,textarea,select,button')) {
        if (++n > 500) break;
        const r = el.getBoundingClientRect();
        if (r.width > 0 && r.height > 0) visibleElements++;
      }
    }
  } catch (e) {}
  return { readyState: document.readyState, url: location.href,
           pending: pending.slice(0, 5), pendingTotal: pending.length,
           hasBody, textChars, visibleElements };
})()"#;

/// The answer to [`LOAD_PROGRESS_JS`].
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct LoadProgress {
    pub ready_state: String,
    pub url: String,
    pub pending: Vec<String>,
    pub pending_total: u64,
    /// The document has a `<body>`.
    pub has_body: bool,
    /// Length of the body's rendered text (`innerText`, trimmed).
    pub text_chars: u64,
    /// Content-bearing elements (media, frames, form controls) with a box.
    pub visible_elements: u64,
    /// The address Chrome's error page stands for (`Page.getFrameTree`'s
    /// `unreachableUrl`), when the main frame shows one.
    pub unreachable_url: Option<String>,
}

impl LoadProgress {
    pub(crate) fn from_value(v: &Value) -> Self {
        Self {
            ready_state: v
                .get("readyState")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            url: v
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            pending: v
                .get("pending")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| truncate_middle(s, 160))
                        .collect()
                })
                .unwrap_or_default(),
            pending_total: v.get("pendingTotal").and_then(Value::as_u64).unwrap_or(0),
            has_body: v.get("hasBody").and_then(Value::as_bool).unwrap_or(false),
            text_chars: v.get("textChars").and_then(Value::as_u64).unwrap_or(0),
            visible_elements: v
                .get("visibleElements")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            unreachable_url: None,
        }
    }

    /// The DOM the tab shows is parsed.
    pub(crate) fn is_ready(&self) -> bool {
        self.ready_state == "interactive" || self.ready_state == "complete"
    }

    /// Why the document in the tab is not clearly usable, or `None` when it
    /// is (#502, option C). Usable means all of: parsed (`interactive` or
    /// `complete`), on a real address (not blank, `about:` or Chrome's error
    /// page), and a body that shows rendered text or a content-bearing
    /// element. An empty shell (`<div id=root>` with nothing in it) is not.
    pub(crate) fn unusable_reason(&self) -> Option<String> {
        if !self.is_ready() {
            return Some(format!(
                "its document is still \"{}\"",
                if self.ready_state.is_empty() {
                    "unknown"
                } else {
                    self.ready_state.as_str()
                }
            ));
        }
        if let Some(failed) = &self.unreachable_url {
            return Some(format!("the tab shows Chrome's error page for {failed}"));
        }
        if is_blank_or_error_url(&self.url) {
            return Some(format!(
                "the tab shows {}, not a page",
                if self.url.is_empty() {
                    "no address"
                } else {
                    self.url.as_str()
                }
            ));
        }
        if !self.has_body {
            return Some("its document has no body".to_string());
        }
        if self.text_chars == 0 && self.visible_elements == 0 {
            return Some("its body shows no text and no visible content".to_string());
        }
        None
    }

    /// ` References without a Resource Timing record …: script (async) …,
    /// image … (+3 more).`, or empty.
    fn describe_candidates(&self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let mut s = self.pending.join(", ");
        let shown = self.pending.len() as u64;
        if self.pending_total > shown {
            s.push_str(&format!(" (+{} more)", self.pending_total - shown));
        }
        format!(
            " References with no Resource Timing record (they may still be loading, or their \
             record is missing): {s}."
        )
    }
}

/// Whether this navigation committed, from its own frame and loader (#502):
/// `Page.getFrameTree`'s main frame shows the loader `Page.navigate` returned
/// once the new document has committed, and the previous document's loader
/// until then. Host equality between URLs proves neither: a cross-site
/// redirect commits on another host, and the previous document can be on
/// the same host.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CommitEvidence {
    /// The frame's document is this navigation's. `url` is where it is now.
    Committed { url: String },
    /// The frame still shows another document (the previous one).
    NotCommitted { url: String },
    /// `Page.navigate` gave no loader, but the frame still holds the very
    /// loader it had before the navigation: provably the previous document,
    /// so this navigation never replaced it (direct CDP only).
    StillPrevious { url: String },
    /// No evidence either way; `url` is what the tab reports, if anything.
    Unknown { url: Option<String> },
}

impl CommitEvidence {
    /// From a `Page.getFrameTree` reply and the navigation's loader id.
    pub(crate) fn from_frame_tree(tree: &Value, loader_id: Option<&str>) -> Self {
        let frame = tree.pointer("/frameTree/frame");
        let url = frame
            .and_then(|f| f.get("url"))
            .and_then(Value::as_str)
            .map(|u| {
                let frag = frame
                    .and_then(|f| f.get("urlFragment"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                format!("{u}{frag}")
            });
        let current = frame
            .and_then(|f| f.get("loaderId"))
            .and_then(Value::as_str);
        // The relay's synthetic loader names no document: no evidence either
        // way, so the commit is unknown rather than "not committed".
        let ours = loader_id.filter(|l| !l.is_empty() && *l != SYNTHETIC_LOADER);
        match (ours, current, url) {
            (Some(ours), Some(now), Some(url)) if ours == now => Self::Committed { url },
            (Some(_), Some(_), Some(url)) => Self::NotCommitted { url },
            (_, _, url) => Self::Unknown { url },
        }
    }
}

/// The extension relay navigates with `chrome.tabs.update` and returns this
/// synthetic loader id: it names no real document, so it links nothing.
const SYNTHETIC_LOADER: &str = "browser-level-navigation";

/// The URL this navigation committed to, if a main-frame
/// `Page.frameNavigated` for `session_id` carrying this navigation's own
/// loader id (`loader`, from `Page.navigate`) arrived on `rx`. Events are read
/// without waiting. A commit of any other loader (an old page's timer, a
/// concurrent or repeated navigation of the same URL) is not this
/// navigation's, whatever its URL, so it is ignored.
fn main_frame_commit(
    rx: &mut broadcast::Receiver<CdpEvent>,
    session_id: &str,
    loader: Option<&str>,
) -> Option<String> {
    let loader = loader.filter(|l| !l.is_empty() && *l != SYNTHETIC_LOADER)?;
    let mut committed = None;
    loop {
        match rx.try_recv() {
            Ok(ev) => {
                if ev.method == "Page.frameNavigated"
                    && ev.session_id.as_deref() == Some(session_id)
                    && ev.params.pointer("/frame/parentId").is_none()
                    && ev.params.pointer("/frame/loaderId").and_then(Value::as_str) == Some(loader)
                {
                    committed = ev
                        .params
                        .pointer("/frame/url")
                        .and_then(Value::as_str)
                        .map(String::from);
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }
    committed
}

/// Whether any main-frame `Page.frameNavigated` for `session_id` (of any
/// loader) arrived on `rx`, read without waiting; `None` when the receiver
/// lagged and events were lost, so nothing can be concluded.
fn main_frame_commit_seen(
    rx: &mut broadcast::Receiver<CdpEvent>,
    session_id: &str,
) -> Option<bool> {
    let mut seen = false;
    loop {
        match rx.try_recv() {
            Ok(ev) => {
                if ev.method == "Page.frameNavigated"
                    && ev.session_id.as_deref() == Some(session_id)
                    && ev.params.pointer("/frame/parentId").is_none()
                {
                    seen = true;
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => return None,
            Err(_) => return Some(seen),
        }
    }
}

/// The main frame's address in a `Page.getFrameTree` reply when it holds a
/// committed web document: http(s), not Chrome's error page for an address.
fn committed_web_document(tree: &Value) -> Option<String> {
    let frame = tree.pointer("/frameTree/frame")?;
    if frame
        .get("unreachableUrl")
        .and_then(Value::as_str)
        .is_some_and(|u| !u.is_empty())
    {
        return None;
    }
    let url = frame.get("url").and_then(Value::as_str)?;
    let scheme = url::Url::parse(url).ok()?.scheme().to_string();
    (scheme == "http" || scheme == "https").then(|| {
        let fragment = frame
            .get("urlFragment")
            .and_then(Value::as_str)
            .unwrap_or("");
        format!("{url}{fragment}")
    })
}

/// Whether `navigate` from `current` to `target` can be started by the page
/// itself (see `try_in_page_jump`): both http(s), the same origin, and a
/// different document (not only another `#fragment`).
fn in_page_jump_eligible(current: &str, target: &str) -> bool {
    let (Ok(from), Ok(to)) = (url::Url::parse(current), url::Url::parse(target)) else {
        return false;
    };
    let web = |u: &url::Url| matches!(u.scheme(), "http" | "https");
    if !web(&from) || !web(&to) || from.origin() != to.origin() {
        return false;
    }
    let mut a = from.clone();
    let mut b = to.clone();
    a.set_fragment(None);
    b.set_fragment(None);
    a != b
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JumpEvent {
    /// The main frame started loading another document.
    Started,
    /// The page handled it inside the same document (a client-side router).
    SameDocument,
}

/// What `ev` says about a navigation of the main frame `frame_id` on
/// `session_id`, if anything.
fn in_page_jump_event(ev: &CdpEvent, session_id: &str, frame_id: &str) -> Option<JumpEvent> {
    if ev.session_id.as_deref() != Some(session_id) {
        return None;
    }
    let frame = |p: &str| ev.params.pointer(p).and_then(Value::as_str) == Some(frame_id);
    match ev.method.as_str() {
        "Page.navigatedWithinDocument" if frame("/frameId") => Some(JumpEvent::SameDocument),
        "Page.frameStartedLoading"
        | "Page.frameRequestedNavigation"
        | "Page.frameStartedNavigating"
            if frame("/frameId") =>
        {
            Some(JumpEvent::Started)
        }
        "Page.frameNavigated" if frame("/frame/id") => Some(JumpEvent::Started),
        _ => None,
    }
}

// Opening a blank destination must consume the connect-time scratch in
// place. Creating another blank leaves both alive and invalidates t1 later.
fn replace_connect_blank(relay: bool, scratch: bool, url: &str) -> bool {
    relay && scratch && !crate::group_lifecycle::is_blank_url(url)
}

/// `tab new <url>`'s ready probe answers `"<readyState> <href>"`. A new tab's
/// first document is the initial `about:blank`, which is already `complete`
/// before the requested page commits: ready means the requested page has
/// replaced it.
fn new_tab_document_ready(probe: &str, requested: &str) -> bool {
    let (state, href) = probe.split_once(' ').unwrap_or((probe, ""));
    matches!(state, "complete" | "interactive")
        && (crate::group_lifecycle::is_blank_url(requested)
            || !crate::group_lifecycle::is_blank_url(href))
}

/// `tab new <url>` still on a blank page after its wait says so, instead of
/// reporting `about:blank` as if it were the page.
fn new_tab_still_blank_warning(requested: &str, page_url: &str) -> Option<String> {
    (!crate::group_lifecycle::is_blank_url(requested)
        && crate::group_lifecycle::is_blank_url(page_url))
    .then(|| {
        format!(
            "the new tab has not left about:blank yet; {requested} may still be loading. \
             Check with `chrome-use get url` before acting on it"
        )
    })
}

/// A tab address that is no page: none, an `about:` document (blank,
/// srcdoc) or Chrome's error page (`chrome-error://chromewebdata/`).
fn is_blank_or_error_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.is_empty() || u.starts_with("about:") || u.starts_with("chrome-error:")
}

/// Keep the start and end of a long URL; the middle is the least telling.
fn truncate_middle(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let head = max * 2 / 3;
    let tail = max - head - 1;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

fn secs(ms: u64) -> String {
    format!("{:.1}s", ms as f64 / 1000.0)
}

/// The warning for a navigation that committed and whose DOM is ready
/// although its lifecycle event did not arrive: success, with what is known.
pub(crate) fn load_incomplete_warning(
    wait_until: WaitUntil,
    elapsed_ms: u64,
    budget_ms: u64,
    progress: &LoadProgress,
) -> String {
    format!(
        "`{}` had not arrived when the wait ended after {} (upper limit {}), but this \
         navigation committed and its DOM is ready ({}) — continuing; parts of the page may \
         still be arriving.{} Pass `--wait-until domcontentloaded` to skip this wait on pages \
         with long-lived requests.",
        wait_until.as_str(),
        secs(elapsed_ms),
        secs(budget_ms),
        progress.ready_state,
        progress.describe_candidates(),
    )
}

/// The error for a navigation that cannot be called usable when the wait
/// ends (#502): the real elapsed time and wait error, whether the
/// navigation committed (from its loader, see [`CommitEvidence`]), what the
/// document in the tab reports, and the candidate subresources. No cause is
/// claimed that was not observed.
///
/// The `navigation_incomplete:` prefix keeps it out of the generic timeout
/// rewrite in [`to_ai_friendly_error`], which used to turn it into
/// "Operation timed out".
/// The prefix of every `open` that ended without a usable page (#502).
/// `classify_error` gives it its own code with `retryable: false` before any
/// generic rule, and `to_ai_friendly_error` passes it through verbatim.
/// Lowercase, as both compare against a lowercased message.
pub(crate) const NAVIGATION_INCOMPLETE_PREFIX: &str = "navigation_incomplete:";

/// The words a `navigation_incomplete:` error uses when nothing proves this
/// navigation committed (always the case over the extension relay, whose
/// `chrome.tabs.update` names no loader). Lowercase, for the same reason.
pub(crate) const COMMIT_UNKNOWN_PHRASE: &str = "whether this navigation committed is unknown";

pub(crate) fn navigation_incomplete_error(
    target: &str,
    wait_until: WaitUntil,
    elapsed_ms: u64,
    budget_ms: u64,
    wait_error: &str,
    progress: Option<&LoadProgress>,
    commit: &CommitEvidence,
) -> String {
    let commit_line = match commit {
        CommitEvidence::Committed { url } => {
            format!("This navigation committed; the tab is on {url}.")
        }
        CommitEvidence::StillPrevious { url } => format!(
            "This navigation has not committed: the page is still the previous document \
             ({url}); the frame holds the same loader it had before the open."
        ),
        CommitEvidence::NotCommitted { url } => format!(
            "This navigation has not committed: the frame still shows another document \
             ({url})."
        ),
        CommitEvidence::Unknown { url: Some(url) } => {
            format!("Whether this navigation committed is unknown; the tab reports {url}.")
        }
        CommitEvidence::Unknown { url: None } => {
            "Whether this navigation committed is unknown.".to_string()
        }
    };
    let state_line = match progress {
        Some(p) => format!(
            " The document in the tab reports readyState \"{}\".{}{}",
            if p.ready_state.is_empty() {
                "unknown"
            } else {
                p.ready_state.as_str()
            },
            p.unusable_reason()
                .map(|why| format!(" It is not usable: {why}."))
                .unwrap_or_default(),
            p.describe_candidates()
        ),
        None => format!(
            " The page did not answer a readiness check within {}; the cause is unknown.",
            secs(LOAD_PROGRESS_PROBE_MS)
        ),
    };
    format!(
        "navigation_incomplete: `{}` for {target} had not arrived when the wait ended after {} \
         (upper limit {}): {wait_error}. {commit_line}{state_line} The page is not confirmed \
         ready to read or act on. Check again with `get url` and `snapshot` in a moment, or use \
         `open <url> --wait-until none` to return as soon as it commits. Do not repeat the open \
         while it may still be loading.",
        wait_until.as_str(),
        secs(elapsed_ms),
        secs(budget_ms),
    )
}

/// The warning for a page that is clearly usable although its lifecycle
/// event did not arrive and nothing ties it to this navigation (#502,
/// option C): success, but `commit: "unverified"`. It names the tab's real
/// address and readyState and never claims the page is the one requested:
/// over the extension relay the tab API names no navigation, so the document
/// can be another navigation's (a page script, another client) or, if this
/// one never started, the previous page.
pub(crate) fn load_unverified_warning(
    target: &str,
    wait_until: WaitUntil,
    elapsed_ms: u64,
    budget_ms: u64,
    progress: &LoadProgress,
) -> String {
    // Equal once parsed: Chrome serializes `https://a.test` as `https://a.test/`.
    let same = progress.url == target
        || matches!(
            (url::Url::parse(&progress.url), url::Url::parse(target)),
            (Ok(a), Ok(b)) if a == b
        );
    let address = if same {
        format!("The tab is on {}", progress.url)
    } else {
        format!(
            "The tab is on {}, not the requested {target} (a redirect, or another \
             navigation's page)",
            progress.url
        )
    };
    format!(
        "`{}` had not arrived when the wait ended after {} (upper limit {}), and it could not \
         be confirmed that the page in the tab came from this request (commit: unverified). \
         {address}; its readyState is \"{}\" and it shows content, so `open` continues. \
         Check `get url` and `snapshot` before relying on it being the requested page.{} \
         Pass `--wait-until domcontentloaded` to skip this wait on pages with long-lived \
         requests.",
        wait_until.as_str(),
        secs(elapsed_ms),
        secs(budget_ms),
        progress.ready_state,
        progress.describe_candidates(),
    )
}

/// A navigation whose lifecycle wait ended early but whose page can be used:
/// the warning to surface, and whether this navigation's commit was proven.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NavigationContinued {
    pub warning: String,
    /// The usable document actually observed, retained if a later URL read fails.
    pub observed_url: String,
    /// `false` when the page is usable but nothing ties it to this
    /// navigation; reported as `commit: "unverified"`.
    pub commit_verified: bool,
}

/// Decide what an ended-early lifecycle wait means (#502), given futures for
/// the readiness probe and the frame tree, each bounded by
/// [`LOAD_PROGRESS_PROBE_MS`]:
/// - the frame tree (or this navigation's own commit event) shows this
///   navigation's loader AND its DOM is ready: success with a warning;
/// - nothing proves or disproves the commit (over the relay, always) and the
///   tab's document is clearly usable ([`LoadProgress::unusable_reason`]):
///   success with an "unverified" warning naming the real URL (option C);
/// - everything else (not usable, probe failed or unanswered, or the frame
///   shows another loader): a `navigation_incomplete:` error saying what is
///   known.
///
/// Split from `navigate_from` so a test can drive it with a mocked wait and
/// probes.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_incomplete_navigation<P, F>(
    target: &str,
    wait_until: WaitUntil,
    budget_ms: u64,
    elapsed_ms: u64,
    wait_error: &str,
    loader_id: Option<&str>,
    commit_event: Option<String>,
    probe: P,
    frame_tree: F,
) -> Result<NavigationContinued, String>
where
    P: std::future::Future<Output = Result<Value, String>>,
    F: std::future::Future<Output = Result<Value, String>>,
{
    resolve_incomplete_navigation_after(
        target,
        wait_until,
        budget_ms,
        elapsed_ms,
        wait_error,
        loader_id,
        None,
        commit_event,
        probe,
        frame_tree,
    )
    .await
}

/// [`resolve_incomplete_navigation`], also given the main frame's loader
/// from before the navigation (direct CDP only; the relay has no loader
/// evidence). When this navigation has no loader of its own (its
/// `Page.navigate` timed out) and the frame still holds that loader, the
/// document is provably the previous one: an error, never option C.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_incomplete_navigation_after<P, F>(
    target: &str,
    wait_until: WaitUntil,
    budget_ms: u64,
    elapsed_ms: u64,
    wait_error: &str,
    loader_id: Option<&str>,
    previous_loader: Option<&str>,
    commit_event: Option<String>,
    probe: P,
    frame_tree: F,
) -> Result<NavigationContinued, String>
where
    P: std::future::Future<Output = Result<Value, String>>,
    F: std::future::Future<Output = Result<Value, String>>,
{
    let bound = Duration::from_millis(LOAD_PROGRESS_PROBE_MS);
    let mut unreachable: Option<String> = None;
    let commit = match tokio::time::timeout(bound, frame_tree).await {
        Ok(Err(cause)) if is_debugger_access_denied(&cause) => return Err(cause),
        Ok(Ok(tree)) => {
            // Chrome's error page keeps the failed address here.
            unreachable = tree
                .pointer("/frameTree/frame/unreachableUrl")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
                .map(String::from);
            let frame = tree.pointer("/frameTree/frame");
            let current = frame
                .and_then(|f| f.get("loaderId"))
                .and_then(Value::as_str);
            let previous = previous_loader.filter(|l| !l.is_empty());
            match (loader_id, previous, current) {
                (None, Some(before), Some(now)) if before == now => CommitEvidence::StillPrevious {
                    url: frame
                        .and_then(|f| f.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                },
                _ => CommitEvidence::from_frame_tree(&tree, loader_id),
            }
        }
        _ => CommitEvidence::Unknown { url: None },
    };
    let progress = match tokio::time::timeout(bound, probe).await {
        Ok(Err(cause)) if is_debugger_access_denied(&cause) => return Err(cause),
        Ok(Ok(value)) => Some(LoadProgress {
            unreachable_url: unreachable,
            ..LoadProgress::from_value(&value)
        }),
        _ => None,
    };
    // `commit_event` is only ever a main-frame commit carrying this
    // navigation's own loader id (see `main_frame_commit`): direct evidence.
    let commit = match (commit, commit_event) {
        (c @ CommitEvidence::Committed { .. }, _) => c,
        (_, Some(url)) => CommitEvidence::Committed { url },
        (c, None) => c,
    };
    let commit = match commit {
        CommitEvidence::Unknown { url: None } => CommitEvidence::Unknown {
            url: progress
                .as_ref()
                .map(|p| p.url.clone())
                .filter(|u| !u.is_empty()),
        },
        other => other,
    };
    match (&commit, &progress) {
        (CommitEvidence::Committed { .. }, Some(p)) if p.is_ready() => Ok(NavigationContinued {
            warning: load_incomplete_warning(wait_until, elapsed_ms, budget_ms, p),
            commit_verified: true,
            observed_url: p.url.clone(),
        }),
        (CommitEvidence::Unknown { .. }, Some(p)) if p.unusable_reason().is_none() => {
            Ok(NavigationContinued {
                warning: load_unverified_warning(target, wait_until, elapsed_ms, budget_ms, p),
                commit_verified: false,
                observed_url: p.url.clone(),
            })
        }
        _ => Err(navigation_incomplete_error(
            target,
            wait_until,
            elapsed_ms,
            budget_ms,
            wait_error,
            progress.as_ref(),
            &commit,
        )),
    }
}

/// What the extension says about a session's tab after a renderer command
/// timed out (#661).
#[derive(Debug, Clone, PartialEq)]
pub enum TabProbe {
    /// Chrome returned tab metadata, which does not diagnose a CDP timeout.
    Alive {
        status: Option<String>,
        discarded: bool,
        frozen: bool,
    },
    /// The tab probe failed; the reason may identify a closed tab or an unavailable probe.
    Unreachable(String),
}

/// Marks a relay timeout that already carries its diagnosis.
pub(crate) const RELAY_TIMEOUT_DIAGNOSIS: &str = "Diagnosis:";

/// The extension's own advice on a relay timeout, which is right only when
/// the connection itself is gone.
const RELAY_TIMEOUT_RESTART_ADVICE: &str =
    "The Chrome debugger stopped responding; restart the session and retry. ";

/// Whether a `document.visibilityState` reply (or its absence) calls for
/// focus emulation: anything but a readable `visible` does.
fn needs_focus_emulation(reply: Option<&Value>) -> bool {
    reply
        .and_then(|r| r.get("result"))
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        != Some("visible")
}

/// The `name`s in a `Runtime.getProperties` reply.
fn property_names(reply: &Value) -> Vec<String> {
    reply
        .get("result")
        .and_then(|r| r.as_array())
        .map(|props| {
            props
                .iter()
                .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn is_relay_timeout(error: &str) -> bool {
    error.contains("relay timeout after")
        // A payload-scaled insert has its own, already specific advice.
        && !error.contains("budget already scaled with the payload")
}

/// The relay gives one `Runtime.evaluate` / `Runtime.callFunctionOn` its flat
/// command budget whatever the caller's `timeoutMs` is. A script that awaits
/// longer than that on a healthy page is not a stalled tab: it keeps running
/// and only its result is lost (#891). Name that case instead of letting the
/// generic text send the caller looking for a hung page.
fn script_budget_note(error: &str) -> String {
    if !(error.contains("Runtime.evaluate") || error.contains("Runtime.callFunctionOn")) {
        return String::new();
    }
    let budget = error
        .split("relay timeout after ")
        .nth(1)
        .and_then(|rest| rest.split("ms").next())
        .and_then(|ms| ms.trim().parse::<u64>().ok())
        .map(|ms| format!("{} s", ms / 1000))
        .unwrap_or_else(|| "its relay budget".into());
    format!(
        "\nIf this was a script that awaits timers, waits or a submit: over the extension \
         relay one evaluation may take {budget}, independent of `timeoutMs`. The script was \
         not cancelled; it keeps running in the page and only its return value is lost. \
         Check the page's state before re-running a script with side effects, and split \
         long scripts into steps that each finish within {budget}."
    )
}

/// Report the browser-level probe without inferring a renderer or compositor
/// cause. Native screenshot capture can time out while page JavaScript answers.
pub(crate) fn diagnose_relay_timeout(error: &str, probe: &TabProbe) -> String {
    let error = error.replace(RELAY_TIMEOUT_RESTART_ADVICE, "");
    match probe {
        TabProbe::Alive {
            status,
            discarded,
            frozen,
        } => {
            format!(
                "{error}\n{RELAY_TIMEOUT_DIAGNOSIS} Chrome still reports this tab \
                 (status: {}, discarded: {discarded}, frozen: {frozen}), but the CDP command \
                 did not finish before its deadline. Tab metadata does not establish the \
                 cause or prove that the command channel is healthy. In particular, a \
                 screenshot can remain pending while page JavaScript still answers. \
                 Preserve the tab and inspect `status` and `tab inspect <ref>` before \
                 deciding how to recover; do not restart, re-adopt or reload solely on \
                 this timeout. The original command may still be running: avoid overlapping \
                 capture retries, and inspect the page before repeating an action that \
                 may already have changed it.",
                status.as_deref().unwrap_or("unknown")
            ) + &script_budget_note(&error)
        }
        TabProbe::Unreachable(reason) => format!(
            "{error}\n{RELAY_TIMEOUT_DIAGNOSIS} the tab probe also failed ({reason}); \
             tab and connection state are unconfirmed. Inspect `status` and `tab list` \
             before deciding how to recover. If the tab was closed, open a fresh tab or \
             session and run `snapshot` again. A timed-out action may already have run; \
             do not replay it without checking its effect."
        ),
    }
}

/// Converts common error messages into AI-friendly, actionable descriptions.
/// Starts the refusal of `upload --expect-origin` on another site.
pub(crate) const UPLOAD_ORIGIN_UNVERIFIED: &str = "upload_origin_unverified:";
pub(crate) const UPLOAD_ORIGIN_MISMATCH: &str = "upload_origin_mismatch:";

pub fn to_ai_friendly_error(error: &str) -> String {
    // Keep domain preflight's no-navigation instruction and original cause.
    // The CLI also uses this prefix to suppress fallback adapter execution.
    if error.starts_with("site_domain_unverified:") {
        if is_stale_target_error(error) && !error.contains("`tab list`") {
            return format!(
                "{error}\nRun `tab list` first. If the intended tab is listed as `created` or \
                 `adopted`, select it with `tab select <ref>`; otherwise use `tab adopt \
                 <handle>` only for a tab you are authorized to use. Verify `get url` and \
                 `snapshot` before retrying the site command."
            );
        }
        return error.to_string();
    }
    // Names two sites, either of which may contain a word matched below
    // (`https://timeout.example`).
    if error.starts_with(UPLOAD_ORIGIN_MISMATCH) || error.starts_with(UPLOAD_ORIGIN_UNVERIFIED) {
        return error.to_string();
    }
    // A first-tab refusal (#486) already says what happened to the tab and
    // what to do; it quotes causes ("no attached tab", "timed out") that the
    // rewrites below would turn into unrelated advice.
    if first_tab::is_first_tab_refusal(error) {
        return error.to_string();
    }
    let lower = error.to_lowercase();
    if lower.contains("tab_initialization_incomplete:") {
        return error.to_string();
    }
    // Preserve the no-replay instruction even when the nested cause is stale or
    // timed out; generic transport recovery guidance could duplicate the action.
    if lower.contains("action_outcome_unknown:") {
        return error.to_string();
    }
    // Already says what the page is still waiting for (#502); the generic
    // timeout rewrite below would replace that with "Operation timed out".
    if lower.contains(NAVIGATION_INCOMPLETE_PREFIX) {
        return error.to_string();
    }
    if is_debugger_url_denied(error) {
        if lower.contains("cannot access contents of url ") {
            return "debugger_url_denied: Chrome denied access to a URL in this tab. Preserve unsaved work and open the intended HTTPS page in a separate tab.".into();
        }
        return error.to_string();
    }
    if is_debugger_access_denied(error) {
        if lower.contains("debugger_access_denied:") {
            return error.to_string();
        }
        // The same words come back when the tab was opened by ANOTHER
        // chrome-use session daemon (its extension context, not ours). That
        // reads like a permissions problem and sends people debugging the
        // wrong thing for a long time (#256); the fix is to stop the other
        // daemon.
        return format!("debugger_access_denied: Chrome blocked debugger access to protected extension content in this tab, which can be a child frame. Reattaching does not resolve this restriction. If this session did not open the tab, another chrome-use session daemon may hold it: run `chrome-use sessions`, then `chrome-use session stop <that session>`. Otherwise use `tab inspect` for browser metadata or a separate test profile. Original error: {error}");
    }
    // Top-level `await` in `eval` fails with a bare "await is not defined" /
    // "await is only valid in async" — unhelpful. Point at the wrapper (issue #65).
    if lower.contains("await is not defined")
        || lower.contains("await is only valid")
        || (lower.contains("unexpected") && lower.contains("await"))
    {
        return format!(
            "{error}\nHint: `eval` has no top-level `await` — wrap async code as \
             `(async () => {{ /* await … */ }})()` (the promise is awaited and its value returned)."
        );
    }
    // A read (snapshot/screenshot/eval/get) hit a session whose target is gone —
    // typically a cross-process navigation like an OAuth redirect (issue #58).
    // `navigate` auto-reattaches, but reads deliberately fail loudly rather than
    // silently retarget onto the wrong tab (#8.1). The raw CDP text ("stale
    // sessionId … its tab is gone") tells the agent nothing actionable, so spell
    // out the recovery instead.
    if let Some(reason) = still_open_unattachable_reason(error) {
        return format!(
            "the tab this command was driving is still open, but the relay could not \
             re-attach the debugger to it ({reason}). The session did NOT silently retarget, \
             and nothing was sent to another tab. Run `tab new <url>` to continue in a new tab."
        );
    }
    if replaced_after_recovery_looked(error) {
        return REPLACED_AFTER_LOOKUP.to_string();
    }
    if is_stale_target_error(error) {
        return "the tab this command was driving is gone — it navigated across processes (e.g. \
                an OAuth/SSO redirect), was closed, or the relay lost it. The session did NOT \
                silently retarget, since that could read or click the wrong tab. Run `tab list` \
                first. If the tab is listed as `created` or `adopted`, preserve it with \
                `tab select <ref>`; otherwise use `tab adopt <url-substring|targetId>`. Use \
                `tab inspect <ref>` when its renderer is stuck. \
                Only if it is absent, re-open it with `open <url>` / `navigate <url>`, then \
                re-`snapshot`."
            .to_string();
    }
    // The relay could not find the tab (`url` reads it through ABExt.inspectTab)
    // or Chrome no longer lists the target (`tab select` attaches to it). The
    // raw CDP text named no recovery (#929). inspectTab also says "no longer
    // exists" when `tabs.get` was refused, so this asserts nothing about why.
    if is_missing_tab_error(&lower) {
        return format!(
            "the tab this command was aimed at is no longer available to the relay: it was \
             closed, replaced by another tab, or navigated across processes. The session did \
             NOT silently retarget. Run `tab list` to see the current tabs, then \
             `tab select <ref>` one listed as `created` or `adopted`, or \
             `tab adopt <url-substring|targetId>` one you are authorized to use; if the page \
             is not listed, re-open it with `open <url>`. Original error: {error}"
        );
    }
    if lower.contains("strict mode violation") {
        return "Element matched multiple results. Use a more specific selector.".to_string();
    }
    if lower.contains("element is not visible") {
        return "Element exists but is not visible. Wait for it to become visible or scroll it into view."
            .to_string();
    }
    if lower.contains("intercept") {
        return "Another element is covering the target element. Try scrolling or closing overlays."
            .to_string();
    }
    if lower.contains("relay timeout") {
        // Already diagnosed by the daemon's probe of the tab (#661).
        if error.contains(RELAY_TIMEOUT_DIAGNOSIS) {
            return error.to_string();
        }
        return format!(
            "{error}\nHint: Chrome still knows about the tab, but its renderer or debugger did \
             not answer in time. This can happen when page JavaScript blocks the main thread. \
             Use `tab inspect <ref>` for browser-level URL/status metadata without navigating; \
             `tab select <ref>` keeps the same page selected for a screenshot retry. Runtime \
             evaluation cannot complete until the page thread responds."
        );
    }
    // A command deadline alone cannot distinguish an unresponsive renderer
    // from a lost connection. Keep the method and offer target-specific recovery.
    if lower.contains("timed out") {
        // Polling can reach this deadline after false results or failed probes.
        // The deadline alone cannot diagnose transport health.
        if lower.contains("wait timed out after") {
            return format!(
                "{error}\nHint: the condition was not observed within the budget. This timeout \
                 alone does not establish a connection failure. Check the current page and \
                 the wait condition before reconnecting.\n\
                 For `--text`, matching is case-sensitive (`Saved` does not match `saved`). \
                 Use the page's actual wording. If the requested receipt or confirmation is \
                 already visible, do not wait for a second confirmation."
            );
        }
        // A payload-sized command that ran out its (payload-scaled) budget is a
        // different situation: the connection is fine, the command legitimately
        // needed longer than we allowed. Sending that caller to `connect` or to
        // hunt a stale service worker is the wrong direction — reported from
        // live use after a 150 KB insert hit the daemon budget (#301).
        if lower.contains("input.inserttext") {
            return format!(
                "{error}\nHint: this is a size limit, not a dead connection. `Input.insertText` \
                 costs time in proportion to its size (~0.6-1.0s/KB in a rich editor, and that \
                 per-KB cost RISES as the payload grows), and this payload \
                 needed more than the budget. The connection is fine — do NOT reconnect.\n\
                 The insert was NOT cancelled. The page can keep working on it for minutes after \
                 this error, so let the tab go quiet and re-read the field before sending anything \
                 else — some or all of the text may have landed, and a command sent now hits a \
                 renderer that is still busy (#315).\n\
                 If you must send it in pieces, compare the field's CONTENT between pieces, never \
                 just its length: a call returns when Chrome dispatched the insert, not when the \
                 editor committed it, so the next piece can race the uncommitted tail and scramble \
                 the text while preserving the total length (#301)."
            );
        }
        return format!(
            "{error}\nHint: the command did not respond within its budget; this alone does not \
             establish a connection failure. Check `status` and `tab list`. If the target still \
             exists, `tab select <targetId> --activate` can surface it before initialization; \
             this changes the visible tab. Verify a read before continuing. Do not automatically \
             repeat a click or submission: the timed-out action may already have taken effect."
        );
    }
    if lower.contains("timeout") {
        return "Operation timed out. The page may still be loading or the element may not exist."
            .to_string();
    }
    if lower.contains("element not found") || lower.contains("no element") {
        // The resolver already diagnosed the miss (an XPath `text()` gotcha, a
        // placeholder rendered on an inner span, …): keep that verbatim — the old
        // wholesale replacement threw the selector AND the hint away and always
        // blamed a closed shadow root / cross-origin iframe, two rare causes that
        // sent people down the wrong path (issue #202).
        // A refused @ref already names its suggested refs and the refresh.
        if error.contains("Hint:")
            || error.contains("Run `snapshot -i`")
            || error.contains("`snapshot -i` to refresh")
        {
            return error.to_string();
        }
        // Selectors / `find` match the page DOM, which can't see inside a CLOSED
        // shadow root or a cross-origin iframe — but `snapshot -i` (the CDP
        // accessibility tree) pierces both. Also nudge to verify the exact
        // label, since translations differ (real case: LinkedIn's Save button is
        // labelled 收藏, not 保存 — issue #55).
        return format!(
            "{error}\nHint: the selector matched nothing in the page DOM. Check the exact \
             label/text first (translations differ: a \"Save\" button may be labelled 收藏), and \
             for text matching prefer `find \"<label>\"` / `snapshot -i` + @ref over CSS/XPath. \
             If the element lives in a CLOSED shadow root or a cross-origin iframe, selectors/`find` \
             can't reach it — `snapshot -i` pierces both via the accessibility tree."
        );
    }
    error.to_string()
}

/// What a click's new-tab check found: the tab it adopted, or why a tab the
/// click opened was not adopted (reported, never dropped silently).
#[derive(Debug, Default)]
pub struct NewTabCheck {
    pub opened: Option<PageInfo>,
    pub warning: Option<String>,
    /// `"unadopted"`: a tab the click opened was seen and deliberately left
    /// alone. `"unknown"`: the check ran out of its budget waiting for Chrome
    /// or the extension, so whether a tab opened, or got attached, is not
    /// known. `None` when nothing needs saying.
    pub status: Option<&'static str>,
}

impl NewTabCheck {
    fn unadopted(warning: String) -> Self {
        Self {
            opened: None,
            warning: Some(warning),
            status: Some("unadopted"),
        }
    }

    fn unknown(warning: String) -> Self {
        Self {
            opened: None,
            warning: Some(warning),
            status: Some("unknown"),
        }
    }
}

/// How `ABExt.attachTabById`'s answer decides a click's pop-up.
#[derive(Debug, PartialEq, Eq)]
enum RelayPopupVerdict {
    /// Attached, the right tab, and the extension confirmed it as an agent
    /// pop-up (`agentPopup: true`): the session may own it.
    Confirmed(String),
    /// Attached, but not confirmed (`agentPopup` false, missing or not a bool).
    Unconfirmed,
    /// Not attached, another tab, or no target id.
    NotAttached,
}

/// Only an explicit `agentPopup: true` upgrades a pop-up to session-created
/// (closed with `close`, followed by `--follow`). Anything else keeps the
/// tab's unconfirmed identity (#460 review).
fn relay_popup_attach_verdict(resp: &Value, tab_id: i64) -> RelayPopupVerdict {
    let target_id = resp.get("targetId").and_then(Value::as_str);
    let same_tab = resp.get("chromeTabId").and_then(Value::as_i64) == Some(tab_id);
    let attached = resp.get("attached").and_then(Value::as_bool) == Some(true);
    match (target_id, same_tab, attached) {
        (Some(t), true, true) => {
            if resp.get("agentPopup").and_then(Value::as_bool) == Some(true) {
                RelayPopupVerdict::Confirmed(t.to_string())
            } else {
                RelayPopupVerdict::Unconfirmed
            }
        }
        _ => RelayPopupVerdict::NotAttached,
    }
}

/// Chrome tab ids that existed before a click over the relay (#456).
#[derive(Debug, Clone, Default)]
pub struct RelayTabBaseline {
    tab_ids: HashSet<i64>,
}

impl RelayTabBaseline {
    pub fn tab_ids(&self) -> &HashSet<i64> {
        &self.tab_ids
    }
}

/// Budget for finding a relay pop-up in chrome.tabs and waiting for it to
/// leave about:blank. Every chrome.tabs read inside it is cut off at the
/// deadline, so this phase never runs past it.
const RELAY_POPUP_FIND_BUDGET: Duration = Duration::from_millis(2_000);
/// Budget for the attach that follows (capability check, attach by tab id,
/// relay session). When it runs out the outcome is reported as unknown: the
/// extension may still attach the tab.
const RELAY_POPUP_ATTACH_BUDGET: Duration = Duration::from_millis(3_000);
/// How long a click on a tab the session does not own looks for the tab it
/// opened, to report it.
const FOREIGN_POPUP_FIND_BUDGET: Duration = Duration::from_millis(1_000);

/// What `openedTabWarning` says about a tab opened from a tab the session does
/// not own. Names the url to adopt it by (the pending one while it loads).
fn foreign_popup_note(tab_id: i64, url: &str, pending_url: &str) -> String {
    let shown = [url, pending_url]
        .into_iter()
        .find(|u| relay_url_is_attachable(u))
        .unwrap_or("about:blank");
    format!(
        "the click opened a tab (Chrome tab {tab_id}, {shown}) from a tab this session does not \
         own (taken with `tab adopt` or `--tab … --force`), so it stays the user's: it was not \
         adopted, and --follow did not switch to it. The session is still on the clicked tab. \
         To work in the new tab: `tab adopt <url-substring>`, or `open <url>` in a tab of your own."
    )
}

/// Extension capability that attaches one tab by Chrome tab id (ab-connect
/// 0.5.30). Without it a relay pop-up is reported, never attached by URL.
const ATTACH_TAB_BY_ID_CAPABILITY: &str = "attachTabById";

/// E2E fail injection: the next `tab_switch` fails right after it moved the
/// pin (see `follow_tab`).
#[cfg(feature = "e2e-tests")]
pub(crate) static FAIL_NEXT_TAB_SWITCH_AFTER_PIN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The Chrome tab id a relay session id (`cb-tab-<tabId>`) belongs to.
pub(crate) fn relay_chrome_tab_id(session_id: &str) -> Option<i64> {
    session_id.strip_prefix("cb-tab-")?.parse().ok()
}

/// Whether a click's new tabs may be adopted by diffing the target list (each
/// new target becomes session-created). Only for a launched browser.
fn adopts_new_targets_by_diff(launched: bool) -> bool {
    launched
}

/// Whether the tab a click was dispatched to is one the session created (or a
/// pop-up adopted from one). `None` (unknown) is not.
fn clicked_tab_is_created(active: Option<&str>, created: &HashSet<String>) -> bool {
    active.is_some_and(|t| created.contains(t))
}

/// The Chrome tab ids of the session's pages that it genuinely created (its
/// own tabs and the pop-ups it adopted from them, which are recorded as
/// created). A user tab taken with `tab adopt` is a session page too, but not
/// the session's: a pop-up it opens stays the user's, so it must not count as
/// an opener or group anchor when picking a click's pop-up (#460 review).
fn relay_created_chrome_tabs(pages: &[PageInfo], created: &HashSet<String>) -> HashSet<i64> {
    pages
        .iter()
        .filter(|p| created.contains(&p.target_id))
        .filter_map(|p| relay_chrome_tab_id(&p.session_id))
        .collect()
}

/// The `chrome.windows` rectangle (`left`, `top`, `width`, `height`) of a
/// window row, or `None` when any field is missing or not a number.
fn window_bounds(window: &Value) -> Option<(f64, f64, f64, f64)> {
    let left = window.get("left")?.as_f64()?;
    let top = window.get("top")?.as_f64()?;
    let width = window.get("width")?.as_f64()?;
    let height = window.get("height")?.as_f64()?;
    Some((left, top, width, height))
}

/// A `chrome.windows` row as its Chrome window id plus its rectangle.
type WindowRow = (i64, (f64, f64, f64, f64));

/// Whether the point (`x`, `y`) lies inside the rectangle at (`left`, `top`)
/// with the given size, edges inclusive. The picker sits centred over the
/// window that opened it, so this point test is the parent-window signal;
/// full containment alone lets an overlapping window claim the picker.
fn window_contains_point(left: f64, top: f64, width: f64, height: f64, x: f64, y: f64) -> bool {
    x >= left && x <= left + width && y >= top && y <= top + height
}

/// Whether two window rectangles agree within a one-point tolerance: Chrome's
/// `windows` bounds and Core Graphics bounds round differently.
fn rects_close(a: &(f64, f64, f64, f64), b: &(f64, f64, f64, f64)) -> bool {
    (a.0 - b.0).abs() <= 1.0
        && (a.1 - b.1).abs() <= 1.0
        && (a.2 - b.2).abs() <= 1.0
        && (a.3 - b.3).abs() <= 1.0
}

/// The pid of the Chrome instance whose Core Graphics window list holds
/// `rect`, when exactly one candidate process does. `None` when no candidate
/// holds it, when several do (ambiguous binding), or when any candidate's
/// window list is unreadable (it cannot rule out another match), so the
/// binding from a `chrome.windows` row to a browser process fails closed.
fn pid_for_rect(
    rect: &(f64, f64, f64, f64),
    pids: &[u32],
    rects_of: impl Fn(u32) -> Option<Vec<(f64, f64, f64, f64)>>,
) -> Option<u32> {
    let mut matches = Vec::new();
    for pid in pids {
        let rects = rects_of(*pid)?;
        if rects.iter().any(|mine| rects_close(mine, rect)) {
            matches.push(*pid);
        }
    }
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

/// The ids and rectangles of the window rows whose rectangle contains
/// (`x`, `y`), or `None` when any row is unreadable (missing id or bounds,
/// which the Chrome API marks optional): a skipped row could hide the parent
/// window, so the mapping fails closed instead.
fn point_containing_windows(windows: &[Value], x: f64, y: f64) -> Option<Vec<WindowRow>> {
    let mut ids = Vec::new();
    for window in windows {
        let id = window.get("id").and_then(Value::as_i64)?;
        let rect = window_bounds(window)?;
        if window_contains_point(rect.0, rect.1, rect.2, rect.3, x, y) {
            ids.push((id, rect));
        }
    }
    Some(ids)
}

/// A Core Graphics window as its CG window id plus its rectangle.
type CgWindow = (u32, (f64, f64, f64, f64));

/// Whether the picker's parent window is unambiguous across profiles: the
/// Core Graphics window list is not profile-filtered (unlike
/// `chrome.windows.getAll`), so exactly one CG window of the picker's process,
/// other than the picker window itself, must contain the picker's centre, and
/// it must be the owned window. Any other containing window (another profile's
/// window overlapping the owned one) makes the parent ambiguous and the gate
/// refuses.
fn single_cross_profile_parent(
    rects: &[CgWindow],
    picker_window_id: u32,
    picker: &(f64, f64, f64, f64),
    owned: &(f64, f64, f64, f64),
) -> bool {
    let centre_x = picker.0 + picker.2 / 2.0;
    let centre_y = picker.1 + picker.3 / 2.0;
    // Exclude the picker window by its exact CG window id: a same-bounds
    // foreign window must not be excluded by bounds alone.
    let containing: Vec<&(f64, f64, f64, f64)> = rects
        .iter()
        .filter(|(id, _)| *id != picker_window_id)
        .filter(|(_, r)| window_contains_point(r.0, r.1, r.2, r.3, centre_x, centre_y))
        .map(|(_, r)| r)
        .collect();
    containing.len() == 1 && rects_close(containing[0], owned)
}

/// What the picker-ownership mapping concludes: exactly one window contains
/// the picker and holds an owned tab (`Owned`), that window holds no owned
/// tab (`Unowned`), several windows contain it (`Ambiguous`), or none does
/// (`None`). The last two fail closed.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum PickerOwner {
    Owned,
    Unowned,
    Ambiguous,
    None,
}

fn picker_owner_verdict(contained_owned: &[bool]) -> PickerOwner {
    match contained_owned {
        [] => PickerOwner::None,
        [only] => {
            if *only {
                PickerOwner::Owned
            } else {
                PickerOwner::Unowned
            }
        }
        _ => PickerOwner::Ambiguous,
    }
}

#[cfg(test)]
mod picker_ownership_geometry_tests {
    use super::*;

    #[test]
    fn window_bounds_reads_all_four_fields_or_none() {
        let ok = serde_json::json!({
            "id": 1, "left": 0.0, "top": 0.0, "width": 10.0, "height": 20.0
        });
        assert_eq!(window_bounds(&ok), Some((0.0, 0.0, 10.0, 20.0)));
        let partial = serde_json::json!({ "id": 1, "left": 0.0, "top": 0.0, "width": 10.0 });
        assert_eq!(window_bounds(&partial), None);
    }

    #[test]
    fn window_contains_point_covers_partial_parents() {
        // The picker centre inside a window that only partially overlaps the
        // picker rectangle: still the parent-window signal.
        assert!(window_contains_point(0.0, 0.0, 10.0, 20.0, 5.0, 10.0));
        assert!(window_contains_point(2.0, 3.0, 4.0, 5.0, 4.0, 5.0));
        // A window the picker centre misses: not a parent.
        assert!(!window_contains_point(0.0, 0.0, 3.0, 4.0, 5.0, 10.0));
        assert!(!window_contains_point(3.0, 4.0, 10.0, 20.0, 0.0, 0.0));
    }

    #[test]
    fn point_containing_windows_fails_closed_on_unreadable_rows() {
        let good = serde_json::json!({
            "id": 1, "left": 0.0, "top": 0.0, "width": 10.0, "height": 20.0
        });
        // A partially containing parent is reported with its rectangle.
        assert_eq!(
            point_containing_windows(&[good.clone()], 5.0, 10.0),
            Some(vec![(1, (0.0, 0.0, 10.0, 20.0))])
        );
        // A row without bounds (optional Chrome API field) makes the whole
        // mapping unreadable: fail closed instead of skipping the row.
        let no_bounds = serde_json::json!({ "id": 2, "left": 0.0, "top": 0.0 });
        assert_eq!(
            point_containing_windows(&[good, no_bounds], 5.0, 10.0),
            None
        );
        let no_id = serde_json::json!({ "left": 0.0, "top": 0.0, "width": 1.0, "height": 1.0 });
        assert_eq!(point_containing_windows(&[no_id], 0.0, 0.0), None);
        // A readable row the centre misses: empty list, not unreadable.
        let elsewhere = serde_json::json!({
            "id": 3, "left": 50.0, "top": 50.0, "width": 10.0, "height": 10.0
        });
        assert_eq!(
            point_containing_windows(&[elsewhere], 5.0, 10.0),
            Some(vec![])
        );
    }

    #[test]
    fn single_cross_profile_parent_rules_out_other_profiles() {
        let picker = (10.0, 10.0, 4.0, 3.0);
        let owned = (0.0, 0.0, 100.0, 100.0);
        // Only the owned window contains the picker centre: unambiguous.
        assert!(single_cross_profile_parent(
            &[(7, picker), (8, owned)],
            7,
            &picker,
            &owned
        ));
        // Another profile's window also contains the centre: ambiguous.
        let other = (5.0, 5.0, 100.0, 100.0);
        assert!(!single_cross_profile_parent(
            &[(7, picker), (8, owned), (9, other)],
            7,
            &picker,
            &owned
        ));
        // A same-bounds foreign window with a different id is NOT excluded by
        // bounds alone: ambiguous.
        assert!(!single_cross_profile_parent(
            &[(7, picker), (8, owned), (9, picker)],
            7,
            &picker,
            &owned
        ));
        // The owned window missing from the CG list: refuse.
        assert!(!single_cross_profile_parent(
            &[(7, picker)],
            7,
            &picker,
            &owned
        ));
        // Only the picker window and a far window: no parent: refuse.
        assert!(!single_cross_profile_parent(
            &[(7, picker), (10, (200.0, 200.0, 10.0, 10.0))],
            7,
            &picker,
            &owned
        ));
    }

    #[test]
    fn pid_for_rect_fails_closed_on_ambiguous_and_unreadable_scans() {
        let rects = |pid: u32| match pid {
            1 => Some(vec![(10.0, 20.0, 30.0, 40.0)]),
            2 => Some(vec![(10.0, 20.0, 30.0, 40.0)]),
            3 => None,
            _ => Some(Vec::new()),
        };
        // Two processes with matching bounds: ambiguous, fail closed.
        assert_eq!(
            pid_for_rect(&(10.0, 20.0, 30.0, 40.0), &[1, 2], rects),
            None
        );
        // An unreadable scan cannot rule out another match: fail closed.
        assert_eq!(
            pid_for_rect(&(10.0, 20.0, 30.0, 40.0), &[1, 3], rects),
            None
        );
        // Exactly one matching process: bound to it.
        assert_eq!(
            pid_for_rect(&(10.0, 20.0, 30.0, 40.0), &[2, 4], rects),
            Some(2)
        );
        // A rectangle within one point of the only match still binds.
        assert_eq!(
            pid_for_rect(&(10.5, 20.5, 30.5, 40.5), &[2], rects),
            Some(2)
        );
        // No match: unestablished.
        assert_eq!(pid_for_rect(&(0.0, 0.0, 1.0, 1.0), &[1, 2], rects), None);
    }

    #[test]
    fn picker_owner_verdict_fails_closed_on_ambiguous_overlap() {
        // One containing window with an owned tab: owned.
        assert_eq!(picker_owner_verdict(&[true]), PickerOwner::Owned);
        // One containing window without an owned tab: unowned.
        assert_eq!(picker_owner_verdict(&[false]), PickerOwner::Unowned);
        // Overlapping windows that both contain the picker: ambiguous.
        assert_eq!(picker_owner_verdict(&[true, false]), PickerOwner::Ambiguous);
        assert_eq!(picker_owner_verdict(&[true, true]), PickerOwner::Ambiguous);
        // No containing window: unmapped.
        assert_eq!(picker_owner_verdict(&[]), PickerOwner::None);
    }
}

/// The first tab in `tabs` (chrome.tabs.Tab objects) that a click on one of
/// `ours` opened (#456): absent from `before`, not ours, and
///
/// - in the tab group of one of our tabs, or
/// - in no group at all, with one of our tabs as its `openerTabId`, or
/// - recorded by the extension as opened by one of our tabs, which have no
///   group (see [`tab_source_of`]).
///
/// A tab in any OTHER group is never ours, whatever its opener says: the group
/// is an explicit ownership claim by another session (or the user), and on a
/// conflict that claim wins. The group is also the signal that holds for a
/// background tab: Chrome adds a link's or `window.open`'s new tab to its
/// source tab's group, while it reports the window's FRONT tab as
/// `openerTabId`. A tab the user opens has no group and an opener that is not
/// ours, so it is never picked either.
pub(crate) fn relay_popup_candidate<'a>(
    tabs: &'a [Value],
    before: &HashSet<i64>,
    ours: &HashSet<i64>,
) -> Option<&'a Value> {
    let our_groups = relay_groups_of(tabs, ours);
    tabs.iter().find(|t| {
        tab_id_of(t).is_some_and(|id| !before.contains(&id)) && opened_by_ours(t, ours, &our_groups)
    })
}

fn tab_id_of(t: &Value) -> Option<i64> {
    t.get("id").and_then(Value::as_i64)
}

fn tab_group_of(t: &Value) -> Option<i64> {
    t.get("groupId").and_then(Value::as_i64).filter(|g| *g >= 0)
}

fn tab_opener_of(t: &Value) -> Option<i64> {
    t.get("openerTabId").and_then(Value::as_i64)
}

/// The tab whose page opened `t`, as the extension recorded it for a session
/// without a tab group. It decides alone: for a background tab Chrome names
/// the window's front tab as the opener, and puts the pop-up in that tab's
/// group, which can be the user's.
fn tab_source_of(t: &Value) -> Option<i64> {
    t.get("sourceTabId").and_then(Value::as_i64)
}

/// The tab groups our tabs (`ours`, Chrome tab ids) are in.
fn relay_groups_of(tabs: &[Value], ours: &HashSet<i64>) -> HashSet<i64> {
    tabs.iter()
        .filter(|t| tab_id_of(t).is_some_and(|i| ours.contains(&i)))
        .filter_map(tab_group_of)
        .collect()
}

/// Whether chrome.tabs.Tab `t` is not ours but was opened by one of `ours`:
/// in one of our groups, or in no group with one of ours as its opener (see
/// [`relay_popup_candidate`] for why another group always wins).
fn opened_by_ours(t: &Value, ours: &HashSet<i64>, our_groups: &HashSet<i64>) -> bool {
    let Some(tab_id) = tab_id_of(t) else {
        return false;
    };
    if ours.contains(&tab_id) {
        return false;
    }
    if let Some(source) = tab_source_of(t) {
        return ours.contains(&source);
    }
    match tab_group_of(t) {
        Some(g) => our_groups.contains(&g),
        None => tab_opener_of(t).is_some_and(|o| ours.contains(&o)),
    }
}

/// Whether Chrome tab `chrome_tab_id` was opened by one of `ours` (this
/// session's own created tabs). A sign-in pop-up that appears only after the
/// click returned is attached later, by `tab adopt` or `tab list`, and counts
/// as the session's own only with session-specific provenance:
///
/// - a source the extension recorded decides alone (see [`tab_source_of`]);
/// - another explicit tab group always loses (belongs to another session or
///   the user);
/// - ungrouped tabs require `openerTabId` in `ours`;
/// - tabs in one of `our_groups` pass when `openerTabId` is in `ours`, or
///   (only when the group is not shared with any other session and holds no
///   other tab outside `ours`) via exclusive group membership (Chrome reports
///   the window's front tab as `openerTabId` when a background tab opens a tab
///   in its group).
pub(crate) fn relay_tab_opened_by_ours(
    tabs: &[Value],
    chrome_tab_id: i64,
    ours: &HashSet<i64>,
    group_shared: bool,
) -> bool {
    let our_groups = relay_groups_of(tabs, ours);
    let Some(t) = tabs.iter().find(|t| tab_id_of(t) == Some(chrome_tab_id)) else {
        return false;
    };
    if ours.contains(&chrome_tab_id) {
        return false;
    }
    if let Some(source) = tab_source_of(t) {
        return ours.contains(&source);
    }
    let opened_by_our_tab = tab_opener_of(t).is_some_and(|o| ours.contains(&o));
    match tab_group_of(t) {
        Some(g) if !our_groups.contains(&g) => false,
        None => opened_by_our_tab,
        Some(g) => {
            if opened_by_our_tab {
                return true;
            }
            if group_shared {
                return false;
            }
            tabs.iter().all(|other| {
                tab_group_of(other) != Some(g)
                    || tab_id_of(other) == Some(chrome_tab_id)
                    || tab_id_of(other).is_some_and(|id| ours.contains(&id))
            })
        }
    }
}

/// The color the extension gives an agent group titled `title`
/// (`colorForName` in ab-connect's background.js), so a group this side
/// creates looks like one the extension made.
fn group_color(title: &str) -> &'static str {
    const COLORS: [&str; 9] = [
        "blue", "cyan", "green", "yellow", "orange", "red", "pink", "purple", "grey",
    ];
    let hash = title.encode_utf16().fold(0u32, |h, unit| {
        h.wrapping_mul(31).wrapping_add(u32::from(unit))
    });
    COLORS[hash as usize % COLORS.len()]
}

/// Whether the extension can attach a tab showing `url` (it refuses blank and
/// privileged pages, so a pop-up still on about:blank is waited for).
fn relay_url_is_attachable(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    !url.is_empty()
        && ![
            "chrome:",
            "chrome-extension:",
            "devtools:",
            "chrome-untrusted:",
            "edge:",
            "about:",
        ]
        .iter()
        .any(|s| l.starts_with(s))
}

#[derive(Debug, Clone)]
pub struct PageInfo {
    pub tab_id: u32,
    /// Optional user-assigned label (e.g. "docs", "app"). Set via
    /// `tab new --label <name>` or `tab duplicate --label <name>`. Labels are
    /// agent-assigned and never
    /// auto-generated, never rewritten on navigation, and unique within a
    /// session. Agents use labels instead of `t<N>` for readable multi-tab
    /// workflows.
    pub label: Option<String>,
    pub target_id: String,
    pub session_id: String,
    pub url: String,
    pub title: String,
    pub target_type: String, // "page" or "webview"
}

/// A page named in a side-panel action's `actionContext`. `provenance` says
/// where it came from: `daemonState` is the page this session's tools were
/// pointed at, which is not proof of an effect; `actionReply` is a page the
/// command's own reply named (where a navigation landed, an adopted pop-up, a
/// confirmed tab switch).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActingTarget {
    /// Chrome's own tab id, from a relay session id (`cb-tab-<id>`). Null on
    /// a browser chrome-use launched.
    pub chrome_tab_id: Option<i64>,
    pub tab_ref: String,
    pub target_id: String,
    pub url: String,
    pub title: Option<String>,
    pub provenance: &'static str,
}

impl ActingTarget {
    fn of(page: &PageInfo) -> Self {
        Self {
            chrome_tab_id: relay_chrome_tab_id(&page.session_id),
            tab_ref: format_tab_id(page.tab_id),
            target_id: page.target_id.clone(),
            url: page.url.clone(),
            title: Some(page.title.clone()).filter(|t| !t.is_empty()),
            provenance: "daemonState",
        }
    }
}

/// Canonical string form of a stable tab id: `t1`, `t2`, ... The `t` prefix
/// disambiguates stable ids from positional indices (which the CLI no longer
/// accepts) and matches the `@e<N>` convention used for element refs.
pub fn format_tab_id(tab_id: u32) -> String {
    format!("t{}", tab_id)
}

/// One tab ref held by a session, carried across a reconnect of its browser
/// connection (#473). The Chrome target id is the identity; `tab_id` and
/// `label` are what the agent typed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CarriedTabRef {
    pub tab_id: u32,
    pub label: Option<String>,
    pub target_id: String,
    /// The url the session last knew the tab at. A kept tab whose url differs
    /// on the new connection navigated while the connection was down, so the
    /// element refs taken on it describe a document that is gone.
    pub url: String,
}

/// The session's tab refs just before its browser connection was replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TabRefSnapshot {
    pub tabs: Vec<CarriedTabRef>,
    pub next_tab_id: u32,
    pub active_target_id: Option<String>,
}

impl TabRefSnapshot {
    /// The id of the tab the session was driving, if it had one.
    pub fn active_tab_id(&self) -> Option<u32> {
        let active = self.active_target_id.as_deref()?;
        self.tabs
            .iter()
            .find(|t| t.target_id == active)
            .map(|t| t.tab_id)
    }
}

/// What became of a [`TabRefSnapshot`] on the new connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabRebind {
    /// Refs whose Chrome tab was found again; they keep their id and label.
    pub kept: Vec<u32>,
    /// Refs whose Chrome tab was not among the new connection's tabs.
    pub lost: Vec<CarriedTabRef>,
    /// Tabs the new connection has that the snapshot did not; they get ids
    /// above every id the session has handed out, so no old ref names them.
    pub fresh: Vec<u32>,
    /// Kept tabs whose url is not the one the session last knew: they
    /// navigated while the connection was down. Same tab, different document.
    /// Each with the url it is at now.
    pub navigated: Vec<(u32, String)>,
}

/// Re-bind tab refs after a reconnect by Chrome target id, never by the order
/// the new connection enumerated the tabs in (#473). A relay restart lists the
/// same tabs, possibly in a different order; assigning `t1, t2, ...` in that
/// order swapped refs, so `tab close t2` closed the other tab.
///
/// Pure: rewrites `pages` in place (sorted by tab id) and returns the next free
/// tab id together with what was kept, lost and newly numbered.
pub fn rebind_tab_refs(pages: &mut [PageInfo], snapshot: &TabRefSnapshot) -> (u32, TabRebind) {
    let mut next = snapshot
        .tabs
        .iter()
        .map(|t| t.tab_id.saturating_add(1))
        .chain(std::iter::once(snapshot.next_tab_id))
        .max()
        .unwrap_or(1)
        .max(1);
    let mut rebind = TabRebind::default();
    for page in pages.iter_mut() {
        match snapshot.tabs.iter().find(|t| t.target_id == page.target_id) {
            Some(old) => {
                page.tab_id = old.tab_id;
                page.label = old.label.clone();
                rebind.kept.push(old.tab_id);
                if old.url != page.url {
                    rebind.navigated.push((old.tab_id, page.url.clone()));
                }
            }
            None => {
                page.tab_id = next;
                page.label = None;
                rebind.fresh.push(next);
                next += 1;
            }
        }
    }
    rebind.lost = snapshot
        .tabs
        .iter()
        .filter(|t| !pages.iter().any(|p| p.target_id == t.target_id))
        .cloned()
        .collect();
    pages.sort_by_key(|p| p.tab_id);
    (next, rebind)
}

/// The refusal for a ref whose tab could not be re-identified after a
/// reconnect. It names what happened instead of the generic "not found", so
/// the caller does not retry the same ref or guess another one.
fn lost_tab_ref_message(lost: &CarriedTabRef) -> String {
    let name = match &lost.label {
        Some(label) => format!("{} (`{}`)", format_tab_id(lost.tab_id), label),
        None => format_tab_id(lost.tab_id),
    };
    format!(
        "Tab {name} could not be re-identified when this session's browser reconnected: its \
         Chrome tab (target {}) is not among the session's tabs any more. \
         Refusing to act on it rather than guess; run `chrome-use tab` to list the current tab ids",
        lost.target_id
    )
}

/// The refusal for a label a tab already carries, or that a ref lost on a
/// reconnect still holds (#473). A lost ref keeps its label: giving it to a
/// new tab would make `docs` name a different tab than the agent meant, and
/// two tabs would carry it if the old one came back.
fn label_in_use(
    pages: &[PageInfo],
    lost_tab_refs: &[CarriedTabRef],
    label: &str,
) -> Option<String> {
    if pages.iter().any(|p| p.label.as_deref() == Some(label)) {
        return Some(format!(
            "Label `{}` is already used by another tab; labels must be unique within a session",
            label
        ));
    }
    lost_tab_refs
        .iter()
        .find(|t| t.label.as_deref() == Some(label))
        .map(|lost| {
            format!(
                "Label `{}` still belongs to {}, whose tab could not be re-identified when this \
                 session's browser reconnected; it is kept for that tab \
                 rather than reused. Pick another label",
                label,
                format_tab_id(lost.tab_id)
            )
        })
}

/// A page joining the session whose Chrome tab is a ref lost on a reconnect
/// takes that ref's id and label back, and the ref stops being refused.
fn reclaim_lost_ref_in(lost_tab_refs: &mut Vec<CarriedTabRef>, page: &mut PageInfo) {
    if let Some(index) = lost_tab_refs
        .iter()
        .position(|t| t.target_id == page.target_id)
    {
        let lost = lost_tab_refs.remove(index);
        page.tab_id = lost.tab_id;
        page.label = lost.label;
    }
}

/// Resolve a `TabRef` against the session's tabs. A ref whose tab could not be
/// re-identified after a reconnect is refused with [`lost_tab_ref_message`]
/// (#473); it is never matched to another tab.
fn resolve_tab_ref_in(
    pages: &[PageInfo],
    lost_tab_refs: &[CarriedTabRef],
    tab_ref: &TabRef,
) -> Result<u32, String> {
    match tab_ref {
        TabRef::Id(id) => {
            if pages.iter().any(|p| p.tab_id == *id) {
                Ok(*id)
            } else if let Some(lost) = lost_tab_refs.iter().find(|t| t.tab_id == *id) {
                Err(lost_tab_ref_message(lost))
            } else {
                Err(format!(
                    "Tab {} not found; run `chrome-use tab` to list open tabs",
                    format_tab_id(*id)
                ))
            }
        }
        TabRef::Label(name) => pages
            .iter()
            .find(|p| p.label.as_deref() == Some(name.as_str()))
            .map(|p| p.tab_id)
            .ok_or_else(|| {
                match lost_tab_refs
                    .iter()
                    .find(|t| t.label.as_deref() == Some(name.as_str()))
                {
                    Some(lost) => lost_tab_ref_message(lost),
                    None => format!(
                        "No tab with label `{}`; run `chrome-use tab` to list open tabs",
                        name
                    ),
                }
            }),
    }
}

fn tab_id_at_position_in(pages: &[PageInfo], input: &str) -> Option<Result<u32, String>> {
    let input = input.trim();
    if input.is_empty() || !input.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let found = input
        .parse::<usize>()
        .ok()
        .and_then(|index| pages.get(index))
        .map(|page| page.tab_id);
    Some(found.ok_or_else(|| {
        let ids: Vec<String> = pages.iter().map(|p| format_tab_id(p.tab_id)).collect();
        format!(
            "No tab at position {input}: this session has {} tab(s) ({}), counted from 0 in \
             `chrome-use tab` order. Prefer the stable id, e.g. `tab select {}`",
            pages.len(),
            ids.join(", "),
            ids.first().map(String::as_str).unwrap_or("t1"),
        )
    }))
}

/// A tab reference as parsed from CLI/JSON input. Either a stable id like
/// `t2` or a user-assigned label like `docs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabRef {
    Id(u32),
    Label(String),
}

impl TabRef {
    /// Parse a user-supplied string tab reference. Rejects bare integers
    /// with a teaching error so agents and scripts don't silently confuse
    /// stable ids with positional indices.
    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        if input.is_empty() {
            return Err("Empty tab reference; expected `t<N>` (e.g. `t2`) or a label".to_string());
        }
        if let Some(digits) = input.strip_prefix('t').or_else(|| input.strip_prefix('T')) {
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                let id: u32 = digits.parse().map_err(|_| {
                    format!(
                        "Tab id `{}` out of range; ids are incrementing positive integers",
                        input
                    )
                })?;
                if id == 0 {
                    return Err(format!(
                        "Tab id `{}` is invalid; tab ids start at t1",
                        input
                    ));
                }
                return Ok(TabRef::Id(id));
            }
        }
        if input.chars().all(|c| c.is_ascii_digit()) {
            // `t0` does not exist: ids start at t1.
            let example = if input.trim_start_matches('0').is_empty() {
                "1"
            } else {
                input
            };
            return Err(format!(
                "Expected a tab id like `t{}` or a label; positional integers are not accepted \
                 here (only `tab select <n>` takes a position; run `chrome-use tab` to list \
                 stable tab ids)",
                example
            ));
        }
        if !is_valid_label(input) {
            return Err(format!(
                "Invalid tab label `{}`; labels must start with a letter and contain only \
                 letters, digits, `-`, and `_`",
                input
            ));
        }
        Ok(TabRef::Label(input.to_string()))
    }
}

/// Labels must look like identifiers: start with a letter, contain only
/// letters/digits/dashes/underscores. This keeps them distinguishable from
/// `t<N>` ids at a glance and safe to pass through shells without quoting.
pub fn is_valid_label(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The cleanup detail when the extension may not script the tab's page; the
/// error's next steps key on it (#924).
pub(crate) const CLEANUP_NO_SITE_ACCESS: &str = "the extension lacks site access for this tab";

/// Whether a blocked agent tab may have other extensions' frames removed
/// (`--clear-extension-frames` / `AGENT_BROWSER_CLEAR_EXTENSION_FRAMES`).
/// Off by default: that extension's widget is gone from the page until it
/// adds it again.
pub fn clear_extension_frames_enabled() -> bool {
    FRAME_CLEANUP
        .try_with(|(requested, _)| *requested)
        .unwrap_or_else(|_| {
            std::env::var("AGENT_BROWSER_CLEAR_EXTENSION_FRAMES")
                .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "on" | "yes"))
        })
}

pub(super) type FrameCleanupReceipt = (&'static str, String);

tokio::task_local! {
    static FRAME_CLEANUP: (bool, std::cell::RefCell<Option<FrameCleanupReceipt>>);
}

/// Run a command with its own opt-in and capture any cleanup result, including
/// cleanup inside an internal retry. Commands cannot inherit another's receipt.
pub(super) async fn with_frame_cleanup_receipt<F: Future<Output = Value>>(
    requested: bool,
    run: F,
) -> (Value, Option<FrameCleanupReceipt>) {
    FRAME_CLEANUP
        .scope((requested, Default::default()), async {
            let out = run.await;
            (out, FRAME_CLEANUP.with(|(_, receipt)| receipt.take()))
        })
        .await
}

fn record_frame_cleanup(status: &'static str, detail: &str) {
    let _ = FRAME_CLEANUP.try_with(|(_, receipt)| {
        *receipt.borrow_mut() = Some((status, detail.to_string()));
    });
}

/// The note for what `ABExt.clearExtensionFrames` removed; an error when it
/// removed nothing.
fn extension_frames_note(out: &Value) -> Result<String, String> {
    let removed = out["removed"]
        .as_array()
        .ok_or("the extension did not report which frames were removed")?;
    if removed.is_empty() {
        return Err("no other extension's frame was found in the tab".to_string());
    }
    let mut what: Vec<String> = Vec::new();
    for r in removed {
        let host = r["host"].as_str().unwrap_or("");
        let ext = r["extension"].as_str().unwrap_or("");
        let name = if host.starts_with("com-1password") {
            "1Password".to_string()
        } else if !ext.is_empty() {
            format!("extension {ext}")
        } else {
            host.to_string()
        };
        if !what.contains(&name) {
            what.push(name);
        }
    }
    Ok(format!(
        "removed {} frame(s) another extension kept in this tab ({})",
        removed.len(),
        what.join(", ")
    ))
}

/// Whether the agent should place its tabs in a dedicated agent window instead
/// of the user's active window. **Default: off** — agent tabs open in the
/// window the user is working in, inside the session's own tab group (whose
/// title starts with the chrome-use mark, see `session_title`). A separate window
/// proved hard to use: the user had to go looking for it to watch or take over.
/// Opt in via `AGENT_BROWSER_DEDICATED_WINDOW` set to an on value
/// (`1`/`true`/`on`/`dedicated`) or the `--window dedicated` flag; unset or any
/// off value (`0`/`false`/`off`/`user`/`shared`) keeps the shared window.
pub fn dedicated_window_enabled() -> bool {
    std::env::var("AGENT_BROWSER_DEDICATED_WINDOW")
        .map(|v| {
            matches!(
                v.trim(),
                "1" | "true" | "on" | "yes" | "dedicated" | "separate" | "own"
            )
        })
        .unwrap_or(false)
}

/// Whether the session's tabs stay out of any tab group on the extension
/// relay. **Default: off**, every project has its group. Chrome saves a group
/// that is still open when its window closes, and no extension API can delete
/// one (#692): where an agent's tab is open whenever the user closes Chrome,
/// the group's label stays in their bookmarks bar. Opt in via `--no-tab-group`
/// or `AGENT_BROWSER_NO_TAB_GROUP` set to an on value (`1`/`true`/`on`/`yes`).
/// Whose a tab is does not depend on its group.
pub fn no_tab_group_enabled() -> bool {
    std::env::var("AGENT_BROWSER_NO_TAB_GROUP")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "on" | "yes"))
}

/// The warning on an answer that put a tab in a group although the session
/// asked for none.
pub(crate) const TAB_GROUP_KEPT: &str = "The tab is in the session's tab group: the connected \
     chrome-use extension does not know --no-tab-group (AGENT_BROWSER_NO_TAB_GROUP). Update the \
     extension to keep this session's tabs out of a group.";

/// Whether that happened since the last reply the client read. The daemon runs
/// one command at a time per process.
static PUT_IN_GROUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What the extension answered to a tab asked for with `hint`: one from before
/// the hint ignores it and makes the group.
fn note_tab_group(hint: Option<bool>, answered: Option<bool>) {
    if hint == Some(false) && answered != Some(false) {
        PUT_IN_GROUP.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Put [`TAB_GROUP_KEPT`] on the reply the client reads, once.
pub(crate) fn report_tab_group_kept(response: &mut Value) {
    if PUT_IN_GROUP.swap(false, std::sync::atomic::Ordering::SeqCst) {
        let merged = crate::profiles::merge_warning(response["warning"].as_str(), TAB_GROUP_KEPT);
        response["warning"] = json!(merged);
    }
}

/// Where a relay `open` should load its URL after checking matching tabs.
#[derive(Debug, PartialEq, Eq)]
pub enum RelayOpenTab {
    Navigate,
    Switch(u32),
    Fresh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitUntil {
    Load,
    DomContentLoaded,
    NetworkIdle,
    None,
}

impl WaitUntil {
    pub fn from_str(s: &str) -> Self {
        match s {
            "domcontentloaded" => Self::DomContentLoaded,
            "networkidle" => Self::NetworkIdle,
            "none" => Self::None,
            _ => Self::Load,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::DomContentLoaded => "domcontentloaded",
            Self::NetworkIdle => "networkidle",
            Self::None => "none",
        }
    }
}

pub enum BrowserProcess {
    Chrome(ChromeProcess),
    Lightpanda(LightpandaProcess),
}

impl BrowserProcess {
    pub fn kill(&mut self) {
        match self {
            BrowserProcess::Chrome(p) => p.kill(),
            BrowserProcess::Lightpanda(p) => p.kill(),
        }
    }

    /// Whether this browser was spawned with no window (`--headless` in its
    /// real argv; Lightpanda never has one).
    pub fn spawned_headless(&self) -> bool {
        match self {
            BrowserProcess::Chrome(p) => p.headless,
            BrowserProcess::Lightpanda(_) => true,
        }
    }

    pub fn wait_or_kill(&mut self, timeout: std::time::Duration) {
        match self {
            BrowserProcess::Chrome(p) => p.wait_or_kill(timeout),
            BrowserProcess::Lightpanda(p) => p.kill(),
        }
    }

    /// Non-blocking check whether the browser process has exited.
    pub fn has_exited(&mut self) -> bool {
        match self {
            BrowserProcess::Chrome(p) => p.has_exited(),
            BrowserProcess::Lightpanda(_) => false,
        }
    }
}

pub struct BrowserManager {
    pub client: Arc<CdpClient>,
    browser_process: Option<BrowserProcess>,
    ws_url: String,
    pages: Vec<PageInfo>,
    active_page_index: usize,
    default_timeout_ms: u64,
    /// Stored download path from launch options, re-applied to new contexts (e.g., recording)
    pub download_path: Option<String>,
    /// Whether to ignore HTTPS certificate errors, re-applied to new contexts (e.g., recording)
    pub ignore_https_errors: bool,
    /// The daemon has session setup (UA, init scripts, headers, routes, proxy
    /// credentials) that a new tab must get before its first document, so
    /// `navigate` keeps a blank tab first instead of opening one at the URL.
    /// Set by the daemon before it navigates.
    pub setup_pending: bool,
    /// The blank tab `open_first_tab` created on connect, while nothing has
    /// navigated it: the first `open` replaces it with a tab at the URL.
    connect_scratch: Option<String>,
    /// Origins visited during this session, used by save_state to collect cross-origin localStorage.
    visited_origins: HashSet<String>,
    /// Target IDs of tabs THIS session created via `Target.createTarget`. When
    /// connected to the user's real Chrome (not a launched browser), these are
    /// closed on `close()` so the session's tabs don't pile up in the user's
    /// browser after it ends. Only ever holds tabs we created — never the user's
    /// existing tabs or other sessions' tabs — so closing them is always safe.
    created_targets: HashSet<String>,
    /// Target IDs of PRE-EXISTING tabs this session explicitly `adopt`ed (the
    /// user's own, or another session's). These ARE owned for command resolution
    /// (the user asked us to drive them), but unlike `created_targets` they are
    /// NEVER auto-closed on `close()` — they belong to the user. Kept separate so
    /// the "made by us, safe to close" invariant of `created_targets` holds.
    adopted_targets: HashSet<String>,
    /// Relay-scoped tabs that were already in the session's group when this
    /// daemon connected and that it has no record of creating. Never adopted
    /// implicitly (see [`register_scoped_target_ownership`]).
    foreign_at_connect: HashSet<String>,
    /// Created tabs that `tab new <url>` opened for a page. They are never
    /// the leftover blank scratch, even while a slow first load still shows
    /// the tab's initial `about:blank`.
    requested_page_targets: HashSet<String>,
    /// Tabs this session took with `--force` that it did not own (the user's,
    /// or another session's), with what they were when taken. Also in
    /// `adopted_targets` (drive rights only): `close` never closes them, and
    /// releases its debugger hold on them instead (see
    /// [`BrowserManager::release_forced_targets`]).
    forced_targets: HashMap<String, ForcedRecord>,
    /// Tabs this session explicitly exempted from auto-close via `keep` /
    /// `done --keep` (`unown_target`). Re-adopting one grants drive access only
    /// and never restores deletion rights; only `keep --release` (`reown_target`)
    /// clears this.
    kept_targets: HashSet<String>,
    /// Chrome tab ids (relay `cb-tab-<id>`) of created tabs that left `pages`
    /// while still owned (the relay said their tab was gone). `close` reads
    /// them back by exact tab id instead of reporting them unverified.
    dropped_chrome_tabs: HashMap<String, i64>,
    /// The Chrome tab ids last written to the session's ownership record
    /// (#899), so [`BrowserManager::sync_persisted_chrome_tabs`] writes only
    /// when what the session knows has changed.
    persisted_chrome_tabs: std::sync::Mutex<HashMap<String, i64>>,
    /// The adoptions last written to the session's adoption record.
    persisted_adopted: std::sync::Mutex<PersistedAdoptions>,
    /// The `adopted_targets` taken by name (`tab adopt`, `--force`). They
    /// stay adopted even when the session later takes over the record of the
    /// session that opened them (#993).
    named_adoptions: HashSet<String>,
    /// Tabs that left `pages` while the session still owned or drove them, as
    /// last seen, so `close` can say which they were (#993).
    dropped_tabs: HashMap<String, DroppedTab>,
    /// Tabs an earlier close of this session asked Chrome to close without
    /// getting it confirmed. Found gone by the retry, they count as closed by
    /// the session, not as gone before it (#993).
    close_sent: HashSet<String>,
    /// The session's *intended* active tab, pinned by stable target_id rather
    /// than the fragile `active_page_index`. Set on every explicit open / tab new
    /// / tab switch. `active_session_id` resolves through this so a foreign tab
    /// opening (passive discovery), a tab closing, or list reordering can't drift
    /// the session's commands onto the wrong page — the wrong-origin-fetch hazard
    /// in the dogfood reports. Falls back to the index if the pinned tab is gone.
    active_target_id: Option<String>,
    /// Per-target count of CONSECUTIVE `resync_targets` snapshots in which an
    /// owned tab was missing from `Target.getTargets`. Over the relay a single
    /// snapshot routinely omits live tabs (multi-agent churn, a cross-process nav
    /// briefly dropping the target), so we must not prune on one miss — that lost
    /// the tab the agent was driving. A tab is removed only after it's been absent
    /// for `RELAY_PRUNE_MISSES` consecutive snapshots and at least three seconds; any snapshot that includes
    /// it resets the counter. Keyed by stable target_id.
    relay_target_misses: HashMap<String, (u32, std::time::Instant)>,
    // Display-only replacements. Routing and deletion still use the original
    // session until the scoped relay actually announces the new page.
    listing_aliases: HashMap<String, (String, bool)>,
    /// Whether the relay accepted this session's group announcement and is
    /// therefore scoping `Target.getTargets` to our own tab group (issue #40).
    /// When true the daemon can safely adopt new targets again (follow-popup,
    /// cross-session adopt) — the relay has already filtered out foreign tabs.
    /// When false (launch-on-real-CDP, or an older relay that didn't answer the
    /// announce) the daemon keeps strict daemon-side isolation.
    relay_scoped: bool,
    next_tab_id: u32,
    /// Tab refs this session held before its browser connection was
    /// re-established whose Chrome tab could not be found again (#473). A ref
    /// listed here is refused with an error naming that, never reassigned.
    lost_tab_refs: Vec<CarriedTabRef>,
    /// Whether to enable the CDP `Runtime` domain (console / error / exception capture).
    /// OFF by default for stealth: a live `Runtime.enable` is a detectable CDP signal
    /// (the patchright / rebrowser "runtime leak") — even when attached to the user's
    /// real Chrome. Opt in via `AGENT_BROWSER_CAPTURE_CONSOLE=1` when you need the
    /// `console` / `errors` commands to return page output.
    pub capture_console: bool,
}

/// Result of delivering files to a page. A zero/unknown live input count is not
/// a failure: React dropzones commonly consume the FileList and clear or replace
/// the input synchronously from their change handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadOutcome {
    pub attached_count: Option<u64>,
    pub warning: Option<String>,
    /// How the bytes reached the page when they were streamed over the relay
    /// (`None` when Chrome read the file itself via `DOM.setFileInputFiles`).
    pub delivery: Option<Value>,
}

/// Only Chrome's explicit file-input permission denial authorizes a second
/// delivery path. Error prose can quote filenames containing the same words.
fn file_input_permission_denied(error: &str) -> bool {
    let Some(raw) = error.strip_prefix("CDP error (DOM.setFileInputFiles): ") else {
        return false;
    };
    if raw == "Not allowed" {
        return true;
    }
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    value.get("code").and_then(Value::as_i64) == Some(-32000)
        && value.get("message").and_then(Value::as_str) == Some("Not allowed")
}

/// Whether console/error capture (and thus `Runtime.enable`) is opted into for this
/// daemon. Defaults to `false` so the common automation path leaves no Runtime-domain
/// fingerprint. Set `AGENT_BROWSER_CAPTURE_CONSOLE=1` (or `true`) to turn it on.
pub fn console_capture_enabled() -> bool {
    std::env::var("AGENT_BROWSER_CAPTURE_CONSOLE")
        .ok()
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

const LIGHTPANDA_CDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an existing tab gets to answer before `connect` skips it as hung.
const ADOPT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const LIGHTPANDA_CDP_CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const LIGHTPANDA_TARGET_INIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Outcome of a single `Browser.getVersion` liveness probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivenessProbe {
    /// Chrome answered — the connection is definitely alive.
    Responded,
    /// The CDP transport errored (WebSocket closed/reset) — the socket is gone.
    TransportError,
    /// The probe timed out with no response.
    TimedOut,
}

/// Decide whether a CDP connection should be considered alive from one probe.
///
/// The subtle case is [`LivenessProbe::TimedOut`]. For a browser we launched
/// ourselves (`is_external_attach == false`) a hung CDP socket is a real
/// problem and the daemon should reconnect. But for an *externally attached*
/// browser — the stealth fork's default, where we attach to the user's real
/// Chrome — a slow/no response is almost always Chrome being briefly busy or,
/// critically, showing the Chrome 136+ "Allow remote debugging?" consent modal,
/// which blocks CDP responses until the user clicks Allow.
///
/// Treating that timeout as "dead" tears down the already-consented connection
/// and forces a reconnect, which re-pops the consent prompt; repeated on every
/// command it produces an endless prompt loop and a connection storm that can
/// freeze Chrome. So for external attaches we keep the connection alive on
/// timeout. A genuinely dead external socket instead surfaces as
/// [`LivenessProbe::TransportError`] (and Chrome being closed by the user is a
/// transport error, not a timeout), so zombie-socket detection is preserved.
fn connection_alive_from_probe(probe: LivenessProbe, is_external_attach: bool) -> bool {
    match probe {
        LivenessProbe::Responded => true,
        LivenessProbe::TransportError => false,
        LivenessProbe::TimedOut => is_external_attach,
    }
}

/// Another live session's tab is in front of the window an activation would
/// change (#385): bringing ours forward hides theirs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForegroundConflict {
    pub owner: String,
    pub title: String,
}

impl ForegroundConflict {
    /// The warning when `--force` activated anyway.
    pub fn warning(&self) -> String {
        foreground_conflict_warning(&self.owner, &self.title)
    }

    /// Why an activation without `--force` was refused, and what to do
    /// instead.
    pub fn refusal(&self) -> String {
        foreground_conflict_refusal(&self.owner, &self.title)
    }
}

/// The error for an activation refused because it would hide another
/// session's tab. Agents reached for `--activate` because a click on their
/// background tab "did nothing"; the click had been delivered and the result
/// was only late, so the right move is to wait and re-read.
pub(crate) fn foreground_conflict_refusal(owner: &str, title: &str) -> String {
    let what = if title.is_empty() {
        "a tab".to_string()
    } else {
        format!("a tab (\"{title}\")")
    };
    format!(
        "foreground_in_use: not bringing this tab forward. Session '{owner}' has {what} in \
         front of the same window, and activating yours would hide it, so that session's \
         clicks could start doing nothing. Your tab does not need to be in front to be \
         driven: clicks and typing reach a background tab, and its results just arrive later \
         (a hidden page runs timers about once a second). Wait for the result \
         (`wait --text <expected>`) and `snapshot -i` before repeating anything. If this \
         page really ignores input while hidden, hand the step to the user. Do not override \
         this refusal: session '{owner}' is another agent's work in progress."
    )
}

/// The warning for an activation that hid another session's tab (#385).
pub(crate) fn foreground_conflict_warning(owner: &str, title: &str) -> String {
    let what = if title.is_empty() {
        "its tab".to_string()
    } else {
        format!("its tab \"{title}\"")
    };
    format!(
        "bringing this tab forward hid session '{owner}''s tab in the same window ({what}). \
         A hidden page can ignore clicks, so that session may now see actions do nothing. \
         Use a separate window per session where you need --activate."
    )
}

impl BrowserManager {
    pub async fn launch(options: LaunchOptions, engine: Option<&str>) -> Result<Self, String> {
        if let Some(refusal) = UNIT_TEST_LAUNCH_REFUSAL {
            return Err(refusal.to_string());
        }
        let engine = engine.unwrap_or("chrome");

        match engine {
            "chrome" => {
                validate_launch_options(
                    options.extensions.as_deref(),
                    false,
                    options.profile.as_deref(),
                    options.storage_state.as_deref(),
                    options.allow_file_access,
                    options.executable_path.as_deref(),
                )?;
            }
            "lightpanda" => {
                validate_lightpanda_options(&options)?;
            }
            _ => {
                return Err(format!(
                    "Unknown engine '{}'. Supported engines: chrome, lightpanda",
                    engine
                ));
            }
        }

        let ignore_https_errors = options.ignore_https_errors;
        let user_agent = options.user_agent.clone();
        let color_scheme = options.color_scheme.clone();
        let download_path = options.download_path.clone();
        // What the window will really be, not what was asked for: the
        // `headless` option is ignored unless AGENT_BROWSER_ALLOW_HEADLESS=1.
        let headless = engine == "lightpanda" || launches_headless(&options);

        let (ws_url, process) = match engine {
            "lightpanda" => {
                let lp_options = LightpandaLaunchOptions {
                    executable_path: options.executable_path.clone(),
                    proxy: options.proxy.clone(),
                    port: None,
                };
                let lp = launch_lightpanda(&lp_options).await?;
                let url = lp.ws_url.clone();
                (url, BrowserProcess::Lightpanda(lp))
            }
            _ => {
                let chrome = tokio::task::spawn_blocking(move || launch_chrome(&options))
                    .await
                    .map_err(|e| format!("Chrome launch task failed: {}", e))??;
                let url = chrome.ws_url.clone();
                (url, BrowserProcess::Chrome(chrome))
            }
        };

        // A launched browser carries a debug port → it's the other path that can
        // pop Chrome's consent modal; record it for #31 diagnosis.
        crate::connect::log_connect_mode(
            &ws_url,
            true,
            DAEMON_SESSION
                .get()
                .map(String::as_str)
                .unwrap_or("default"),
            Some(headless),
        );
        let manager = if engine == "lightpanda" {
            initialize_lightpanda_manager(ws_url, process).await?
        } else {
            let client = Arc::new(CdpClient::connect(&ws_url).await?);
            let mut manager = Self {
                setup_pending: true,
                connect_scratch: None,
                client,
                browser_process: Some(process),
                ws_url,
                pages: Vec::new(),
                active_page_index: 0,
                default_timeout_ms: 25_000,
                download_path: download_path.clone(),
                ignore_https_errors,
                visited_origins: HashSet::new(),
                created_targets: HashSet::new(),
                adopted_targets: HashSet::new(),
                foreign_at_connect: HashSet::new(),
                requested_page_targets: HashSet::new(),
                forced_targets: HashMap::new(),
                kept_targets: HashSet::new(),
                dropped_chrome_tabs: HashMap::new(),
                persisted_chrome_tabs: Default::default(),
                persisted_adopted: Default::default(),
                named_adoptions: HashSet::new(),
                dropped_tabs: HashMap::new(),
                close_sent: HashSet::new(),
                active_target_id: None,
                relay_target_misses: HashMap::new(),
                listing_aliases: HashMap::new(),
                relay_scoped: false,
                next_tab_id: 1,
                lost_tab_refs: Vec::new(),
                capture_console: console_capture_enabled(),
            };
            manager.discover_and_attach_targets().await?;
            manager
        };

        let session_id = manager.active_session_id()?.to_string();

        if ignore_https_errors {
            let _ = manager
                .client
                .send_command(
                    "Security.setIgnoreCertificateErrors",
                    Some(json!({ "ignore": true })),
                    Some(&session_id),
                )
                .await;
        }

        if let Some(ref ua) = user_agent {
            let _ = super::stealth::set_user_agent_override(&manager.client, &session_id, ua).await;
        }

        if let Some(ref scheme) = color_scheme {
            let _ = manager
                .client
                .send_command(
                    "Emulation.setEmulatedMedia",
                    Some(json!({ "features": [{ "name": "prefers-color-scheme", "value": scheme }] })),
                    Some(&session_id),
                )
                .await;
        }

        if let Some(ref path) = download_path {
            let _ = manager
                .client
                .send_command(
                    "Browser.setDownloadBehavior",
                    Some(json!({ "behavior": "allow", "downloadPath": path })),
                    None,
                )
                .await;
        }

        Ok(manager)
    }

    pub async fn connect_cdp(url: &str) -> Result<Self, String> {
        Self::connect_cdp_inner(url, false, None, false, None).await
    }

    /// Bound only the WebSocket handshake. Once connected, page setup and
    /// cleanup must finish under their own budgets.
    pub(crate) async fn connect_relay_until(
        url: &str,
        deadline: std::time::Instant,
    ) -> Result<Self, String> {
        Self::connect_cdp_inner(url, false, None, false, Some(deadline)).await
    }

    /// Inventory-only connection: no discovery, attachments, page creation or
    /// initialization. The relay must also suppress its reconnect replay.
    pub async fn connect_cdp_for_inventory(url: &str) -> Result<Self, String> {
        Self::connect_cdp_inner(
            url,
            false,
            Some(vec![("x-chrome-use-diagnostic".into(), "1".into())]),
            true,
            None,
        )
        .await
    }

    /// Connect to a provider CDP proxy where the WebSocket IS the page session.
    /// Skips browser-level Target.* commands that most proxies don't support.
    pub async fn connect_cdp_direct(url: &str) -> Result<Self, String> {
        Self::connect_cdp_inner(url, true, None, false, None).await
    }

    pub async fn connect_cdp_with_headers(
        url: &str,
        headers: Option<Vec<(String, String)>>,
    ) -> Result<Self, String> {
        Self::connect_cdp_inner(url, false, headers, false, None).await
    }

    async fn connect_cdp_inner(
        url: &str,
        direct_page: bool,
        headers: Option<Vec<(String, String)>>,
        inventory_only: bool,
        handshake_deadline: Option<std::time::Instant>,
    ) -> Result<Self, String> {
        let ws_url = resolve_cdp_url(url).await?;
        // Record the transport so a reappearing "Allow remote debugging?" modal
        // can be traced to a raw-port attach vs the consent-free relay (#31).
        crate::connect::log_connect_mode(
            &ws_url,
            false,
            DAEMON_SESSION
                .get()
                .map(String::as_str)
                .unwrap_or("default"),
            None,
        );
        let handshake = CdpClient::connect_with_headers(&ws_url, headers);
        let client = Arc::new(match handshake_deadline {
            Some(deadline) => tokio::time::timeout_at(deadline.into(), handshake)
                .await
                .map_err(|_| "Relay WebSocket handshake timed out")??,
            None => handshake.await?,
        });
        let created_targets: HashSet<String> = DAEMON_SESSION
            .get()
            .map(|session| crate::connection::read_created_targets(session, &ws_url))
            .unwrap_or_default();
        // The Chrome tab ids the record kept for those targets (#899): a tab
        // closed while no daemon ran has no page here, and only its last tab
        // id lets `close` confirm it gone. Seeded before any early return, so
        // an inventory connection (`close --forget-untracked`) does not take
        // a tab with a known id for one without.
        let recorded_tabs: HashMap<String, i64> = DAEMON_SESSION
            .get()
            .map(|session| crate::connection::created_target_chrome_tabs(session, &ws_url))
            .unwrap_or_default()
            .into_iter()
            .filter(|(target, _)| created_targets.contains(target))
            .collect();
        let mut manager = Self {
            setup_pending: true,
            connect_scratch: None,
            client,
            browser_process: None,
            ws_url: ws_url.clone(),
            pages: Vec::new(),
            active_page_index: 0,
            default_timeout_ms: 25_000,
            download_path: None,
            ignore_https_errors: false,
            visited_origins: HashSet::new(),
            created_targets,
            adopted_targets: HashSet::new(),
            foreign_at_connect: HashSet::new(),
            requested_page_targets: HashSet::new(),
            forced_targets: HashMap::new(),
            kept_targets: HashSet::new(),
            dropped_chrome_tabs: recorded_tabs.clone(),
            persisted_chrome_tabs: std::sync::Mutex::new(recorded_tabs),
            persisted_adopted: Default::default(),
            named_adoptions: HashSet::new(),
            dropped_tabs: HashMap::new(),
            close_sent: HashSet::new(),
            active_target_id: None,
            relay_target_misses: HashMap::new(),
            listing_aliases: HashMap::new(),
            relay_scoped: false,
            next_tab_id: 1,
            lost_tab_refs: Vec::new(),
            capture_console: console_capture_enabled(),
        };

        if inventory_only {
            return Ok(manager);
        }

        // First tabs a failed connection could not record (#486) are this
        // session's: count them as created again, and save them if possible.
        let unsaved = first_tab::unsaved_for(&ws_url);
        if !unsaved.is_empty() {
            manager.created_targets.extend(unsaved.iter().cloned());
            if manager.persist_created_targets().is_ok() {
                first_tab::release_unsaved(&ws_url, &unsaved);
            }
        }
        // And the Chrome tab ids their cleanup learned, for `close`.
        for (target, tab) in first_tab::tab_ids_for(&ws_url) {
            if manager.created_targets.contains(&target) {
                manager.dropped_chrome_tabs.entry(target).or_insert(tab);
            }
        }

        if direct_page {
            manager.adopted_targets.insert("provider-page".to_string());
            let tab_id = manager.assign_tab_id();
            manager.pages.push(PageInfo {
                tab_id,
                label: None,
                target_id: "provider-page".to_string(),
                session_id: String::new(),
                url: String::new(),
                title: String::new(),
                target_type: "page".to_string(),
            });
            manager.active_page_index = 0;
            manager.pin_active_target();
            manager.enable_domains_direct().await?;
        } else {
            manager.discover_and_attach_targets().await?;
        }
        Ok(manager)
    }

    pub async fn connect_auto() -> Result<Self, String> {
        let ws_url = auto_connect_cdp().await?;
        Self::connect_cdp(&ws_url).await
    }

    /// Page targets to adopt, merging several `Target.getTargets` snapshots over
    /// the extension relay. A single relay snapshot is flaky on a busy real Chrome
    /// — it can omit live tabs (a different window's set, or a partial list; issue
    /// #31) — so a tab the daemon should adopt would silently vanish (e.g. after a
    /// daemon restart the page being driven disappeared from the tab list). Taking
    /// the union of a few snapshots makes adoption resilient to a transient miss.
    /// Off the relay (a browser we launched) one snapshot is authoritative.
    async fn collect_page_targets(&self) -> Result<Vec<TargetInfo>, String> {
        let rounds = if crate::connect::relay_url().is_some() {
            3
        } else {
            1
        };
        let mut by_id: HashMap<String, TargetInfo> = HashMap::new();
        let mut any_ok = false;
        for i in 0..rounds {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            match self
                .client
                .send_command_typed::<_, GetTargetsResult>("Target.getTargets", &json!({}), None)
                .await
            {
                Ok(result) => {
                    any_ok = true;
                    for t in result.target_infos.into_iter().filter(should_track_target) {
                        by_id.entry(t.target_id.clone()).or_insert(t);
                    }
                }
                Err(e) if i == rounds - 1 && !any_ok => return Err(e),
                Err(_) => {}
            }
        }
        // The relay files a tab under its Chrome group's title when it
        // re-attaches one, and an ended session's tabs left their group
        // (#692): find the tabs this session records, taken over from it,
        // in the unscoped list. Only recorded ones; attaching re-files them
        // under this session's group.
        if rounds > 1 && self.created_targets.iter().any(|t| !by_id.contains_key(t)) {
            if let Ok(all) = self
                .client
                .send_command_typed::<_, GetTargetsResult>(
                    "ABRelay.getAllTargets",
                    &json!({}),
                    None,
                )
                .await
            {
                for t in all.target_infos.into_iter().filter(should_track_target) {
                    if self.created_targets.contains(&t.target_id) {
                        by_id.entry(t.target_id.clone()).or_insert(t);
                    }
                }
            }
        }
        let live = self.live_relay_targets(by_id.into_values().collect()).await;
        Ok(self.without_leased_elsewhere(live))
    }

    /// Sessions of one project share its tab group, so the relay lists each
    /// of them the others' tabs too, and the tabs they left for the user. A tab another session opened is
    /// its lease while that session is at work (see
    /// [`crate::group_lifecycle::lease_held`]): leave it to that session. A tab
    /// of a session that has ended is free to take over.
    fn without_leased_elsewhere(&self, targets: Vec<TargetInfo>) -> Vec<TargetInfo> {
        if !self.via_relay() {
            return targets;
        }
        let others = crate::connection::created_targets_by_other_sessions(&self.session_name());
        // A tab left for the user is theirs, even though the relay still
        // files it under the group it left.
        let kept = crate::group_lifecycle::kept_targets();
        if others.is_empty() && kept.is_empty() {
            return targets;
        }
        let mut live: HashMap<&str, bool> = HashMap::new();
        targets
            .into_iter()
            .filter(|t| !kept.contains(&t.target_id) || self.created_targets.contains(&t.target_id))
            .filter(|t| match others.get(&t.target_id) {
                // A tab this session created stays its own, even if a record
                // another session left behind still names it.
                _ if self.created_targets.contains(&t.target_id) => true,
                Some(session) => !*live
                    .entry(session.as_str())
                    .or_insert_with(|| crate::group_lifecycle::lease_held(session)),
                None => true,
            })
            .collect()
    }

    /// Over the relay, only the targets that can be confirmed live: the
    /// relay's list is the host's record, which older extensions leave dead
    /// tabs in (#519). Anything else is returned as read.
    async fn live_relay_targets(&self, targets: Vec<TargetInfo>) -> Vec<TargetInfo> {
        if !self.via_relay() {
            return targets;
        }
        super::relay_targets::confirm_live(&self.client, targets).await
    }

    /// Every tab the relay knows, UNSCOPED (ignores group scoping) — for explicit
    /// cross-group adoption (`chrome-use adopt`). Falls back to the scoped
    /// `collect_page_targets` on a relay/browser that doesn't support the
    /// unscoped query. Retries a few times over the relay (discovery is eventual).
    async fn collect_all_targets(&self) -> Result<Vec<TargetInfo>, String> {
        if !self.via_relay() {
            return self.collect_page_targets().await;
        }
        let rounds = if crate::connect::relay_url().is_some() {
            3
        } else {
            1
        };
        let mut by_id: HashMap<String, TargetInfo> = HashMap::new();
        let mut any_ok = false;
        for i in 0..rounds {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if let Ok(result) = self
                .client
                .send_command_typed::<_, GetTargetsResult>(
                    "ABRelay.getAllTargets",
                    &json!({}),
                    None,
                )
                .await
            {
                any_ok = true;
                for t in result.target_infos.into_iter().filter(should_track_target) {
                    by_id.entry(t.target_id.clone()).or_insert(t);
                }
            }
        }
        if any_ok {
            Ok(self.live_relay_targets(by_id.into_values().collect()).await)
        } else {
            // Older relay without ABRelay.getAllTargets → best-effort scoped list.
            self.collect_page_targets().await
        }
    }

    /// Adopt a specific pre-existing tab matched by `spec` (a relay handle,
    /// a known `targetId`, or a case-insensitive substring of the URL) WITHOUT opening
    /// a new tab — for `chrome-use adopt`. Attaches it (the relay tags it into our
    /// group), tracks + pins it. Errors if nothing matches (never creates a tab).
    async fn adopt_existing_target(&mut self, spec: &str) -> Result<(), String> {
        // `chrome-tab:<id>` from `tab list --all`: attach exactly that Chrome
        // tab, never a URL match.
        if let Some(chrome_tab_id) = parse_chrome_tab_handle(spec) {
            let target = self.attach_chrome_tab_by_id(chrome_tab_id).await?;
            self.adopt_target_info(target.clone()).await?;
            self.claim_if_opened_by_own_tab(&target).await;
            return Ok(());
        }
        let all = self.collect_all_targets().await?;
        let via_relay = self.via_relay();
        let target = match all.iter().find(|t| t.target_id == spec) {
            Some(t) => t.clone(),
            // On the relay, match URLs only against what Chrome reports for its
            // tabs now. The relay's target list keeps the url each tab had when
            // it was attached, so a tab that has since navigated elsewhere still
            // "matched", and `adopt <baijiahao url>` took an unrelated
            // xiaohongshu tab (#357). The extension resolves the spec against
            // live chrome.tabs metadata and attaches only that one tab — which
            // also covers user tabs we never attached (no debugger banner).
            None if via_relay => self.adopt_by_url_on_demand(spec).await?,
            None => match all.iter().find(|t| url_matches_adopt_spec(&t.url, spec)) {
                Some(t) => t.clone(),
                None => {
                    return Err(format!(
                        "No open tab matching {spec:?}; run `tab list` for available targets"
                    ))
                }
            },
        };
        self.adopt_target_info(target.clone()).await?;
        self.claim_if_opened_by_own_tab(&target).await;
        Ok(())
    }

    /// Adopt only the tab an exact handle names: a `chrome-tab:<id>` (relay)
    /// or a targetId. Never a URL substring: `--force` acts on tabs the
    /// session does not own, so a fragment that matched the wrong tab of the
    /// user's would be the worst possible guess.
    async fn adopt_exact_handle(&mut self, spec: &str) -> Result<(), String> {
        if let Some(chrome_tab_id) = parse_chrome_tab_handle(spec) {
            let target = self.attach_chrome_tab_by_id(chrome_tab_id).await?;
            return self.adopt_target_info(target).await;
        }
        let all = self.collect_all_targets().await?;
        let Some(target) = all.into_iter().find(|t| t.target_id == spec) else {
            let relay_hint = if self.via_relay() {
                " Over the relay a tab the extension has not attached is named `chrome-tab:<id>`."
            } else {
                ""
            };
            return Err(format!(
                "No tab with the handle `{spec}`. `--force` takes an exact handle from \
                 `chrome-use tab list --all` (a targetId, a `chrome-tab:<id>` or a `t<N>`), never \
                 a URL fragment, so it cannot act on the wrong tab.{relay_hint}"
            ));
        };
        self.adopt_target_info(target).await
    }

    /// Attach one Chrome tab by its tab id through the extension
    /// (`ABExt.attachTabById`, ab-connect 0.5.30+), without activating it.
    async fn attach_chrome_tab_by_id(&self, chrome_tab_id: i64) -> Result<TargetInfo, String> {
        let handle = chrome_tab_handle(chrome_tab_id);
        if !self.via_relay() {
            return Err(format!(
                "`{handle}` is a relay handle (a Chrome tab id), and this session is on a direct \
                 CDP connection, where `tab list --all` names each tab by its targetId"
            ));
        }
        let capable = self
            .relay_capabilities()
            .await
            .iter()
            .any(|c| c == ATTACH_TAB_BY_ID_CAPABILITY);
        if !capable {
            return Err(format!(
                "acting on `{handle}` needs ab-connect {ATTACH_BY_ID_MIN_EXTENSION_VERSION} or \
                 newer, which attaches a tab by its Chrome tab id; update the extension from \
                 chrome://extensions (nothing was attached)"
            ));
        }
        let resp: Value = self
            .client
            .send_command_typed(
                "ABExt.attachTabById",
                &json!({ "chromeTabId": chrome_tab_id, "allowBlank": true }),
                None,
            )
            .await
            .map_err(|e| format!("could not attach `{handle}`: {e}"))?;
        let url = resp
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if resp.get("attached").and_then(Value::as_bool) != Some(true) {
            if url == "about:blank" {
                // An older extension refuses every blank tab, also one it
                // already holds: take that one by the target it reports.
                if let Some(target_id) = self.held_target_of_chrome_tab(chrome_tab_id).await {
                    return Ok(TargetInfo {
                        target_id,
                        target_type: "page".to_string(),
                        title: String::new(),
                        url,
                        attached: Some(true),
                        browser_context_id: None,
                        opener_id: None,
                    });
                }
                return Err(format!(
                    "`{handle}` was not attached: it is a blank tab, which needs ab-connect \
                     {ATTACH_BLANK_MIN_EXTENSION_VERSION} or newer; update the extension from \
                     chrome://extensions, or close the tab in Chrome"
                ));
            }
            return Err(format!(
                "`{handle}` was not attached: Chrome does not let an extension drive that page \
                 ({url}), or it has not loaded yet"
            ));
        }
        let target_id = resp
            .get("targetId")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| format!("the extension attached `{handle}` but named no target"))?;
        Ok(TargetInfo {
            target_id: target_id.to_string(),
            target_type: "page".to_string(),
            title: resp
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            url,
            attached: Some(true),
            browser_context_id: None,
            opener_id: None,
        })
    }

    /// The target the extension holds for Chrome tab `chrome_tab_id`, if any.
    async fn held_target_of_chrome_tab(&self, chrome_tab_id: i64) -> Option<String> {
        let state = self
            .client
            .send_command("ABExt.state", None, None)
            .await
            .ok()?;
        state
            .get("attachedTargets")?
            .as_array()?
            .iter()
            .find(|t| t.get("tabId").and_then(Value::as_i64) == Some(chrome_tab_id))?
            .get("targetId")?
            .as_str()
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    }

    /// Attach `target`, track it as adopted (never created) and pin it.
    /// Every caller was given the tab by name, so it is one of
    /// `named_adoptions` unless the session created it.
    async fn adopt_target_info(&mut self, target: TargetInfo) -> Result<(), String> {
        let attach: AttachToTargetResult = self
            .client
            .send_command_typed(
                "Target.attachToTarget",
                &AttachToTargetParams {
                    target_id: target.target_id.clone(),
                    flatten: true,
                },
                None,
            )
            .await?;
        if let Some(index) = self
            .pages
            .iter()
            .position(|page| page.target_id == target.target_id)
        {
            if let Some(page) = self.pages.get_mut(index) {
                page.session_id = attach.session_id;
                page.url = target.url;
                page.title = sanitize_title(&target.title);
            }
            if !self.created_targets.contains(&target.target_id) {
                self.named_adoptions.insert(target.target_id.clone());
                self.adopted_targets.insert(target.target_id);
            }
            self.active_page_index = index;
            self.pin_active_target();
            return Ok(());
        }
        let tab_id = self.assign_tab_id();
        let mut page = PageInfo {
            tab_id,
            label: None,
            target_id: target.target_id.clone(),
            session_id: attach.session_id.clone(),
            url: target.url.clone(),
            title: sanitize_title(&target.title),
            target_type: target.target_type.clone(),
        };
        self.reclaim_lost_ref(&mut page);
        self.pages.push(page);
        // Mark as owned-for-resolution so the pinned tab resolves in
        // strict_session_index — but via adopted_targets (NOT created_targets),
        // so close() never auto-closes the user's tab.
        if !self.created_targets.contains(&target.target_id) {
            self.named_adoptions.insert(target.target_id.clone());
        }
        self.adopted_targets.insert(target.target_id.clone());
        self.active_page_index = self.pages.len() - 1;
        self.pin_active_target();
        Ok(())
    }

    fn is_kept_target(&self, target_id: &str) -> bool {
        self.kept_targets.contains(target_id)
            || DAEMON_SESSION
                .get()
                .is_some_and(|s| crate::connection::read_kept_tabs(s).contains_key(target_id))
            || (self.via_relay() && crate::group_lifecycle::kept_targets().contains(target_id))
    }

    fn is_leased_by_other_session(&self, target_id: &str) -> bool {
        if !self.via_relay() {
            return false;
        }
        let others = crate::connection::created_targets_by_other_sessions(&self.session_name());
        others
            .get(target_id)
            .is_some_and(|other| crate::group_lifecycle::lease_held(other))
    }

    /// Make `target`, a tab this session just attached (`tab adopt`, `tab
    /// list` or a new-target event), the session's own (created) when one of
    /// the session's own tabs opened it: a sign-in or OAuth pop-up that
    /// appeared only after the click returned, so the click's own pop-up check
    /// never saw it. Such a tab is closed by `close` and `done`, and `tab
    /// close` needs no `--force`. Any other tab (the user's, kept tabs, or
    /// another session's) keeps its ownership.
    ///
    /// Returns whether `target` was promoted to `created_targets`.
    pub(crate) async fn claim_if_opened_by_own_tab(&mut self, target: &TargetInfo) -> bool {
        let id = target.target_id.as_str();
        if self.created_targets.contains(id)
            || self.foreign_at_connect.contains(id)
            || self.forced_targets.contains_key(id)
            || is_disowned(id)
            || self.is_kept_target(id)
            || self.is_leased_by_other_session(id)
            || !self.pages.iter().any(|p| p.target_id == id)
        {
            return false;
        }
        if self.opened_by_own_tab(target).await {
            self.adopted_targets.remove(id);
            self.named_adoptions.remove(id);
            self.remember_created_target(id);
            return true;
        }
        false
    }

    /// Claim every tab in `candidates` opened (directly or through another
    /// claimed pop-up) by one of this session's created tabs, regardless of
    /// candidate enumeration order.
    async fn claim_opened_by_own_tabs(&mut self, candidates: &[TargetInfo]) {
        if candidates.is_empty() {
            return;
        }
        let mut remaining: Vec<&TargetInfo> = candidates.iter().collect();
        loop {
            let mut claimed_any = false;
            let mut next = Vec::with_capacity(remaining.len());
            for target in remaining {
                if self.claim_if_opened_by_own_tab(target).await {
                    claimed_any = true;
                } else {
                    next.push(target);
                }
            }
            if !claimed_any || next.is_empty() {
                break;
            }
            remaining = next;
        }
    }

    /// The targets in `live` that have no page in this session yet and that
    /// it did not create.
    fn new_tabs_not_created(&self, live: &[TargetInfo]) -> Vec<TargetInfo> {
        live.iter()
            .filter(|t| !self.created_targets.contains(&t.target_id))
            .filter(|t| !self.pages.iter().any(|p| p.target_id == t.target_id))
            .cloned()
            .collect()
    }

    /// Whether one of this session's created tabs opened `target`. On direct
    /// CDP, Chrome's `openerId` says so. Over the relay, Chrome's tab data
    /// must attribute it specifically to this session (see
    /// [`relay_tab_opened_by_ours`]) and the extension must confirm it as an
    /// agent pop-up.
    async fn opened_by_own_tab(&self, target: &TargetInfo) -> bool {
        if target
            .opener_id
            .as_deref()
            .is_some_and(|opener| self.created_targets.contains(opener))
        {
            return true;
        }
        if !self.via_relay() {
            return false;
        }
        let Some(chrome_tab) = self
            .pages
            .iter()
            .find(|p| p.target_id == target.target_id)
            .and_then(|p| relay_chrome_tab_id(&p.session_id))
        else {
            return false;
        };
        let ours = self.relay_own_chrome_tabs();
        if ours.is_empty() {
            return false;
        }
        let tabs = match tokio::time::timeout(
            Duration::from_secs(2),
            self.chrome_call("tabs", "query", json!([{}])),
        )
        .await
        {
            Ok(Ok(v)) => v.as_array().cloned().unwrap_or_default(),
            _ => return false,
        };
        let group_shared =
            crate::group_lifecycle::group_shared_with_other_session(&self.session_name());
        if !relay_tab_opened_by_ours(&tabs, chrome_tab, &ours, group_shared) {
            return false;
        }
        // Already attached, so this only reads the extension's verdict.
        let confirmed = tokio::time::timeout(
            RELAY_POPUP_ATTACH_BUDGET,
            self.client.send_command_typed::<_, Value>(
                "ABExt.attachTabById",
                &json!({ "chromeTabId": chrome_tab }),
                None,
            ),
        )
        .await;
        matches!(
            confirmed.map(|r| r.map(|resp| relay_popup_attach_verdict(&resp, chrome_tab))),
            Ok(Ok(RelayPopupVerdict::Confirmed(t))) if t == target.target_id
        )
    }

    /// Adopt an existing extension or direct-CDP tab without navigating it.
    ///
    /// Unlike the historical top-level `adopt` command, this does not restart
    /// the daemon, so it preserves the diagnostic state of a white-screen or
    /// unresponsive page (issue #157).
    pub async fn tab_adopt(&mut self, spec: &str) -> Result<Value, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err("Expected a non-empty URL substring or targetId".to_string());
        }
        self.adopt_existing_target(spec).await?;
        self.active_page_info()
            .ok_or_else(|| "Adopted tab could not be resolved".to_string())
    }

    // -----------------------------------------------------------------------
    // `tab list --all` and `--force`
    // -----------------------------------------------------------------------

    fn session_name(&self) -> String {
        DAEMON_SESSION
            .get()
            .cloned()
            .unwrap_or_else(|| "default".to_string())
    }

    /// The owner other sessions' ownership records give `target_id`, else the
    /// user. Ignores this session's own sets: for describing a tab it does
    /// not own.
    fn owner_in_records(&self, target_id: &str) -> TabOwner {
        let records = crate::connection::created_targets_by_other_sessions(&self.session_name());
        foreign_owner(
            false,
            records.get(target_id).map(String::as_str),
            session_is_live,
        )
    }

    /// Whose `target_id` is: this session's when it created or adopted it,
    /// else what other sessions' records say, else the user's.
    pub(crate) fn owner_from_records(&self, target_id: &str) -> TabOwner {
        if self.owned_targets().contains(target_id) {
            return TabOwner::This;
        }
        self.owner_in_records(target_id)
    }

    /// This session's view of `page` for `tab list --all`.
    fn held_tab(&self, page: &PageInfo) -> HeldTab {
        HeldTab {
            tab_ref: Some(format_tab_id(page.tab_id)),
            target_id: page.target_id.clone(),
            ownership: tab_ownership(
                self.browser_process.is_none(),
                &page.target_id,
                &self.created_targets,
                &self.adopted_targets,
            )
            .unwrap_or("created"),
            forced: self.forced_targets.contains_key(&page.target_id),
        }
    }

    /// `tab list --all`: every tab in the connected profile, across windows,
    /// including the user's own and other sessions'. Pure observation: over
    /// the relay `chrome.tabs.query` and `ABExt.state`; on direct CDP
    /// `Target.getTargets` and `Browser.getWindowForTarget`. Nothing is
    /// attached, activated, focused, moved or reloaded, and no page is read.
    /// Filters run on the original title and URL before clipping and limiting.
    pub(crate) async fn list_all_tabs(
        &self,
        limit: usize,
        filter: &TabListFilter,
        passive_session: Option<&str>,
    ) -> Result<Value, String> {
        let limit = limit.clamp(1, ALL_TABS_MAX_LIMIT);
        // A passive connection has no pages. Match this session's adoptions
        // to the browser for display only, without changing manager rights.
        let mut adoptions = HashMap::new();
        if let Some(session) = passive_session {
            for target_id in crate::connection::read_adopted_targets(session, &self.ws_url) {
                if !self.created_targets.contains(&target_id) {
                    adoptions.insert(
                        target_id.clone(),
                        HeldTab {
                            tab_ref: None,
                            target_id,
                            ownership: "adopted",
                            forced: false,
                        },
                    );
                }
            }
        }
        let session = self.session_name();
        let records = crate::connection::created_targets_by_other_sessions(
            passive_session.unwrap_or(&session),
        );
        // Whether each session the records name is running, asked once.
        let live: HashMap<String, bool> = records
            .values()
            .collect::<HashSet<_>>()
            .into_iter()
            .map(|session| (session.clone(), session_is_live(session)))
            .collect();
        let mut out = if self.via_relay() {
            self.list_all_tabs_relay(limit, &records, &live, filter, &adoptions)
                .await
        } else {
            self.list_all_tabs_cdp(limit, &records, &live, filter, &adoptions)
                .await
        }?;
        if !filter.is_empty() {
            out["filters"] = filter.to_json();
        }
        Ok(out)
    }

    async fn list_all_tabs_relay(
        &self,
        limit: usize,
        records: &HashMap<String, String>,
        live_sessions: &HashMap<String, bool>,
        filter: &TabListFilter,
        adoptions: &HashMap<String, HeldTab>,
    ) -> Result<Value, String> {
        let live = |s: &str| live_sessions.get(s).copied().unwrap_or(false);
        let tabs = self
            .chrome_call("tabs", "query", json!([{}]))
            .await
            .map_err(|e| {
                let lower = e.to_ascii_lowercase();
                if lower.contains("abext.call")
                    && (lower.contains("wasn't found")
                        || lower.contains("method not found")
                        || lower.contains("-32601"))
                {
                    format!(
                        "tab list --all over the relay needs ab-connect 0.5.25 or newer (it \
                         reads chrome.tabs through ABExt.call); update the extension from \
                         chrome://extensions ({e})"
                    )
                } else {
                    format!("tab list --all: chrome.tabs.query failed: {e}")
                }
            })?;
        let tabs = tabs
            .as_array()
            .cloned()
            .ok_or_else(|| "tab list --all: chrome.tabs.query returned no list".to_string())?;
        let state = self
            .client
            .send_command("ABExt.state", None, None)
            .await
            .ok();
        // Without it another session's tab looks like the user's, so an owner
        // filter would return, or leave out, the wrong tabs.
        if state.is_none() && !filter.owners.is_empty() {
            return Err(
                "tab list --all: the extension did not say which tabs belong to sessions, so \
                 --owner cannot be applied. Retry, or list without --owner."
                    .to_string(),
            );
        }
        let holdings = RelayHoldings::from_state(state.as_ref());
        let open: HashSet<i64> = tabs.iter().filter_map(|t| t["id"].as_i64()).collect();
        let mut held: HashMap<i64, HeldTab> = HashMap::new();
        let mut replaced = Vec::new();
        for page in &self.pages {
            let chrome_tab = relay_chrome_tab_id(&page.session_id).or_else(|| {
                holdings
                    .attached
                    .iter()
                    .find(|(_, t)| **t == page.target_id)
                    .map(|(id, _)| *id)
            });
            if let Some(id) = chrome_tab {
                if !open.contains(&id) && relay_chrome_tab_id(&page.session_id).is_some() {
                    replaced.push(page);
                }
                held.insert(id, self.held_tab(page));
            }
        }
        // A page whose Chrome tab is gone may stand for the tab Chrome put in
        // its place (a discard gives a tab a new id and a new target). Once
        // the extension has followed it, `ABExt.inspectTab` on the page's
        // session names that tab; it is a read, so nothing is attached,
        // reloaded or activated. Until then the tab is listed by its group.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        for page in replaced {
            let read = self.inspect_page(page.tab_id, true);
            let info = match tokio::time::timeout_at(deadline, read).await {
                Ok(Ok(info)) => info,
                Ok(Err(_)) => continue,
                Err(_) => break,
            };
            let (Some(id), Some(target)) =
                (info["chromeTabId"].as_i64(), info["targetId"].as_str())
            else {
                continue;
            };
            if info["sessionId"] != page.session_id.as_str()
                || !open.contains(&id)
                || held.contains_key(&id)
            {
                continue;
            }
            let mut tab = self.held_tab(page);
            tab.target_id = target.to_string();
            held.insert(id, tab);
        }
        let mut rows: Vec<(&Value, Value)> = tabs
            .iter()
            .filter_map(|tab| {
                let id = tab.get("id").and_then(Value::as_i64)?;
                let (title, url) = chrome_tab_title_url(tab);
                if !filter.matches_text(title, url) {
                    return None;
                }
                let group = tab
                    .get("groupId")
                    .and_then(Value::as_i64)
                    .filter(|g| *g >= 0);
                let target = holdings.attached.get(&id);
                let held = held
                    .get(&id)
                    .or_else(|| target.and_then(|t| adoptions.get(t)));
                let foreign = if target.is_some_and(|t| self.created_targets.contains(t)) {
                    TabOwner::This
                } else {
                    holdings.owner_of(id, group, records, live)
                };
                let owner = all_tabs_row_owner(held, foreign);
                if !filter.matches_owner(&owner) {
                    return None;
                }
                Some((
                    tab,
                    relay_all_tabs_row(tab, held, target.map(String::as_str), owner)?,
                ))
            })
            .collect();
        // A query snapshot can lag a discard. Confirm unloaded tabs with
        // tabs.get, which is passive and never wakes the renderer (#952).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        for (tab, row) in &mut rows {
            if tab["status"] != "unloaded" || tab["discarded"] == true {
                continue;
            }
            let read = self.chrome_call("tabs", "get", json!([tab["id"]]));
            match tokio::time::timeout_at(deadline, read).await {
                Ok(Ok(current)) if current["id"] == tab["id"] => {
                    if let Some(discarded) = current["discarded"].as_bool() {
                        row["discarded"] = json!(discarded);
                    }
                }
                Err(_) => break,
                _ => {}
            }
        }
        let rows: Vec<Value> = rows.into_iter().map(|(_, row)| row).collect();
        let mut out = bound_all_tabs(rows, limit, "relay:chrome.tabs.query", 0);
        if state.is_none() {
            out["ownershipNote"] = json!(
                "the extension did not answer ABExt.state, so other sessions' tabs may be \
                 listed as the user's"
            );
        }
        Ok(out)
    }

    async fn list_all_tabs_cdp(
        &self,
        limit: usize,
        records: &HashMap<String, String>,
        live_sessions: &HashMap<String, bool>,
        filter: &TabListFilter,
        adoptions: &HashMap<String, HeldTab>,
    ) -> Result<Value, String> {
        let live = |s: &str| live_sessions.get(s).copied().unwrap_or(false);
        let result: GetTargetsResult = self
            .client
            .send_command_typed("Target.getTargets", &json!({}), None)
            .await?;
        let held_targets: HashMap<&str, HeldTab> = self
            .pages
            .iter()
            .map(|page| (page.target_id.as_str(), self.held_tab(page)))
            .collect();
        let mut pages = Vec::new();
        let mut overflow = 0;
        for (order, target) in result
            .target_infos
            .into_iter()
            .filter(|t| t.target_type == "page")
            .enumerate()
        {
            if !filter.matches_text(&target.title, &target.url) {
                continue;
            }
            let held = held_targets
                .get(target.target_id.as_str())
                .or_else(|| adoptions.get(&target.target_id));
            let foreign = if self.created_targets.contains(&target.target_id) {
                TabOwner::This
            } else {
                foreign_owner(
                    false,
                    records.get(&target.target_id).map(String::as_str),
                    live,
                )
            };
            let owner = all_tabs_row_owner(held, foreign);
            if !filter.matches_owner(&owner) {
                continue;
            }
            // Count every match, but bound window lookups and row construction.
            if pages.len() < ALL_TABS_MAX_LIMIT {
                pages.push((order, target, held, owner));
            } else {
                overflow += 1;
            }
        }
        let windows = futures_util::future::join_all(pages.iter().map(|(_, t, _, _)| async move {
            let lookup = self.client.send_command(
                "Browser.getWindowForTarget",
                Some(json!({ "targetId": t.target_id })),
                None,
            );
            match tokio::time::timeout(ALL_TABS_WINDOW_LOOKUP_BUDGET, lookup).await {
                Ok(Ok(v)) => v.get("windowId").and_then(Value::as_i64),
                _ => None,
            }
        }))
        .await;
        let rows: Vec<Value> = pages
            .into_iter()
            .zip(windows)
            .map(|((order, t, held, owner), window)| {
                let mut row = json!({
                    "handle": t.target_id,
                    "targetId": t.target_id,
                    "windowId": window,
                    "index": order,
                });
                if let Some(ctx) = t.browser_context_id.as_deref() {
                    row["browserContextId"] = json!(ctx);
                }
                finish_all_tabs_row(&mut row, &t.title, &t.url, held, owner);
                row
            })
            .collect();
        let mut out = bound_all_tabs(rows, limit, "cdp:Target.getTargets", overflow);
        out["activeUnknown"] = json!(
            "direct CDP does not say which tab is active in its window; `active` is listed over \
             the extension relay only"
        );
        Ok(out)
    }

    /// The owner of relay Chrome tab `chrome_tab_id`, read before a
    /// `--force` attaches it (observation only).
    pub(crate) async fn relay_tab_owner(&self, chrome_tab_id: i64) -> TabOwner {
        let records = crate::connection::created_targets_by_other_sessions(&self.session_name());
        let state = self
            .client
            .send_command("ABExt.state", None, None)
            .await
            .ok();
        let holdings = RelayHoldings::from_state(state.as_ref());
        let group = self
            .chrome_call("tabs", "get", json!([chrome_tab_id]))
            .await
            .ok()
            .and_then(|tab| tab.get("groupId").and_then(Value::as_i64))
            .filter(|g| *g >= 0);
        holdings.owner_of(chrome_tab_id, group, &records, session_is_live)
    }

    /// `--tab <handle> --force`: let this session act on a tab it does not
    /// own (the user's own, or another session's), named by an exact handle
    /// from `tab list --all` or a `t<N>` the session already sees. The tab is
    /// attached in place: not activated, not focused, not moved, and its
    /// window is left alone. It is tracked as adopted and recorded as forced,
    /// so `close` never closes it and releases it instead.
    ///
    /// Returns the tab's `t<N>`, and the forced record (`None` when the tab
    /// already was this session's and nothing was forced).
    pub async fn force_adopt(&mut self, spec: &str) -> Result<(String, Option<Value>), String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err("--force needs a tab handle from `chrome-use tab list --all`".to_string());
        }
        let owned_before = self.owned_targets();
        let known = self.tab_id_for_target(spec).or_else(|| {
            TabRef::parse(spec)
                .ok()
                .and_then(|r| self.resolve_tab_ref(&r).ok())
        });
        let mut owner = None;
        match known {
            Some(tab_id) => {
                let target = self
                    .target_id_for_tab(tab_id)
                    .unwrap_or_default()
                    .to_string();
                if owned_before.contains(&target) {
                    return Ok((format_tab_id(tab_id), None));
                }
                self.adopt_exact_handle(&target).await?;
            }
            None => {
                if let Some(chrome_tab_id) = parse_chrome_tab_handle(spec) {
                    if self.via_relay() {
                        owner = Some(self.relay_tab_owner(chrome_tab_id).await);
                    }
                }
                self.adopt_exact_handle(spec).await?;
            }
        }
        let target = self
            .active_target_id
            .clone()
            .ok_or_else(|| "the forced tab could not be resolved".to_string())?;
        if owned_before.contains(&target) {
            let tab_ref = self
                .tab_id_for_target(&target)
                .map(format_tab_id)
                .unwrap_or_default();
            return Ok((tab_ref, None));
        }
        let owner = match owner {
            Some(TabOwner::User) | None => self.owner_in_records(&target),
            Some(other) => other,
        };
        let page = self
            .pages
            .iter()
            .find(|p| p.target_id == target)
            .ok_or_else(|| "the forced tab could not be resolved".to_string())?;
        let tab_ref = format_tab_id(page.tab_id);
        let record = ForcedRecord {
            handle: spec.to_string(),
            title: page.title.clone(),
            url: page.url.clone(),
            owner,
        };
        let mut out = json!({
            "forced": true,
            "forcedTab": forced_tab_json(&tab_ref, &target, &record),
        });
        if let Some(w) = forced_owner_warning(&record.owner) {
            out["warning"] = json!(w);
        }
        self.forced_targets.insert(target, record);
        Ok((tab_ref, Some(out)))
    }

    /// Whether `spec` names one of this session's tabs that it created.
    pub fn names_created_tab(&self, spec: Option<&str>) -> bool {
        let target = match spec {
            None => self.active_target_id.clone(),
            Some(spec) => self
                .tab_id_for_target(spec)
                .or_else(|| {
                    TabRef::parse(spec)
                        .ok()
                        .and_then(|r| self.resolve_tab_ref(&r).ok())
                })
                .and_then(|id| self.target_id_for_tab(id).map(str::to_string)),
        };
        target.is_some_and(|t| self.created_targets.contains(&t))
    }

    /// The `t<N>` of the session's own (created or adopted) tab a relay
    /// `chrome-tab:<id>` handle names, if it is one.
    pub fn owned_tab_ref_for_handle(&self, handle: &str) -> Option<String> {
        let chrome_tab_id = parse_chrome_tab_handle(handle)?;
        let owned = self.owned_targets();
        self.pages
            .iter()
            .find(|p| {
                relay_chrome_tab_id(&p.session_id) == Some(chrome_tab_id)
                    && owned.contains(&p.target_id)
            })
            .map(|p| format_tab_id(p.tab_id))
    }

    /// Pin `target` again when it is still one of the session's pages.
    fn repin_target(&mut self, target: Option<&str>) -> bool {
        let Some(target) = target else {
            return false;
        };
        let Some(index) = self.pages.iter().position(|p| p.target_id == target) else {
            return false;
        };
        self.active_page_index = index;
        self.active_target_id = Some(target.to_string());
        true
    }

    /// `tab close <handle> --force`: close a tab this session did not create
    /// (the user's own, adopted, or another session's), read it back, and
    /// keep the session on the tab it was driving. `spec` `None` closes the
    /// active tab. Tabs the session created go through [`Self::tab_close`].
    pub async fn tab_close_forced(&mut self, spec: Option<&str>) -> Result<Value, String> {
        let previous = self.active_target_id.clone();
        let forced = match spec {
            Some(spec) => match self.force_adopt(spec).await {
                Ok((_, forced)) => forced,
                Err(e) => {
                    self.repin_target(previous.as_deref());
                    return Err(e);
                }
            },
            None => None,
        };
        let target = match spec {
            Some(spec) => self
                .tab_id_for_target(spec)
                .or_else(|| {
                    TabRef::parse(spec)
                        .ok()
                        .and_then(|r| self.resolve_tab_ref(&r).ok())
                })
                .and_then(|id| self.target_id_for_tab(id).map(str::to_string))
                .or_else(|| self.active_target_id.clone()),
            None => {
                let index = strict_session_index(
                    &self.pages,
                    self.active_target_id.as_deref(),
                    self.active_page_index,
                    self.browser_process.is_none(),
                    &self.owned_targets(),
                )
                .ok();
                index
                    .and_then(|i| self.pages.get(i))
                    .map(|p| p.target_id.clone())
            }
        }
        .ok_or_else(|| {
            "No tab to close; run `chrome-use tab list --all` and name one".to_string()
        })?;
        if self.created_targets.contains(&target) {
            self.repin_target(previous.as_deref());
            return Err(
                "that tab is one this session created; close it with `tab close` (no --force)"
                    .to_string(),
            );
        }
        let Some(index) = self.pages.iter().position(|p| p.target_id == target) else {
            self.repin_target(previous.as_deref());
            return Err("the tab to close is not one of the session's pages".to_string());
        };
        let page = self.pages[index].clone();
        let record = self
            .forced_targets
            .get(&target)
            .cloned()
            .unwrap_or_else(|| ForcedRecord {
                handle: spec.unwrap_or(&target).to_string(),
                title: page.title.clone(),
                url: page.url.clone(),
                owner: self.owner_in_records(&target),
            });
        let tab_ref = format_tab_id(page.tab_id);
        let chrome_tabs: HashMap<String, i64> = relay_chrome_tab_id(&page.session_id)
            .map(|id| HashMap::from([(target.clone(), id)]))
            .unwrap_or_default();
        let verdicts = close_and_verify_targets(
            &self.client,
            &HashSet::from([target.clone()]),
            chrome_tabs,
            self.on_relay(),
            CLOSE_TOTAL_BUDGET,
        )
        .await;
        let not_closed = |what: String| {
            format!(
                "tab {tab_ref} ({}) was not closed: {what} (targetId {target}). Run `chrome-use \
                 tab list --all` to check it",
                record.url
            )
        };
        let failure = match verdicts.get(&target) {
            Some(TabPresence::Absent) => None,
            Some(TabPresence::Present) => Some(not_closed("Chrome still reports it open".into())),
            Some(TabPresence::Unsupported(reason)) | Some(TabPresence::Unverified(reason)) => Some(
                not_closed(format!("it could not be confirmed gone ({reason})")),
            ),
            None => Some(not_closed("it was not read back".into())),
        };
        if let Some(e) = failure {
            if previous.as_deref() != Some(target.as_str()) {
                self.repin_target(previous.as_deref());
            }
            return Err(e);
        }
        self.pages.remove(index);
        self.adopted_targets.remove(&target);
        self.forced_targets.remove(&target);
        self.dropped_chrome_tabs.remove(&target);
        let kept_pin =
            previous.as_deref() != Some(target.as_str()) && self.repin_target(previous.as_deref());
        if !kept_pin {
            self.update_active_page_after_removal(index);
            self.pin_active_target();
        }
        if let Some(session_id) = self
            .pages
            .get(self.active_page_index)
            .map(|p| p.session_id.clone())
        {
            let _ = self.enable_domains(&session_id).await;
        }
        let mut out = json!({
            "tabId": tab_ref,
            "closed": true,
            "verifiedAbsent": true,
            "verifiedBy": self.verification_source(),
            "forced": true,
            "forcedTab": forced_tab_json(&tab_ref, &target, &record),
        });
        if let Some(w) = forced
            .as_ref()
            .and_then(|f| f.get("warning"))
            .and_then(Value::as_str)
        {
            out["warning"] = json!(w);
        }
        Ok(out)
    }

    /// After an `adopt` found nothing (#507): tabs an earlier `adopt` of this
    /// session tagged into its group are not the session's any more. Each is
    /// released through the extension where it can be (ab-connect 0.5.34+),
    /// so the relay drops it from the group, and disowned for this daemon
    /// either way, so no reconnect or resync takes it back. Nothing is
    /// attached, evaluated or closed. Tabs the session created are left to
    /// its ownership record.
    async fn let_go_of_earlier_adoptions(&mut self) {
        let Ok(scoped) = self.collect_page_targets().await else {
            return;
        };
        let earlier: Vec<String> = scoped
            .into_iter()
            .map(|t| t.target_id)
            .filter(|t| !self.created_targets.contains(t))
            .collect();
        if earlier.is_empty() {
            return;
        }
        let can_release = self
            .relay_capabilities()
            .await
            .iter()
            .any(|c| c == RELEASE_TAB_CAPABILITY);
        for target in earlier {
            disown(&target);
            self.adopted_targets.remove(&target);
            if can_release {
                let _ = self
                    .client
                    .send_command(
                        "ABExt.releaseTab",
                        Some(json!({ "targetId": target })),
                        None,
                    )
                    .await;
            }
        }
    }

    /// Let go of every tab taken with `--force`, for `close`: never close
    /// one, release the debugger hold instead. Over the relay that is
    /// `ABExt.releaseTab` (ab-connect 0.5.34+; an older extension keeps the
    /// tab attached until it restarts, and the report says so); on direct
    /// CDP, `Target.detachFromTarget`. Returns one report row per tab.
    pub async fn release_forced_targets(&mut self) -> Vec<Value> {
        if self.forced_targets.is_empty() {
            return Vec::new();
        }
        let relay = self.via_relay();
        let can_release = !relay
            || self
                .relay_capabilities()
                .await
                .iter()
                .any(|c| c == RELEASE_TAB_CAPABILITY);
        let forced: Vec<(String, ForcedRecord)> = self.forced_targets.drain().collect();
        let mut report = Vec::new();
        for (target, record) in forced {
            let session_id = self
                .pages
                .iter()
                .find(|p| p.target_id == target)
                .map(|p| p.session_id.clone());
            let release = if self.created_targets.contains(&target) {
                // Never: a created tab is closed with the session instead.
                continue;
            } else if session_id.is_none() {
                "gone".to_string()
            } else if self.browser_process.is_some() {
                "the browser closes with the session".to_string()
            } else if relay && !can_release {
                format!(
                    "left attached: releasing it needs ab-connect \
                     {RELEASE_TAB_MIN_EXTENSION_VERSION}; the extension lets it go when it restarts"
                )
            } else if relay {
                match self
                    .client
                    .send_command(
                        "ABExt.releaseTab",
                        Some(json!({ "targetId": target })),
                        None,
                    )
                    .await
                {
                    Ok(v) if v.get("released").and_then(Value::as_bool) == Some(true) => {
                        "released".to_string()
                    }
                    Ok(v) => format!(
                        "not released: {}",
                        v.get("reason").and_then(Value::as_str).unwrap_or("unknown")
                    ),
                    Err(e) => format!("not released: {e}"),
                }
            } else {
                match self
                    .client
                    .send_command(
                        "Target.detachFromTarget",
                        Some(json!({ "sessionId": session_id })),
                        None,
                    )
                    .await
                {
                    Ok(_) => "detached".to_string(),
                    Err(e) => format!("not detached: {e}"),
                }
            };
            self.adopted_targets.remove(&target);
            report.push(json!({
                "targetId": target,
                "handle": record.handle,
                "title": record.title,
                "url": record.url,
                "owner": record.owner.to_json(),
                "leftOpen": session_id.is_some(),
                "release": release,
            }));
        }
        report
    }

    /// Ask the extension to find a pre-existing tab by `spec` (targetId or URL
    /// substring) via `chrome.tabs` metadata and attach ONLY that one, returning
    /// its now-live `TargetInfo`. Needed because the extension no longer eagerly
    /// attaches the user's tabs (keeping the debugger banner off their pages), so
    /// `collect_all_targets` can't see an unattached user tab until we adopt it.
    /// On a miss, report only the eligible tab count, even with an older extension.
    async fn adopt_by_url_on_demand(&self, spec: &str) -> Result<TargetInfo, String> {
        let resp: Value = self
            .client
            .send_command_typed(
                "ABExt.adoptByUrl",
                &json!({ "spec": spec, "acceptsCandidateCount": true }),
                None,
            )
            .await
            .map_err(|e| format!("adopt: discovery failed ({e})"))?;
        Self::adopt_target_from_reply(spec, &resp)
    }

    fn adopt_target_from_reply(spec: &str, resp: &Value) -> Result<TargetInfo, String> {
        const RETRY: &str = "Check the selected profile. Retry with part of the current URL or \
            an attached tab's targetId. If the task calls for listing tabs, use the \
            `chrome-tab:<id>` handle from `tab list --all`.";
        let spec = spec.trim();
        if let Some(tid) = resp
            .get("targetId")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let url = resp
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // Never adopt a tab the spec does not name. The extension matches on
            // the same url it returns, so this only trips on a build that picks
            // differently — and then refusing beats pinning the user's
            // unrelated tab (#357).
            if tid != spec && !url_matches_adopt_spec(&url, spec) {
                return Err(format!(
                    "adopt: the offered tab does not match the request. {RETRY}"
                ));
            }
            return Ok(TargetInfo {
                target_id: tid.to_string(),
                target_type: "page".to_string(),
                title: resp
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                url,
                attached: Some(true),
                browser_context_id: None,
                opener_id: None,
            });
        }

        if resp.get("targetId") != Some(&Value::Null) {
            return Err("adopt: invalid targetId in the extension reply".to_string());
        }
        // Store and CLI updates ship separately. Until the minimum extension
        // reports candidateCount, read only the length of the old array.
        let count = resp
            .get("candidateCount")
            .and_then(Value::as_u64)
            .or_else(|| {
                resp.get("candidates")?
                    .as_array()
                    .map(|tabs| tabs.len() as u64)
            })
            .map(|n| format!(" (eligible tabs: {n})"))
            .unwrap_or_default();
        Err(format!(
            "adopt: no open tab matching the requested targetId or URL substring{count}. {RETRY}"
        ))
    }

    async fn discover_and_attach_targets(&mut self) -> Result<(), String> {
        self.client
            .send_command_typed::<_, Value>(
                "Target.setDiscoverTargets",
                &SetDiscoverTargetsParams { discover: true },
                None,
            )
            .await?;

        // Announce our group FIRST so the relay scopes the getTargets below to our
        // own tab group (issue #40). On a launched browser this is a no-op.
        let scoped = self.announce_group().await;

        // `chrome-use adopt <spec>`: adopt a specific PRE-EXISTING tab instead of
        // creating one — true zero-new-tab reading of the user's own tab. The
        // directive rides in via env so it takes effect at first connect (before
        // any about:blank would be made). If nothing matches, error out rather
        // than fall back to creating a tab.
        //
        // A failed directive is spent, like a successful one (#507): no later
        // connect of this daemon replays it, and none falls back to a tab it
        // did not name. The session is left with no current tab.
        if let Some(spec) = pending_adopt_directive() {
            ADOPT_DIRECTIVE_DONE.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Err(e) = self.adopt_existing_target(&spec).await {
                set_no_current_tab(&spec);
                if scoped {
                    self.let_go_of_earlier_adoptions().await;
                }
                return Err(format!("{e}\n{NO_CURRENT_TAB_NEXT}"));
            }
            clear_no_current_tab();
            return Ok(());
        }

        // No current tab (#507): attach, choose, probe and open nothing.
        // Whatever is focused, first, or still tagged to this session's group
        // from an earlier adopt is not the session's current tab; `tab new`
        // opens one and `adopt` / `tab list --all` + `--force` name one.
        if no_current_tab().is_some() {
            self.active_target_id = None;
            return Ok(());
        }

        let page_targets: Vec<TargetInfo> = self
            .collect_page_targets()
            .await?
            .into_iter()
            .filter(|t| !is_disowned(&t.target_id))
            .collect();

        if opens_no_first_tab()
            && (page_targets.is_empty() || (self.agent_group().is_some() && !scoped))
        {
            self.active_target_id = None;
        } else if page_targets.is_empty() {
            self.open_first_tab().await?;
        } else if self.agent_group().is_some() && !scoped {
            // STRICT MULTI-AGENT ISOLATION fallback (relay, but the group announce
            // didn't take — e.g. an older relay). Without relay-side scoping,
            // `page_targets` could be the USER's and OTHER agents' tabs, so this
            // session must NOT adopt any of them — adopting foreign tabs is what let
            // another agent's tab churn drop the tab we were driving (multi-agent
            // failure). Open our own dedicated background tab and pin it instead.
            self.tab_new(None, None).await?;
        } else {
            // Either a browser WE launched (every tab is ours) or the relay has
            // scoped getTargets to our own tab group (#40) — so `page_targets` are
            // all ours: adopt them (this restores follow-popup + cross-session
            // adopt under isolation, since foreign tabs were already filtered out).
            let unowned_before = self.new_tabs_not_created(&page_targets);
            if scoped {
                let target_ids: Vec<String> = page_targets
                    .iter()
                    .map(|target| target.target_id.clone())
                    .collect();
                // Only a record makes a tab already in the group ours: the
                // session's creation record, or its own adoption record. The
                // rest are listed, not driven.
                if let Some(session) = adoption_session() {
                    let recorded = crate::connection::read_adopted_targets(&session, &self.ws_url);
                    for id in target_ids.iter().filter(|id| recorded.contains(*id)) {
                        if !self.created_targets.contains(id) {
                            self.adopted_targets.insert(id.clone());
                        }
                    }
                    let named: HashSet<String> = crate::connection::named_adopted_targets(&session)
                        .intersection(&recorded)
                        .cloned()
                        .collect();
                    self.named_adoptions.extend(named.iter().cloned());
                    if let Ok(mut persisted) = self.persisted_adopted.lock() {
                        *persisted = (recorded, named);
                    }
                }
                self.foreign_at_connect = unclaimed_scoped_targets(
                    &target_ids,
                    &self.created_targets,
                    &self.adopted_targets,
                );
            }
            for target in &page_targets {
                let attach_result: AttachToTargetResult = self
                    .client
                    .send_command_typed(
                        "Target.attachToTarget",
                        &AttachToTargetParams {
                            target_id: target.target_id.clone(),
                            flatten: true,
                        },
                        None,
                    )
                    .await?;

                let tab_id = self.next_tab_id;
                self.next_tab_id += 1;
                self.pages.push(PageInfo {
                    tab_id,
                    label: None,
                    target_id: target.target_id.clone(),
                    session_id: attach_result.session_id.clone(),
                    url: target.url.clone(),
                    title: sanitize_title(&target.title),
                    target_type: target.target_type.clone(),
                });
            }
            self.claim_opened_by_own_tabs(&unowned_before).await;
            if scoped {
                self.regroup_own_tabs().await;
            }
            // Foreign direct-CDP targets are metadata until explicitly adopted.
            // Probing/initializing one here can block the very command that will
            // activate it, and the session is not allowed to drive it yet.
            // On the relay the same holds for group tabs this session has no
            // record of: with nothing of its own, it has no current tab, and a
            // page command is refused instead of landing on one of them.
            if self.browser_process.is_none()
                && !self
                    .pages
                    .iter()
                    .any(|page| self.owned_targets().contains(&page.target_id))
            {
                self.active_page_index = 0;
                if self.via_relay() {
                    self.active_target_id = None;
                } else {
                    self.pin_active_target();
                }
                return Ok(());
            }
            // Drive the first tab whose renderer answers. A hung renderer (seen on
            // memory-starved hosts) never replies, so adopting it blindly made the
            // first command wait out a 30s Page.enable and report the tab as gone.
            let mut responsive = None;
            let owned = self.owned_targets();
            for (index, page) in self.pages.iter().enumerate() {
                // Never fall through to a tab that is not ours because ours
                // did not answer (a hung tab is how the incident began).
                if self.browser_process.is_none() && !owned.contains(&page.target_id) {
                    continue;
                }
                // An explicitly attached target can be waiting for the debugger;
                // release it first so a healthy tab is not mistaken for a hung one.
                let _ = tokio::time::timeout(
                    ADOPT_PROBE_TIMEOUT,
                    self.client.send_command_no_params(
                        "Runtime.runIfWaitingForDebugger",
                        Some(&page.session_id),
                    ),
                )
                .await;
                let probe = self.client.send_command(
                    "Runtime.evaluate",
                    Some(json!({ "expression": "1", "returnByValue": true })),
                    Some(&page.session_id),
                );
                if matches!(
                    tokio::time::timeout(ADOPT_PROBE_TIMEOUT, probe).await,
                    Ok(Ok(_))
                ) {
                    responsive = Some(index);
                    break;
                }
            }
            match responsive {
                Some(index) => {
                    self.active_page_index = index;
                    self.pin_active_target();
                    let session_id = self.pages[index].session_id.clone();
                    self.enable_domains(&session_id).await?;
                }
                // Leave the unresponsive tabs alone (they may be the user's) and
                // work in a fresh one.
                None => {
                    self.tab_new(None, None).await?;
                }
            }
        }

        Ok(())
    }

    pub async fn enable_domains_pub(&self, session_id: &str) -> Result<(), String> {
        self.enable_domains(session_id).await
    }

    async fn enable_domains(&self, session_id: &str) -> Result<(), String> {
        self.client
            .send_command_no_params("Page.enable", Some(session_id))
            .await?;
        // `Runtime.enable` leaves a detectable CDP signal (the patchright/rebrowser
        // "runtime leak"), so only enable it when console/error capture is opted in.
        // `Runtime.evaluate` / `Runtime.callFunctionOn` work fine without it.
        if self.capture_console {
            self.client
                .send_command_no_params("Runtime.enable", Some(session_id))
                .await?;
        }
        // Resume the target if it is paused waiting for the debugger.
        // This is needed for real browser sessions (Chrome 144+) where targets
        // are paused after attach until explicitly resumed. No-op otherwise.
        let _ = self
            .client
            .send_command_no_params("Runtime.runIfWaitingForDebugger", Some(session_id))
            .await;
        self.client
            .send_command_no_params("Network.enable", Some(session_id))
            .await?;
        // Enable auto-attach for cross-origin iframe support.
        // flatten: true gives each iframe its own session_id.
        // Ignored on engines that don't support it (e.g. Lightpanda).
        let _ = self
            .client
            .send_command(
                "Target.setAutoAttach",
                Some(json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": false,
                    "flatten": true
                })),
                Some(session_id),
            )
            .await;
        // Silent operation: agent tabs are driven in the background (we never
        // force them to the foreground), so emulate focus. Without this a
        // backgrounded tab is render-throttled and reports `document.hidden` /
        // `!document.hasFocus()` — which both breaks timing-sensitive pages and
        // is itself a bot signal (a real user looks at the page). Best-effort;
        // ignored on engines without Emulation support.
        //
        // Except for the tab a launched browser shows in front: focus
        // emulation makes Chrome count the tab as captured, and a captured
        // tab's `requestFullscreen` only fills the tab, never the screen —
        // the Playwright signature Clearcote's `fullscreen-is-real-fullscreen`
        // looks for. A tab already visible does not need it (launched Chrome
        // runs with `--disable-backgrounding-occluded-windows`), so it is
        // left alone; it gets emulation the moment chrome-use puts another
        // tab in front of it (`emulate_focus_on_other_tabs`) or finds it
        // hidden before a click or screenshot (`restore_rendering_if_hidden`).
        // The relay always emulates: its agent tabs sit behind the user's.
        //
        // `AGENT_BROWSER_KEEP_HIDDEN=1` turns all of this off: no tab gets
        // focus emulation, so a background tab stays `hidden` and unfocused,
        // as it would without chrome-use (`keeps_pages_hidden`). A tab that
        // an earlier daemon emulated can get it back: the extension keeps an
        // adopted tab's attachment and, with idle detach on, replays the
        // tab's last `Emulation.set*` commands after re-attaching. Switching
        // it off here also replaces the value the extension would replay.
        if super::interaction::keeps_pages_hidden() {
            let _ = self
                .client
                .send_command(
                    "Emulation.setFocusEmulationEnabled",
                    Some(json!({ "enabled": false })),
                    Some(session_id),
                )
                .await;
            return Ok(());
        }
        let emulate = self.emulates_focus_unconditionally()
            || self.tab_needs_focus_emulation(session_id).await;
        if !emulate {
            // This tab came up in front (a popup, `tab new --activate`), so
            // the one it covers stops rendering unless it is emulated now.
            self.emulate_focus_on_other_tabs(session_id).await;
        }
        if emulate {
            let _ = self
                .client
                .send_command(
                    "Emulation.setFocusEmulationEnabled",
                    Some(json!({ "enabled": true })),
                    Some(session_id),
                )
                .await;
        }
        Ok(())
    }

    /// Focus emulation goes on every tab, visible or not: on the relay (agent
    /// tabs live in the user's browser, behind the tab the user looks at),
    /// and in the discouraged headless mode, where nothing is ever in front.
    fn emulates_focus_unconditionally(&self) -> bool {
        self.via_relay()
            || self.on_relay()
            || std::env::var("AGENT_BROWSER_ALLOW_HEADLESS")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
    }

    /// Whether the tab is hidden right now. Read before focus emulation is
    /// switched on, so it is the real state; in the isolated world, so the
    /// page does not see the read. Unreadable counts as hidden: emulating
    /// is the old, safe behaviour.
    async fn tab_needs_focus_emulation(&self, session_id: &str) -> bool {
        let reply = tokio::time::timeout(
            std::time::Duration::from_millis(1000),
            self.client.send_command(
                "Runtime.evaluate",
                Some(json!({ "expression": "document.visibilityState", "returnByValue": true })),
                Some(session_id),
            ),
        )
        .await;
        match reply {
            Ok(Ok(reply)) => needs_focus_emulation(Some(&reply)),
            _ => true,
        }
    }

    /// Before chrome-use brings `front` (a target or session id) forward in
    /// a launched browser, give every other tab focus emulation: the tab now
    /// in front may have none (see `enable_domains`), and once hidden it
    /// would stop rendering. Turning it on while the tab is still visible
    /// changes nothing the page can see; on a tab that already has it,
    /// Chrome ignores the request.
    async fn emulate_focus_on_other_tabs(&self, front: &str) {
        if self.emulates_focus_unconditionally() || super::interaction::keeps_pages_hidden() {
            return;
        }
        for page in self
            .pages
            .iter()
            .filter(|p| p.target_type == "page" && p.target_id != front && p.session_id != front)
        {
            let _ = self
                .client
                .send_command(
                    "Emulation.setFocusEmulationEnabled",
                    Some(json!({ "enabled": true })),
                    Some(&page.session_id),
                )
                .await;
        }
    }

    /// Enable domains on a direct page connection (no session_id needed).
    async fn enable_domains_direct(&self) -> Result<(), String> {
        self.client
            .send_command_no_params("Page.enable", None)
            .await?;
        // See `enable_domains`: `Runtime.enable` is a CDP fingerprint, gated on opt-in.
        if self.capture_console {
            self.client
                .send_command_no_params("Runtime.enable", None)
                .await?;
        }
        let _ = self
            .client
            .send_command_no_params("Runtime.runIfWaitingForDebugger", None)
            .await;
        self.client
            .send_command_no_params("Network.enable", None)
            .await?;
        Ok(())
    }

    /// Index of the session's active page, resolved through the pinned
    /// `active_target_id` (stable across reorder/removal/passive discovery) and
    /// falling back to `active_page_index` when nothing is pinned or the pin is
    /// gone. This is what keeps commands on the tab the agent actually opened.
    fn resolved_active_index(&self) -> usize {
        resolve_active_index(
            &self.pages,
            self.active_target_id.as_deref(),
            self.active_page_index,
        )
    }

    /// Whether the resolved active page is a tab THIS session created (via
    /// `Target.createTarget` — `tab new`, `ensure_page`, or the first `open`).
    /// On the shared real browser a fresh session also passively attaches to the
    /// user's existing tabs; those are NOT owned, and navigating one would
    /// clobber the user's page. Used to gate `navigate` on the relay.
    fn active_is_drivable(&self) -> bool {
        active_index_is_drivable(
            &self.pages,
            self.active_target_id.as_deref(),
            self.active_page_index,
            &self.owned_targets(),
        )
    }

    /// Whether [`Self::navigate`] would open a fresh owned tab instead of
    /// navigating the active one (a connected browser whose active tab this
    /// session neither created nor adopted).
    pub fn navigate_opens_own_tab(&self) -> bool {
        self.browser_process.is_none() && !self.active_is_drivable()
    }

    /// The tabs this session drives but did not create (taken with `adopt`):
    /// `close` deliberately leaves them open, and says so. Empty for a
    /// browser this session launched, whose tabs all close with it.
    pub fn adopted_pages_summary(&self) -> Vec<Value> {
        if self.browser_process.is_some() {
            return Vec::new();
        }
        self.pages
            .iter()
            .filter(|p| {
                self.adopted_targets.contains(&p.target_id)
                    && !self.created_targets.contains(&p.target_id)
                    && p.target_id != "provider-page"
            })
            .map(|p| {
                json!({
                    "tabId": format_tab_id(p.tab_id),
                    "targetId": p.target_id,
                    "url": p.url,
                })
            })
            .collect()
    }

    /// The adopted tabs that left the session's list earlier and did not come
    /// back (the user closed them, or the browser stopped listing them).
    /// `close` names them, so an agent that finds one missing afterwards does
    /// not take it for a tab the close took (#993).
    pub fn adopted_tabs_gone_earlier(&self) -> Vec<Value> {
        let mut gone: Vec<(&String, &DroppedTab)> = self
            .dropped_tabs
            .iter()
            .filter(|(target, tab)| {
                tab.adopted && !self.pages.iter().any(|p| p.target_id == **target)
            })
            .collect();
        gone.sort_by_key(|(_, tab)| tab.tab_id);
        gone.into_iter()
            .map(|(target, tab)| {
                json!({
                    "tabId": format_tab_id(tab.tab_id),
                    "targetId": target,
                    "title": tab.title,
                    "url": tab.url,
                })
            })
            .collect()
    }

    /// What the session knows of each tab it created, by target id: for a
    /// close that runs over another connection and learns only target ids.
    pub fn created_tab_details(&self) -> HashMap<String, Value> {
        self.created_targets
            .iter()
            .map(|t| (t.clone(), self.tab_descriptor(t)))
            .collect()
    }

    /// Targets this session owns for command resolution: tabs it created PLUS
    /// tabs it explicitly adopted. (Adopted tabs are owned-for-driving but, unlike
    /// created ones, never auto-closed — see `adopted_targets`.)
    fn owned_targets(&self) -> HashSet<String> {
        self.created_targets
            .union(&self.adopted_targets)
            .cloned()
            .collect()
    }

    fn persist_created_targets(&self) -> Result<(), String> {
        if self.browser_process.is_none() {
            if let Some(session) = DAEMON_SESSION.get() {
                // The Chrome tab ids go with the targets (#899), so a later
                // daemon can still read back a tab closed while none ran.
                let tabs = self.known_chrome_tabs();
                crate::connection::write_created_targets_with_tabs(
                    session,
                    &self.ws_url,
                    &self.created_targets,
                    &tabs,
                )
                .map_err(|error| {
                    format!("Failed to persist tab ownership for session {session}: {error}")
                })?;
                if let Ok(mut persisted) = self.persisted_chrome_tabs.lock() {
                    *persisted = tabs;
                }
            }
        }
        Ok(())
    }

    /// Save the Chrome tab ids of the session's created tabs when they have
    /// changed since the last save (#899): a tab's id is known only once its
    /// relay session is attached, after its target was first recorded, and a
    /// replaced tab moves to a new id. Called after every command, so the
    /// record has them before the daemon can idle out. Writes nothing when
    /// nothing changed, and never for a launched browser or a session with no
    /// created tabs.
    /// Keep the session's adoption record in step with `adopted_targets`, so a
    /// restarted daemon of this session drives the tabs it adopted again
    /// (they are otherwise refused, see [`register_scoped_target_ownership`]).
    pub(crate) fn sync_persisted_adopted_targets(&self) {
        if self.browser_process.is_some() {
            return;
        }
        let Some(session) = adoption_session() else {
            return;
        };
        let Ok(mut persisted) = self.persisted_adopted.lock() else {
            return;
        };
        let named: HashSet<String> = self
            .named_adoptions
            .intersection(&self.adopted_targets)
            .cloned()
            .collect();
        if persisted.0 == self.adopted_targets && persisted.1 == named {
            return;
        }
        match crate::connection::write_adopted_targets(
            &session,
            &self.ws_url,
            &self.adopted_targets,
            &named,
        ) {
            Ok(()) => *persisted = (self.adopted_targets.clone(), named),
            Err(error) => eprintln!("Failed to record adopted tabs for session {session}: {error}"),
        }
    }

    pub(crate) fn sync_persisted_chrome_tabs(&self) {
        if self.browser_process.is_some() || self.created_targets.is_empty() {
            return;
        }
        let known = self.known_chrome_tabs();
        let unchanged = self
            .persisted_chrome_tabs
            .lock()
            .map(|persisted| *persisted == known)
            .unwrap_or(true);
        if unchanged {
            return;
        }
        if let Err(error) = self.persist_created_targets() {
            eprintln!("{error}");
        }
    }

    fn remember_created_target(&mut self, target_id: &str) {
        if self.created_targets.insert(target_id.to_string()) {
            if let Err(error) = self.persist_created_targets() {
                eprintln!("{error}");
            }
        }
    }

    fn forget_created_target(&mut self, target_id: &str) -> Result<bool, String> {
        let removed = self.created_targets.remove(target_id);
        if removed {
            if let Err(error) = self.persist_created_targets() {
                self.created_targets.insert(target_id.to_string());
                return Err(error);
            }
        }
        Ok(removed)
    }

    /// A tab is leaving `pages` while the session still owns or drives it: keep
    /// what it was, for `close` to name, and a created one's relay Chrome tab
    /// id, so `close` can read it back by exact id.
    fn remember_dropped_tab(&mut self, pos: usize) {
        let page = &self.pages[pos];
        let created = self.created_targets.contains(&page.target_id);
        if created || self.adopted_targets.contains(&page.target_id) {
            self.dropped_tabs.insert(
                page.target_id.clone(),
                DroppedTab {
                    tab_id: page.tab_id,
                    label: page.label.clone(),
                    url: page.url.clone(),
                    title: page.title.clone(),
                    adopted: !created,
                },
            );
        }
        if created {
            if let Some(tab) = relay_chrome_tab_id(&page.session_id) {
                self.dropped_chrome_tabs.insert(page.target_id.clone(), tab);
            }
        }
    }

    /// Drop the page bound to `session_id` from the tracked list — used when the
    /// relay reports its tab is gone (issue #35) so the stale entry can't keep
    /// resolving as active. Keeps persisted created ownership so a later daemon
    /// can recover an orphan if the relay falsely reported it gone.
    fn drop_page_by_session(&mut self, session_id: &str) {
        let Some(pos) = self.pages.iter().position(|p| p.session_id == session_id) else {
            return;
        };
        let target_id = self.pages[pos].target_id.clone();
        self.remember_dropped_tab(pos);
        self.pages.remove(pos);
        self.adopted_targets.remove(&target_id);
        if self.active_target_id.as_deref() == Some(target_id.as_str()) {
            self.active_target_id = None;
        }
        self.active_page_index =
            active_page_index_after_removal(self.active_page_index, pos, self.pages.len());
    }

    /// The active page's last-known URL from cached page state — NO CDP round
    /// trip (so it never hangs, even when the relay is dead). Best-effort, "" if
    /// unknown. Used for cheap friction logging where calling `get_url` would
    /// block on exactly the failures we want to record.
    pub fn cached_active_url(&self) -> String {
        let idx = resolve_active_index(
            &self.pages,
            self.active_target_id.as_deref(),
            self.active_page_index,
        );
        self.pages
            .get(idx)
            .map(|p| p.url.clone())
            .unwrap_or_default()
    }

    /// Pin the current active page by target_id so later commands stick to it.
    /// Call after any explicit open / tab new / tab switch.
    fn pin_active_target(&mut self) {
        self.active_target_id = self
            .pages
            .get(self.active_page_index)
            .map(|p| p.target_id.clone());
    }

    pub fn active_session_id(&self) -> Result<&str, String> {
        let idx = strict_session_index(
            &self.pages,
            self.active_target_id.as_deref(),
            self.active_page_index,
            self.browser_process.is_none(),
            &self.owned_targets(),
        )?;
        self.pages
            .get(idx)
            .map(|p| p.session_id.as_str())
            .ok_or_else(|| "No active page".to_string())
    }

    /// Whether this manager is driving the user's real Chrome through the
    /// `ab-connect` extension relay (vs. a launched / direct-CDP browser). Public
    /// mirror of the relay gate used internally (`agent_group().is_some()`), so the
    /// daemon dispatcher can scope relay-only recovery (the stale-session retry)
    /// without reaching into private internals.
    /// For a browser this daemon launched: whether its real argv had
    /// `--headless`. `None` when the browser was not launched here.
    pub fn launched_headless(&self) -> Option<bool> {
        self.browser_process
            .as_ref()
            .map(BrowserProcess::spawned_headless)
    }

    pub fn on_relay(&self) -> bool {
        self.agent_group().is_some()
    }

    /// Inspect Windows relay window state before any screenshot capture. An
    /// explicit restoration is limited to the bound tab's existing window.
    pub async fn prepare_screenshot_window(
        &self,
        allow_restore: bool,
    ) -> Result<Option<Value>, String> {
        if !self.on_relay() {
            if allow_restore {
                return Err(
                    "screenshot_window_restore_unavailable: Windows extension relay only".into(),
                );
            }
            return Ok(None);
        }
        let result = self
            .client
            .send_command(
                "ABExt.prepareScreenshot",
                Some(serde_json::json!({ "allowWindowRestore": allow_restore })),
                Some(self.active_session_id()?),
            )
            .await;
        match result {
            Ok(value) => validate_screenshot_window_preparation(value, allow_restore).map(Some),
            Err(error) if extension_method_unsupported(&error, "ABExt.prepareScreenshot") => {
                if allow_restore {
                    return Err("screenshot_window_restore_unavailable: update the extension to 0.5.101 or later".into());
                }
                Ok(Some(serde_json::json!({
                    "available": false,
                    "restored": false,
                    "warning": "Screenshot window preflight is unavailable on this extension; legacy capture behavior applies. Update the extension for minimized-window detection."
                })))
            }
            Err(error) => Err(screenshot_window_preparation_error(error, allow_restore)),
        }
    }

    /// How a click's focus watch (#468) tells that the browser has a tab the
    /// click opened, and the pid of a browser this daemon launched. `None`
    /// where Chrome cannot be on this machine's screen or a new tab cannot be
    /// told: a headless or remote browser, or a relay extension that cannot
    /// list tabs (`relay_before` is `None`).
    pub fn focus_watch_probe(
        &self,
        before: &HashSet<String>,
        relay_before: Option<&RelayTabBaseline>,
    ) -> Option<(super::focus_restore::NewTabProbe, Option<i32>)> {
        use super::focus_restore::NewTabProbe;
        match &self.browser_process {
            Some(BrowserProcess::Chrome(p)) if !p.headless => Some((
                NewTabProbe::Targets(before.clone()),
                i32::try_from(p.pid()).ok(),
            )),
            Some(_) => None,
            None if self.on_relay() => {
                // The session's own tabs, plus the clicked tab even when it is
                // a user tab taken with `tab adopt`: its pop-up still raises
                // Chrome over the user's app.
                let mut ours = self.relay_own_chrome_tabs();
                let clicked = self.active_session_id().ok().and_then(relay_chrome_tab_id);
                ours.extend(clicked);
                relay_before.map(|b| {
                    (
                        NewTabProbe::RelayTabs {
                            before: b.tab_ids().clone(),
                            ours,
                            clicked,
                        },
                        None,
                    )
                })
            }
            None => None,
        }
    }

    /// The browser pids whose window lists may own a native dialog (the
    /// TLS certificate picker): the browser this daemon launched, or (on
    /// the relay, where this daemon did not launch Chrome) the Chrome
    /// processes pgrep finds. Empty where no local Chrome can own a
    /// window, e.g. Lightpanda.
    pub fn candidate_browser_pids(&self) -> Vec<u32> {
        match &self.browser_process {
            Some(BrowserProcess::Chrome(p)) => vec![p.pid()],
            Some(BrowserProcess::Lightpanda(_)) => Vec::new(),
            None if self.on_relay() => super::native_dialog::pgrep_browser_pids(),
            None => Vec::new(),
        }
    }

    /// Whether this session drives the shared relay Chrome that the daemon
    /// did not launch: there a native dialog window can belong to another
    /// session's tab, so picker actions need an ownership check
    /// ([`relay_owns_window`]).
    pub fn shares_relay_browser(&self) -> bool {
        self.browser_process.is_none() && self.on_relay()
    }

    /// Whether the relay Chrome's open picker at `picker` bounds belongs to a
    /// tab this session drives. The picker is a native window without its own
    /// Chrome tab, and Chrome's `windowId` space is not the Core Graphics one,
    /// so ownership is established by geometry: the picker sits centred over
    /// the window that opened it, and exactly one window may contain the
    /// picker's centre (CG bounds cannot separate profiles inside one browser
    /// process, so a second containing window fails closed). That window must
    /// hold a tab this session created or adopted and bind to the same Chrome
    /// process (`owner_pid`) as the picker, so a Beta/Canary picker inside
    /// this window is refused. Because `chrome.windows.getAll` is
    /// profile-filtered, the Core Graphics window list (not profile-filtered)
    /// must show exactly one window other than the picker containing the
    /// picker's centre, and it must be the owned window: another profile's
    /// overlapping window fails closed. Several processes matching the window,
    /// an unreadable candidate window list, unreadable window rows (optional
    /// Chrome API fields) and unreadable tab lists all fail closed, as does
    /// no candidate window at all.
    pub async fn relay_owns_picker(
        &self,
        picker: &super::native_dialog::DialogBounds,
        owner_pid: u32,
        picker_window_id: u32,
    ) -> bool {
        let owned = relay_created_chrome_tabs(&self.pages, &self.owned_targets());
        if owned.is_empty() {
            return false;
        }
        let Ok(answer) = self
            .chrome_call("windows", "getAll", json!([{ "windowTypes": ["normal"] }]))
            .await
        else {
            return false;
        };
        let Some(windows) = answer.as_array() else {
            return false;
        };
        let centre_x = picker.x + picker.width / 2.0;
        let centre_y = picker.y + picker.height / 2.0;
        // Unreadable rows could hide the parent window: fail closed.
        let Some(contained) = point_containing_windows(windows, centre_x, centre_y) else {
            return false;
        };
        // Exactly one window may contain the picker's centre: CG bounds and
        // the window list cannot separate profiles inside one browser
        // process, so a second containing window means the picker may belong
        // to another profile's tab and the gate refuses instead of guessing.
        if contained.len() != 1 {
            return false;
        }
        let mut contained_owned = Vec::new();
        let mut owned_rects: Vec<(f64, f64, f64, f64)> = Vec::new();
        for (window_id, rect) in &contained {
            let owned_flag = match self
                .chrome_call("tabs", "query", json!([{ "windowId": *window_id }]))
                .await
            {
                Ok(tabs) => tabs.as_array().is_some_and(|tabs| {
                    tabs.iter().any(|tab| {
                        tab.get("id")
                            .and_then(Value::as_i64)
                            .is_some_and(|id| owned.contains(&id))
                    })
                }),
                // An unreadable window claims nothing: fail closed.
                Err(_) => false,
            };
            if owned_flag {
                owned_rects.push(*rect);
            }
            contained_owned.push(owned_flag);
        }
        if !matches!(picker_owner_verdict(&contained_owned), PickerOwner::Owned) {
            return false;
        }
        // Bind the owned parent window to a browser instance: the picker must
        // belong to the same Chrome process, so a picker from another instance
        // (Beta, Canary) that happens to lie inside this window is refused.
        let pids = super::native_dialog::pgrep_browser_pids();
        let bound = owned_rects.iter().all(|rect| {
            pid_for_rect(rect, &pids, |pid| {
                super::native_dialog::all_window_rects(pid).map(|rects| {
                    rects
                        .into_iter()
                        .map(|(_, b)| (b.x, b.y, b.width, b.height))
                        .collect()
                })
            }) == Some(owner_pid)
        });
        if !bound {
            return false;
        }
        // Rule out a parent window from another profile: `chrome.windows.getAll`
        // is profile-filtered, but the Core Graphics window list is not, so
        // exactly one CG window other than the picker itself must contain the
        // picker's centre, and it must be the owned window.
        let owned = owned_rects[0];
        let Some(rects) = super::native_dialog::all_window_rects(owner_pid) else {
            return false;
        };
        let cg_rects: Vec<CgWindow> = rects
            .into_iter()
            .map(|(id, b)| (id, (b.x, b.y, b.width, b.height)))
            .collect();
        single_cross_profile_parent(
            &cg_rects,
            picker_window_id,
            &(picker.x, picker.y, picker.width, picker.height),
            &owned,
        )
    }

    /// Whether a click here may take over a `target=_blank` link and open it
    /// in a background tab of this session (#468, opt-in with
    /// AGENT_BROWSER_BACKGROUND_LINKS): only on the relay (the
    /// user's own Chrome), and only in a tab the session created. A link in a
    /// user tab taken with `tab adopt` opens the user's tab, as before (#460).
    pub fn click_may_open_links_itself(&self) -> bool {
        self.browser_process.is_none()
            && self.on_relay()
            && clicked_tab_is_created(self.active_target_id().ok(), &self.created_targets)
    }

    /// Non-destructive recovery for a stale relay session (OAuth-popup logins,
    /// issue #58). On the extension relay a cross-process navigation (an OAuth/SSO
    /// redirect, `display=popup` + `response_mode=form_post`) can swap the renderer
    /// and rotate the CDP sessionId while Chrome keeps the SAME `targetId` for the
    /// tab. The cached `cb-tab-<id>` session then goes stale and every command keyed
    /// off it fails ("its tab is gone").
    ///
    /// Re-discover the live target set and re-attach to the SAME pinned
    /// `active_target_id` to pick up its current (rotated) sessionId — WITHOUT
    /// creating a new tab, so an in-flight OAuth opener window (the x.com page about
    /// to receive the id_token via postMessage) is never discarded. The pinned
    /// target is protected from pruning, and on the relay the targetId is stable
    /// across the renderer swap, so this is unambiguous. Errors only when the target
    /// genuinely vanished (closed for real), leaving the caller to fall back.
    ///
    /// Relay-only: off the relay sessions don't rotate this way and the direct-CDP
    /// path has no `agent_group`, so callers gate this on `on_relay()`.
    pub async fn reattach_active_session(&mut self) -> Result<(), String> {
        let target_id = target_id_for_reattach(self.active_target_id.as_deref())?;
        // Refresh the live target set first (updates url/title, drops only
        // genuinely-gone tabs — the pinned active target is debounce-protected, so
        // a single flaky snapshot during the swap can't prune it). Best-effort: a
        // failed resync shouldn't abort the re-attach below.
        self.resync_targets().await.ok();
        // The pin must still resolve to a tracked tab. If resync pruned it the tab
        // is genuinely gone and the caller should fall back to opening a fresh one.
        if !self.pages.iter().any(|p| p.target_id == target_id) {
            return Err(BOUND_TAB_GONE.to_string());
        }
        // Re-attach to the SAME target to obtain its current sessionId. On the relay
        // this is keyed by tabId, so it returns the live `cb-tab-<id>` session even
        // after the renderer swap.
        let attach: AttachToTargetResult = self
            .client
            .send_command_typed(
                "Target.attachToTarget",
                &AttachToTargetParams {
                    target_id: target_id.clone(),
                    flatten: true,
                },
                None,
            )
            .await?;
        // Rebind the tracked page to the fresh session and re-enable domains on it.
        if let Some(page) = self.pages.iter_mut().find(|p| p.target_id == target_id) {
            page.session_id = attach.session_id.clone();
        }
        // Do not synchronously initialize Page/Network domains here. Over the
        // extension relay those page-scoped commands wait on the renderer and
        // can hang for a white-screen tab whose main thread is blocked. The
        // extension arms domains best-effort after registering the stable
        // session; the next requested operation remains the liveness probe.
        Ok(())
    }

    pub async fn navigate(&mut self, url: &str, wait_until: WaitUntil) -> Result<Value, String> {
        self.navigate_from(url, wait_until, None).await
    }

    /// [`navigate`](Self::navigate) as if a link on `referrer.0` had been
    /// followed: `Page.navigate` carries the referrer and its policy. Over the
    /// relay a navigation with a referrer goes through CDP rather than
    /// `chrome.tabs.update`, which cannot send one (ab-connect 0.5.31; an
    /// older extension drops the referrer).
    pub async fn navigate_from(
        &mut self,
        url: &str,
        wait_until: WaitUntil,
        referrer: Option<(String, &'static str)>,
    ) -> Result<Value, String> {
        let nav_params = || PageNavigateParams {
            url: url.to_string(),
            referrer: referrer.as_ref().map(|r| r.0.clone()),
            referrer_policy: referrer.as_ref().map(|r| r.1.to_string()),
        };
        // Refuse privileged Chrome pages on the relay BEFORE navigating (#213).
        // The extension cannot attach a debugger to chrome:// / chrome-extension://
        // / devtools://, so driving the session tab there did not fail — it
        // silently made the tab unrecoverable ("the tab this command was driving
        // is gone"), and `tab select` could not revive it; only an AppleScript
        // navigation plus `tab adopt` got it back. A refusal the caller can read
        // is strictly better than a dead tab it has to rescue.
        //
        // Only on the relay: a browser process we launched ourselves is
        // unrestricted, and `chrome://` there is legitimate.
        if self.agent_group().is_some() && is_internal_chrome_target(url) {
            return Err(format!(
                "refusing to navigate the session tab to a privileged Chrome page ({url}). \
                 The extension relay cannot attach to chrome:// / chrome-extension:// / \
                 devtools:// pages, and navigating there leaves the tab unrecoverable. \
                 Open it by hand, or use `tab adopt <url-substring>` to drive a tab that \
                 is already on it."
            ));
        }
        // On the shared real browser (extension relay), a fresh session only
        // passively attached to the user's existing tabs — it doesn't own any. The
        // pre-fix code made one of those the active tab, so the first `open` then
        // navigated (clobbered) the user's page: in dogfooding an `open` replaced a
        // half-filled form with the target site. If the active tab isn't one we
        // created, open our own tab in this session's group and navigate THAT, so
        // the user's (and other sessions') tabs are never hijacked. This applies
        // to raw CDP too; only a browser process we launched is unrestricted.
        //
        // Over the relay, navigating an existing tab goes through the
        // extension (`chrome.tabs.update`, or `chrome.debugger`'s
        // `Page.navigate`), and Chrome sends that document request with
        // `Sec-Fetch-Site: cross-site` and no referrer, even to the same
        // origin: no person's navigation looks like that. Typing in the
        // address bar sends `none`, a link click `same-origin` (or
        // `cross-site` with a referrer). So, without a referrer to send:
        //   - a session with no tab of its own, or only the blank tab the
        //     daemon opened on connect, opens a tab AT the URL (`none`, one
        //     history entry), unless session setup must reach the first
        //     document first;
        //   - a same-origin destination is reached from the page itself,
        //     like a link click (`same-origin`, `?1`, referrer), keeping the
        //     tab's history and sessionStorage.
        // Anything else navigates the tab in place as before.
        let relay = self.agent_group().is_some();
        if referrer.is_none()
            && !self.setup_pending
            && (self.navigate_opens_own_tab()
                || replace_connect_blank(relay, self.active_is_blank_scratch(), url))
        {
            return self.open_own_tab_at(url, wait_until).await;
        }
        // Navigated in place from here on: no longer the connect-time blank.
        self.connect_scratch = None;
        if self.navigate_opens_own_tab() {
            self.tab_new(None, None).await?;
        }
        if relay && referrer.is_none() {
            if let Some(done) = self.try_in_page_jump(url, wait_until).await? {
                return Ok(done);
            }
        }
        let mut session_id = self.active_session_id()?.to_string();
        let mut lifecycle_rx = self.client.subscribe();
        // A second receiver only for commit evidence: the lifecycle wait reads
        // and discards every other event on its own receiver.
        let mut commit_rx = self.client.subscribe();
        // Carries a graceful-degradation note when navigation didn't complete
        // cleanly but the page is usable anyway (issues #10, #126). Surfaced to the
        // CLI in the response so the agent knows to expect a still-rendering page.
        let mut nav_warning: Option<String> = None;
        let mut observed_url: Option<String> = None;
        // `false` when that page is usable but nothing ties it to this
        // navigation; reported as `commit: "unverified"` (#502, option C).
        let mut commit_verified = true;
        // Direct CDP: the main frame's loader before this navigation, so a
        // `Page.navigate` that times out can tell a frame still holding the
        // previous document (an error) from one whose commit is merely
        // unknown. The relay has no loader evidence, so none is read there.
        let previous: Option<(String, String)> = if self.on_relay() {
            None
        } else {
            tokio::time::timeout(
                Duration::from_millis(2_000),
                self.client
                    .send_command("Page.getFrameTree", None, Some(&session_id)),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .and_then(|t| {
                let frame = t.pointer("/frameTree/frame")?;
                let loader = frame.get("loaderId").and_then(Value::as_str)?;
                let url = frame.get("url").and_then(Value::as_str).unwrap_or("");
                Some((loader.to_string(), url.to_string()))
            })
        };
        let previous_loader = previous.as_ref().map(|(l, _)| l.clone());
        let nav_started = std::time::Instant::now();

        let nav_result: PageNavigateResult = match self
            .client
            .send_command_typed("Page.navigate", &nav_params(), Some(&session_id))
            .await
        {
            Ok(r) => r,
            // Auto-reattach when the bound tab is gone (issue #35). On the shared
            // real browser the human can close/swap the agent's tab, and a
            // cross-process nav can destroy the target without a re-attachable
            // tabId — both leave the cached `cb-tab-<id>` session stale, so every
            // command (including `open`) failed on it and only `tab new`
            // recovered. The relay error literally says "re-open your target URL
            // to re-attach"; fulfil that here: drop the dead page, open a fresh
            // owned tab in this session's group, and navigate THAT. Gated on the
            // relay (`agent_group`) and on the explicit navigation intent — read
            // commands deliberately still fail loudly rather than silently
            // recover onto a blank tab and return wrong data (issue #8.1).
            Err(e) if self.agent_group().is_some() && is_stale_target_error(&e) => {
                // Non-destructive recovery FIRST (issue #58): the relay keeps the
                // targetId stable across a cross-process nav (only the sessionId
                // rotates), so re-attach to the SAME tab and retry the navigate on
                // it. This preserves an in-flight OAuth opener window that the old
                // drop+`tab new` path would have destroyed (killing the popup login
                // mid-handshake). Only if the target is genuinely gone fall back to
                // the original behaviour: drop the dead page and open a fresh owned
                // tab to navigate (issue #35).
                match self.reattach_active_session().await {
                    Ok(()) => {
                        session_id = self.active_session_id()?.to_string();
                    }
                    Err(_) => {
                        self.drop_page_by_session(&session_id);
                        self.tab_new(None, None).await?;
                        session_id = self.active_session_id()?.to_string();
                    }
                }
                lifecycle_rx = self.client.subscribe();
                commit_rx = self.client.subscribe();
                self.client
                    .send_command_typed("Page.navigate", &nav_params(), Some(&session_id))
                    .await?
            }
            // The `Page.navigate` CDP command itself timed out (issue #126). On a
            // very large server-rendered page (a huge diff/table/log) Chrome holds
            // the navigate result open until the giant document commits+loads, so
            // the command blows past its budget even though the navigation *did*
            // start. `Page.navigate` never answered, so there is no loader id to
            // tie a commit to: the commit is unknown, whatever the tab's host
            // (#502). The same decision as an unfinished lifecycle wait applies:
            // a clearly usable page continues with `commit: "unverified"` and
            // its real address; anything else is `navigation_incomplete:`.
            Err(e) if is_command_timeout_error(&e) => {
                // Elapsed is the navigate call itself; the follow-up checks
                // are bounded and not counted in it.
                let elapsed_ms = nav_started.elapsed().as_millis() as u64;
                // Direct CDP: Chrome holds the page's protocol messages while
                // a navigation is pending, so the frame tree cannot be read
                // now. But the Page domain reports every main-frame commit,
                // whichever navigation made it: if none arrived since the
                // open, the frame still holds the loader read before it, so
                // the page is provably the previous document (an error, never
                // option C). A lagged receiver proves nothing.
                let still_previous = match &previous {
                    Some((loader, prev_url))
                        if main_frame_commit_seen(&mut commit_rx, &session_id) == Some(false) =>
                    {
                        Some(json!({ "frameTree": { "frame": {
                            "loaderId": loader, "url": prev_url } } }))
                    }
                    _ => None,
                };
                // Otherwise the browser's own record of the tab's address,
                // which needs no answer from the page.
                let target_id = self.active_target_id().ok();
                let client = &self.client;
                let address = async move {
                    if let Some(tree) = still_previous {
                        return Ok(tree);
                    }
                    let tid = target_id.ok_or_else(|| "no active target".to_string())?;
                    let info = client
                        .send_command(
                            "Target.getTargetInfo",
                            Some(json!({ "targetId": tid })),
                            None,
                        )
                        .await?;
                    let url = info
                        .pointer("/targetInfo/url")
                        .and_then(Value::as_str)
                        .filter(|u| !u.is_empty());
                    Ok::<Value, String>(json!({ "frameTree": { "frame": { "url": url } } }))
                };
                let continued = resolve_incomplete_navigation_after(
                    url,
                    wait_until,
                    super::cdp::client::CDP_COMMAND_TIMEOUT.as_millis() as u64,
                    elapsed_ms,
                    &e,
                    None,
                    previous_loader.as_deref(),
                    None,
                    self.evaluate_simple(LOAD_PROGRESS_JS),
                    address,
                )
                .await?;
                commit_verified = continued.commit_verified;
                observed_url = Some(continued.observed_url);
                nav_warning = Some(continued.warning);
                PageNavigateResult {
                    frame_id: String::new(),
                    loader_id: None,
                    error_text: None,
                    relay_fallback: None,
                }
            }
            Err(e) => return Err(e),
        };

        if let Some(fallback) = nav_result.recovery_metadata() {
            nav_warning = Some(format!(
                "The page renderer did not answer `Page.navigate` within the relay budget; \
                 navigation recovered through {} without restarting the session.",
                fallback.method
            ));
        }

        if let Some(ref error_text) = nav_result.error_text {
            // `data:` URLs abort over the extension relay: chrome.debugger /
            // chrome.tabs can't drive a top-frame data: navigation, so it comes
            // back net::ERR_ABORTED on an about:blank tab. Explain it instead of
            // leaking the cryptic code (data: works fine under `--launch`).
            if url.starts_with("data:") && error_text.contains("ERR_ABORTED") {
                return Err(format!(
                    "Navigation failed: {error_text}. Chrome blocks top-frame `data:` URLs over \
                     the extension relay — use a real http(s):// or file:// URL, or run with \
                     `--launch` (where data: URLs work)."
                ));
            }
            return Err(format!("Navigation failed: {}", error_text));
        }

        // Only wait for lifecycle events if Chrome created a new loader (full navigation).
        // If loader_id is None, it was a same-document navigation (e.g., hash routing)
        // which does not fire Page.loadEventFired or Page.domContentEventFired.
        if nav_result.loader_id.is_some() && wait_until != WaitUntil::None {
            let wait_started = std::time::Instant::now();
            if let Err(e) = self
                .wait_for_lifecycle(
                    wait_until,
                    &session_id,
                    &mut lifecycle_rx,
                    self.default_timeout_ms,
                )
                .await
            {
                if is_debugger_access_denied(&e) {
                    return Err(e);
                }
                // The lifecycle event (e.g. `load`) did not arrive. On SPAs this
                // is common — a long-pending XHR or a stuck sub-resource holds
                // `load` open long after the DOM is interactive (issue #10), so a
                // committed navigation with a ready DOM is success with a
                // warning. When nothing ties the tab's document to this
                // navigation (over the relay, never) but that document is
                // clearly usable, it is success with an "unverified" warning
                // naming its real address (#502, option C). Anything else is
                // an error that says what is known: the real elapsed time and
                // error, commit from this navigation's loader, and what the
                // tab reports. The bare "Operation timed out" this used to
                // collapse into said none of that.
                let elapsed_ms = wait_started.elapsed().as_millis() as u64;
                let commit_event =
                    main_frame_commit(&mut commit_rx, &session_id, nav_result.loader_id.as_deref());
                let continued = resolve_incomplete_navigation(
                    url,
                    wait_until,
                    self.default_timeout_ms,
                    elapsed_ms,
                    &e,
                    nav_result.loader_id.as_deref(),
                    commit_event,
                    self.evaluate_simple(LOAD_PROGRESS_JS),
                    self.client
                        .send_command("Page.getFrameTree", None, Some(&session_id)),
                )
                .await?;
                commit_verified = continued.commit_verified;
                observed_url = Some(continued.observed_url);
                nav_warning = Some(continued.warning);
            }
        }

        // Genuine timeout recovery must not immediately issue two more renderer
        // reads and turn an 8-second recovery into roughly 24 seconds. Normal
        // browser-level navigation, like direct CDP, reads the final URL/title
        // after the lifecycle wait rather than returning pre-redirect metadata.
        let (page_url, title) = match nav_result.recovery_metadata() {
            Some(fallback) => (
                if fallback.url.is_empty() {
                    url.to_string()
                } else {
                    fallback.url.clone()
                },
                sanitize_title(&fallback.title),
            ),
            None => {
                let current_url = self.get_url().await;
                if let Err(error) = &current_url {
                    if is_debugger_access_denied(error) {
                        return Err(error.clone());
                    }
                }
                let title = self.get_title().await;
                if let Err(error) = &title {
                    if is_debugger_access_denied(error) {
                        return Err(error.clone());
                    }
                }
                (
                    current_url.unwrap_or_else(|_| {
                        observed_url
                            .clone()
                            .filter(|u| !u.is_empty())
                            .unwrap_or_else(|| url.to_string())
                    }),
                    title.unwrap_or_default(),
                )
            }
        };

        // A navigation Chrome could not complete still "loads" its error page.
        // Keep the tab (it is the session's, and recoverable) but do not report
        // the page that was asked for as opened.
        if let Some(error) = self.failed_load_error(url, &page_url).await {
            self.active_page_index = self.resolved_active_index();
            if let Some(page) = self.pages.get_mut(self.active_page_index) {
                page.url = page_url.clone();
                page.title = sanitize_title(&title);
            }
            self.pin_active_target();
            return Err(error);
        }

        // Track visited origin for cross-origin localStorage collection in save_state
        if let Ok(parsed) = url::Url::parse(&page_url) {
            let origin = parsed.origin().ascii_serialization();
            if origin != "null" {
                self.visited_origins.insert(origin);
            }
        }

        // An explicit `open`/navigate IS the "explicit open" the pin invariant is
        // built around (see `active_target_id`). On the relay path `open` reuses an
        // existing tab via this method rather than `add_page`, so without pinning
        // here `active_target_id` stayed `None` and the session rode the fragile
        // `active_page_index` — a later passive tab close/reorder then drifted
        // `eval`/`get url`/`snapshot` onto a foreign tab between commands (issue
        // #14). Sync the index to the resolved active page, then pin it by stable
        // target_id so subsequent commands stick to the tab we just navigated.
        self.active_page_index = self.resolved_active_index();
        if let Some(page) = self.pages.get_mut(self.active_page_index) {
            page.url = page_url.clone();
            page.title = sanitize_title(&title);
        }
        self.pin_active_target();

        // `navigate` (unlike `tab new`) reaches here after opening a fresh owned
        // tab when the active tab wasn't session-owned — which strands the
        // daemon's about:blank scratch. Sweep it now that a real page is open,
        // keeping the tab we just navigated. (relay-only; gated inside helper)
        if page_url != "about:blank" {
            if let Some(keep) = self
                .pages
                .get(self.active_page_index)
                .map(|p| p.target_id.clone())
            {
                self.close_leftover_blank_scratch(&keep).await;
            }
        }

        let mut out = json!({ "url": page_url, "title": title });
        if let Some(w) = nav_warning {
            out["warning"] = json!(w);
        }
        if !commit_verified {
            out["commit"] = json!("unverified");
        }
        Ok(out)
    }

    /// [`navigate_from`](Self::navigate_from) when the session has no tab of
    /// its own to navigate: create one with the URL as its first document,
    /// then wait for `wait_until` on it. The answer has `navigate`'s shape.
    async fn open_own_tab_at(&mut self, url: &str, wait_until: WaitUntil) -> Result<Value, String> {
        let started = std::time::Instant::now();
        let created = self.tab_new(Some(url), None).await?;
        self.finish_tab_opened_at(url, wait_until, started, &created)
            .await
    }

    /// The rest of an `open` whose tab was just created at `url` (by
    /// `tab new`, which waits only a few seconds for the document): wait for
    /// `wait_until` and answer with `navigate`'s shape.
    pub async fn finish_tab_opened_at(
        &mut self,
        url: &str,
        wait_until: WaitUntil,
        started: std::time::Instant,
        created: &Value,
    ) -> Result<Value, String> {
        let session_id = self.active_session_id()?.to_string();
        let mut fallback = created
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or(url)
            .to_string();
        let mut unfinished = None;
        if let Err(error) = self
            .wait_for_lifecycle_external(wait_until, &session_id, self.default_timeout_ms)
            .await
        {
            let continued = self
                .unfinished_open(url, wait_until, started, &error, &session_id, true)
                .await?;
            fallback = continued.observed_url.clone();
            unfinished = Some(continued);
        }
        let mut out = self.settle_opened_page(&fallback, unfinished).await;
        // The tab exists and is kept (settled above), but a page Chrome could
        // not load landed on its error page.
        let page_url = out
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or(&fallback)
            .to_string();
        if let Some(error) = self.failed_load_error(url, &page_url).await {
            return Err(error);
        }
        out["navigation"] = json!("new-tab");
        Ok(out)
    }

    /// An `open` that opened its tab, or started its navigation from the
    /// page, but whose wait ran out: decided as an unfinished `Page.navigate`
    /// over the relay is (nothing ties the document to this request). A
    /// clearly usable page is success with `commit: "unverified"`, anything
    /// else `navigation_incomplete:`, never repeated.
    ///
    /// `own_tab`: the tab was created at `url` and had no document before,
    /// so a web document it has committed is this navigation's (or where it
    /// redirected): that is commit evidence. An in-page jump's tab still
    /// held a page of the same origin, so it has none.
    async fn unfinished_open(
        &self,
        url: &str,
        wait_until: WaitUntil,
        started: std::time::Instant,
        error: &str,
        session_id: &str,
        own_tab: bool,
    ) -> Result<NavigationContinued, String> {
        if is_debugger_access_denied(error) {
            return Err(error.to_string());
        }
        let tree = tokio::time::timeout(
            Duration::from_millis(LOAD_PROGRESS_PROBE_MS),
            self.client
                .send_command("Page.getFrameTree", None, Some(session_id)),
        )
        .await
        .unwrap_or_else(|_| Err("Page.getFrameTree did not answer".to_string()));
        let commit_event = tree
            .as_ref()
            .ok()
            .filter(|_| own_tab)
            .and_then(committed_web_document);
        resolve_incomplete_navigation(
            url,
            wait_until,
            self.default_timeout_ms,
            started.elapsed().as_millis() as u64,
            error,
            None,
            commit_event,
            self.evaluate_simple(LOAD_PROGRESS_JS),
            std::future::ready(tree),
        )
        .await
    }

    /// Whether the active tab is showing Chrome's own error page instead of
    /// the page that was asked for: a navigation Chrome could not complete
    /// (DNS, connection refused, TLS, aborted). Over the extension relay the
    /// navigation request is accepted by `chrome.tabs.update` whatever happens
    /// next, and the error page fires `load` like any page, so without this
    /// check `open` printed ✓ and exit 0 on `chrome-error://chromewebdata/`.
    ///
    /// Reads only browser-side state and Chrome's own error page (never the
    /// site): the main frame's `unreachableUrl`, and the error code the error
    /// page shows. An empty HTTP error response (`HTTP ERROR 404`) did load
    /// and is not reported. Returns the error for the caller to return, or
    /// `None`.
    async fn failed_load_error(&self, requested: &str, page_url: &str) -> Option<String> {
        let session_id = self.active_session_id().ok()?.to_string();
        let tree = tokio::time::timeout(
            Duration::from_secs(2),
            self.client
                .send_command("Page.getFrameTree", None, Some(&session_id)),
        )
        .await
        .ok()
        .and_then(Result::ok);
        let unreachable = tree
            .as_ref()
            .and_then(|t| t.pointer("/frameTree/frame/unreachableUrl"))
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(str::to_string);
        if unreachable.is_none() && !is_chrome_error_url(page_url) {
            return None;
        }
        let code = tokio::time::timeout(
            Duration::from_secs(2),
            self.evaluate_simple("(document.querySelector('.error-code') || {}).textContent || ''"),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty());
        if !error_page_code_is_failed_load(code.as_deref()) {
            return None;
        }
        if code.is_none() {
            // A missing DOM label alone cannot establish a failed navigation.
            let status = tokio::time::timeout(
                Duration::from_secs(2),
                self.evaluate_simple(
                    "performance.getEntriesByType('navigation')[0]?.responseStatus",
                ),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|v| v.as_u64());
            if matches!(status, Some(400..=599)) {
                return None;
            }
        }
        Some(failed_load_message(
            requested,
            unreachable.as_deref(),
            code.as_deref(),
        ))
    }

    /// The tab `navigate` just loaded: read its address and title, record
    /// them, pin the tab and sweep the daemon's blank scratch tab. The answer
    /// has `navigate`'s shape.
    async fn settle_opened_page(
        &mut self,
        fallback_url: &str,
        unfinished: Option<NavigationContinued>,
    ) -> Value {
        let page_url = self
            .get_url()
            .await
            .ok()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| fallback_url.to_string());
        let title = self.get_title().await.unwrap_or_default();
        if let Ok(parsed) = url::Url::parse(&page_url) {
            let origin = parsed.origin().ascii_serialization();
            if origin != "null" {
                self.visited_origins.insert(origin);
            }
        }
        self.active_page_index = self.resolved_active_index();
        if let Some(page) = self.pages.get_mut(self.active_page_index) {
            page.url = page_url.clone();
            page.title = sanitize_title(&title);
        }
        self.pin_active_target();
        if !crate::group_lifecycle::is_blank_url(&page_url) {
            if let Some(keep) = self
                .pages
                .get(self.active_page_index)
                .map(|p| p.target_id.clone())
            {
                self.close_leftover_blank_scratch(&keep).await;
            }
        }
        let mut out = json!({ "url": page_url, "title": title });
        if let Some(continued) = unfinished {
            out["warning"] = json!(continued.warning);
            if !continued.commit_verified {
                out["commit"] = json!("unverified");
            }
        }
        out
    }

    /// Something other than `open` has run in this session: the connect-time
    /// blank may now carry per-tab state (a viewport, emulation, a script),
    /// so it is navigated in place from now on rather than replaced.
    pub fn keep_connect_scratch(&mut self) {
        self.connect_scratch = None;
    }

    /// Whether the active tab is the blank tab the daemon opened on connect
    /// (not one opened by `tab new` or `window new`), still blank and
    /// unlabelled.
    fn active_is_blank_scratch(&self) -> bool {
        let Some(scratch) = self.connect_scratch.as_deref() else {
            return false;
        };
        self.pages
            .get(self.resolved_active_index())
            .is_some_and(|p| {
                p.target_id == scratch
                    && p.label.is_none()
                    && self.created_targets.contains(&p.target_id)
                    && crate::group_lifecycle::is_blank_url(&p.url)
            })
    }

    /// A same-origin `navigate` on the relay, started by the page itself:
    /// `location.href` assigned from an isolated world with a user gesture,
    /// so Chrome sends what a link click sends (`Sec-Fetch-Site:
    /// same-origin`, `Sec-Fetch-User: ?1`, the page as referrer). The
    /// page's own scripts see nothing of it beyond the navigation.
    ///
    /// `Ok(None)` when it does not apply (another origin, the same document,
    /// a blank or error page) or when no navigation started within a few
    /// seconds (a `beforeunload` prompt, an unreachable renderer): the
    /// caller then navigates as before. Once a navigation started it is never
    /// repeated.
    async fn try_in_page_jump(
        &mut self,
        url: &str,
        wait_until: WaitUntil,
    ) -> Result<Option<Value>, String> {
        let current = match self.get_address_bar_url().await {
            Ok(u) => u,
            Err(e) if is_debugger_access_denied(&e) => return Err(e),
            Err(_) => return Ok(None),
        };
        if !in_page_jump_eligible(&current, url) {
            return Ok(None);
        }
        self.jump_from_page(url, wait_until, false).await
    }

    /// Navigate the active tab from the document it holds, whatever the
    /// destination's origin. `replace` leaves no history entry for that
    /// document (a link's stand-in opener, see `link_opener`). `Ok(None)`
    /// when no navigation started.
    pub(crate) async fn jump_from_page(
        &mut self,
        url: &str,
        wait_until: WaitUntil,
        replace: bool,
    ) -> Result<Option<Value>, String> {
        let session_id = self.active_session_id()?.to_string();
        let short = Duration::from_secs(3);
        let tree = match tokio::time::timeout(
            short,
            self.client
                .send_command("Page.getFrameTree", None, Some(&session_id)),
        )
        .await
        {
            Ok(Ok(tree)) => tree,
            Ok(Err(e)) if is_debugger_access_denied(&e) => return Err(e),
            _ => return Ok(None),
        };
        let Some(frame_id) = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(None);
        };
        let context = match tokio::time::timeout(
            short,
            self.client.send_command(
                "Page.createIsolatedWorld",
                Some(json!({ "frameId": frame_id, "worldName": "chrome_use_nav" })),
                Some(&session_id),
            ),
        )
        .await
        {
            Ok(Ok(ctx)) => ctx.get("executionContextId").and_then(Value::as_i64),
            Ok(Err(e)) if is_debugger_access_denied(&e) => return Err(e),
            _ => None,
        };
        let Some(context) = context else {
            return Ok(None);
        };
        let mut rx = self.client.subscribe();
        let target = serde_json::to_string(url).map_err(|e| e.to_string())?;
        let expression = if replace {
            format!("location.replace({target});")
        } else {
            format!("location.href = {target};")
        };
        // The answer may be lost to the navigation it starts; whether one
        // started is read from the page's events below, never from it.
        if let Ok(Err(e)) = tokio::time::timeout(
            short,
            self.client.send_command(
                "Runtime.evaluate",
                Some(json!({
                    "expression": expression,
                    "contextId": context,
                    "userGesture": true,
                    "returnByValue": true,
                })),
                Some(&session_id),
            ),
        )
        .await
        {
            if is_debugger_access_denied(&e) {
                return Err(e);
            }
        }
        let started = tokio::time::timeout(short, async {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if let Some(kind) = in_page_jump_event(&ev, &session_id, &frame_id) {
                            return Some(kind);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
        .await
        .ok()
        .flatten();
        let Some(kind) = started else {
            return Ok(None);
        };
        let jump_started = std::time::Instant::now();
        let mut unfinished = None;
        let mut fallback = url.to_string();
        if kind == JumpEvent::Started && wait_until != WaitUntil::None {
            let waited = match wait_until {
                WaitUntil::NetworkIdle => {
                    self.wait_for_lifecycle(
                        wait_until,
                        &session_id,
                        &mut rx,
                        self.default_timeout_ms,
                    )
                    .await
                }
                _ => {
                    let event_name = if wait_until == WaitUntil::Load {
                        "Page.loadEventFired"
                    } else {
                        "Page.domContentEventFired"
                    };
                    let timeout = Duration::from_millis(self.default_timeout_ms);
                    let wait = async {
                        loop {
                            match rx.recv().await {
                                Ok(ev) => {
                                    if ev.session_id.as_deref() != Some(session_id.as_str()) {
                                        continue;
                                    }
                                    // A router that took the navigation over
                                    // finishes inside the same document.
                                    if ev.method == event_name
                                        || in_page_jump_event(&ev, &session_id, &frame_id)
                                            == Some(JumpEvent::SameDocument)
                                    {
                                        return Ok(());
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => {
                                    return Err("Event stream closed".to_string())
                                }
                            }
                        }
                    };
                    let wait = async {
                        tokio::time::timeout(timeout, wait)
                            .await
                            .map_err(|_| format!("Timeout waiting for {event_name}"))?
                    };
                    wait_with_access_checks(
                        wait,
                        || async {
                            self.client
                                .send_command_no_params("DOM.enable", Some(&session_id))
                                .await
                                .map(|_| ())
                        },
                        Duration::from_millis(400),
                    )
                    .await
                }
            };
            if let Err(error) = waited {
                let continued = self
                    .unfinished_open(url, wait_until, jump_started, &error, &session_id, false)
                    .await?;
                fallback = continued.observed_url.clone();
                unfinished = Some(continued);
            }
        }
        let mut out = self.settle_opened_page(&fallback, unfinished).await;
        // Same-origin in-page jumps can redirect to an unreachable host/port;
        // Chrome's error page still fires `load`, so check it here too.
        let page_url = out
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or(&fallback)
            .to_string();
        if let Some(error) = self.failed_load_error(url, &page_url).await {
            return Err(error);
        }
        out["navigation"] = json!("in-page");
        Ok(Some(out))
    }

    async fn wait_for_lifecycle(
        &self,
        wait_until: WaitUntil,
        session_id: &str,
        rx: &mut broadcast::Receiver<CdpEvent>,
        timeout_ms: u64,
    ) -> Result<(), String> {
        let wait = self.wait_for_lifecycle_event(wait_until, session_id, rx, timeout_ms);
        if self.on_relay() && wait_until != WaitUntil::None {
            wait_with_access_checks(
                wait,
                || async {
                    self.client
                        .send_command_no_params("DOM.enable", Some(session_id))
                        .await
                        .map(|_| ())
                },
                Duration::from_millis(400),
            )
            .await
        } else {
            wait.await
        }
    }

    async fn wait_for_lifecycle_event(
        &self,
        wait_until: WaitUntil,
        session_id: &str,
        rx: &mut broadcast::Receiver<CdpEvent>,
        timeout_ms: u64,
    ) -> Result<(), String> {
        let event_name = match wait_until {
            WaitUntil::Load => "Page.loadEventFired",
            WaitUntil::DomContentLoaded => "Page.domContentEventFired",
            WaitUntil::NetworkIdle => {
                return self.wait_for_network_idle(session_id, rx, timeout_ms).await
            }
            WaitUntil::None => return Ok(()),
        };

        let timeout = tokio::time::Duration::from_millis(timeout_ms);

        tokio::time::timeout(timeout, async {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        if event.method == event_name
                            && event.session_id.as_deref() == Some(session_id)
                        {
                            return Ok(());
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            Err("Event stream closed".to_string())
        })
        .await
        .map_err(|_| format!("Timeout waiting for {}", event_name))?
    }

    async fn wait_for_network_idle(
        &self,
        session_id: &str,
        rx: &mut broadcast::Receiver<CdpEvent>,
        timeout_ms: u64,
    ) -> Result<(), String> {
        let timeout = tokio::time::Duration::from_millis(timeout_ms);
        poll_network_idle(session_id, rx, timeout).await
    }

    /// Read the relay tab's live browser URL without requiring access to its
    /// renderer. A protected extension frame can block even context creation.
    /// Direct-CDP and legacy relays without inspectTab keep the renderer URL
    /// read. Other browser-metadata errors never fall back.
    pub async fn get_address_bar_url(&self) -> Result<String, String> {
        if self.on_relay() {
            let live = match self.pinned_tab_browser_record().await {
                Ok(live) => live,
                Err(error) if inspect_tab_method_unsupported(&error) => {
                    return self.get_url().await
                }
                Err(error) => return Err(error),
            };
            let url = if let Some(url) = live.get("committedUrl").and_then(Value::as_str) {
                url.to_string()
            } else {
                // Older relays merge pendingUrl into their display URL. Read
                // Chrome's raw tab record so a destination still loading is
                // never treated as the current document's origin.
                let id = live["chromeTabId"]
                    .as_i64()
                    .ok_or("the pinned tab has no Chrome tab id")?;
                let tab = self.chrome_call("tabs", "get", json!([id])).await?;
                tab["url"].as_str().unwrap_or_default().to_string()
            };
            return (!url.is_empty()).then_some(url).ok_or_else(||
                "could not read the committed URL of the pinned Chrome tab; use `tab inspect` to check its browser-level state".to_string());
        }
        self.get_url().await
    }

    /// Internal origin and renderer checks must observe the document actually
    /// answering CDP, not substitute a browser metadata record for it.
    pub async fn get_url(&self) -> Result<String, String> {
        let result = self.evaluate_simple("location.href").await?;
        Ok(result.as_str().unwrap_or("").to_string())
    }

    pub async fn get_title(&self) -> Result<String, String> {
        let result = self.evaluate_simple("document.title").await?;
        Ok(sanitize_title(result.as_str().unwrap_or("")))
    }

    pub async fn get_content(&self) -> Result<String, String> {
        let result = self
            .evaluate_simple("document.documentElement.outerHTML")
            .await?;
        Ok(result.as_str().unwrap_or("").to_string())
    }

    /// chrome-use's own reads: run in the tab's isolated world, where the
    /// page cannot see them (see `quiet_dom`).
    pub async fn evaluate(&self, script: &str, _args: Option<Value>) -> Result<Value, String> {
        let session_id = self.active_session_id()?.to_string();
        self.eval_in_context(script, &session_id, None, false).await
    }

    /// Code that has to run with the page's own JS: the user's `eval`,
    /// React tools, the vendor probe. The page can see it.
    pub async fn evaluate_main(&self, script: &str) -> Result<Value, String> {
        let session_id = self.active_session_id()?.to_string();
        self.eval_in_context(script, &session_id, None, true).await
    }

    /// Own property names of the page's global object, read without running
    /// any page-callable JS: the bare `globalThis` is evaluated in the main
    /// world only to get a handle, and V8's inspector enumerates it
    /// (`Runtime.getProperties`), so no `Object.getOwnPropertyNames` or getter
    /// the page could have wrapped is called. For the vendor probe.
    pub async fn main_world_global_names(&self) -> Result<Vec<String>, String> {
        const GROUP: &str = "cu-globals";
        let session_id = self.active_session_id()?.to_string();
        let handle = self
            .client
            .send_command(
                "Runtime.evaluate",
                Some(json!({
                    "expression": "globalThis",
                    "returnByValue": false,
                    "objectGroup": GROUP,
                    "__cuMain": true,
                })),
                Some(&session_id),
            )
            .await?;
        let object_id = handle
            .get("result")
            .and_then(|r| r.get("objectId"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let props = match object_id {
            Some(object_id) => {
                self.client
                    .send_command(
                        "Runtime.getProperties",
                        Some(json!({
                            "objectId": object_id,
                            "ownProperties": true,
                            "generatePreview": false,
                            "nonIndexedPropertiesOnly": true,
                        })),
                        Some(&session_id),
                    )
                    .await
            }
            None => Err("main_world_global_names: no handle on globalThis".to_string()),
        };
        let _ = self
            .client
            .send_command(
                "Runtime.releaseObjectGroup",
                Some(json!({ "objectGroup": GROUP })),
                Some(&session_id),
            )
            .await;
        Ok(property_names(&props?))
    }

    /// Evaluate `script` in a specific frame's context (issue #58 `eval --frame`).
    ///
    /// - **Out-of-process iframe** (cross-origin; has its own auto-attached session
    ///   in `iframe_sessions`): run on that session, which lands in the frame's own
    ///   **main world** — exactly what you want for a cross-origin embed like a
    ///   Google account-picker.
    /// - **Same-process (in-page) frame**: there is no stealth-safe way to reach the
    ///   frame's main world without `Runtime.enable`, so we run in a per-call
    ///   **isolated world** via `Page.createIsolatedWorld`. The DOM is fully
    ///   readable there, but page JS globals are not visible (same trade-off
    ///   `get text --all-frames` already makes).
    pub async fn evaluate_in_frame(
        &self,
        script: &str,
        frame_id: &str,
        iframe_sessions: &HashMap<String, String>,
    ) -> Result<Value, String> {
        if let Some(oopif_session) = iframe_sessions.get(frame_id) {
            return self
                .eval_in_context(script, oopif_session, None, true)
                .await;
        }

        let session_id = self.active_session_id()?.to_string();
        let ctx: Value = self
            .client
            .send_command(
                "Page.createIsolatedWorld",
                Some(json!({ "frameId": frame_id, "worldName": "chrome_use_eval" })),
                Some(&session_id),
            )
            .await?;
        let ctx_id = ctx
            .get("executionContextId")
            .and_then(|c| c.as_i64())
            .ok_or_else(|| {
                format!("Could not resolve an execution context for frame {frame_id}")
            })?;
        self.eval_in_context(script, &session_id, Some(ctx_id), false)
            .await
    }

    /// Shared core of `eval`: build the `Runtime.evaluate` params, send on the
    /// given session (optionally pinned to `context_id`), and unwrap the result.
    async fn eval_in_context(
        &self,
        script: &str,
        session_id: &str,
        context_id: Option<i64>,
        main_world: bool,
    ) -> Result<Value, String> {
        // `replMode: true` lets successive `eval`s re-declare top-level
        // `let`/`const` instead of throwing "Identifier 'x' has already been
        // declared" (issue #38 — independent `eval` steps in a test suite collided
        // in the page's shared lexical scope). BUT replMode and `awaitPromise` are
        // mutually exclusive in Chrome: under replMode a returned promise is NOT
        // awaited (it serialises to `{}`), which breaks `fetch(...).then(...)` and
        // every other async eval. So enable replMode ONLY for synchronous scripts
        // that declare a top-level `let`/`const`; promise-returning scripts keep
        // `awaitPromise` (no replMode) — exactly the pre-#38 behaviour.
        let mentions_async = script_may_return_promise(script);
        let declares = script.contains("let ") || script.contains("const ");
        // chrome-use's own reads go to the isolated world, where replMode is
        // not allowed (it needs the default context): a block keeps their
        // top-level `let`/`const` from colliding between calls, and its last
        // expression is still the result.
        let quiet_block = !main_world && context_id.is_none() && declares && !mentions_async;
        let repl_mode = declares && !mentions_async && !quiet_block;
        let wrapped;
        let script = if quiet_block {
            wrapped = format!("{{\n{script}\n}}");
            wrapped.as_str()
        } else {
            script
        };
        let mut params = json!({
            "expression": script,
            "returnByValue": true,
            "awaitPromise": !repl_mode,
            "replMode": repl_mode,
        });
        if main_world {
            params["__cuMain"] = json!(true);
        }
        if let Some(cid) = context_id {
            // `contextId` and `replMode` are mutually exclusive in Chrome; when we
            // pin a frame context, drop replMode (a fresh isolated world per call
            // can't collide on re-declared top-level bindings anyway).
            params["replMode"] = json!(false);
            params["awaitPromise"] = json!(true);
            params["contextId"] = json!(cid);
        }
        let result: EvaluateResult = self
            .client
            .send_command_typed("Runtime.evaluate", &params, Some(session_id))
            .await?;

        if let Some(ref details) = result.exception_details {
            let msg = details
                .exception
                .as_ref()
                .and_then(|e| e.description.as_deref())
                .unwrap_or(&details.text);
            return Err(format!("Evaluation error: {}", msg));
        }

        Ok(result.result.value.unwrap_or(Value::Null))
    }

    async fn evaluate_simple(&self, expression: &str) -> Result<Value, String> {
        self.evaluate(expression, None).await
    }

    /// Wait for `wait_until` on `session_id`, giving the lifecycle event
    /// `timeout_ms` to arrive.
    pub async fn wait_for_lifecycle_external(
        &self,
        wait_until: WaitUntil,
        session_id: &str,
        timeout_ms: u64,
    ) -> Result<(), String> {
        // Subscribe before probing so a lifecycle event that fires between
        // the probe and the wait cannot be missed.
        let mut rx = self.client.subscribe();

        // `wait_for_lifecycle` waits for the NEXT lifecycle event: right
        // mid-navigation, wrong for a standalone `wait --load` on a page that
        // already finished loading (or navigated client-side, which fires no
        // new load event), where it burned the whole timeout. Resolve at once
        // when the document is already there. The probe is bounded: a frozen
        // relay tab may not answer, and then we wait for the event as before.
        // (After upstream vercel-labs/agent-browser #1554.)
        // Navigation timing records when each event FINISHED: readyState
        // turns 'interactive' before deferred scripts run and DOMContentLoaded
        // fires, so it cannot stand in for the event. Without an entry
        // (about:blank), 'complete' means both events are done.
        let already_reached = match wait_until {
            WaitUntil::Load => Some(
                "(() => { const n = performance.getEntriesByType('navigation')[0]; \
                 return n ? n.loadEventEnd > 0 : document.readyState === 'complete'; })()",
            ),
            WaitUntil::DomContentLoaded => Some(
                "(() => { const n = performance.getEntriesByType('navigation')[0]; \
                 return n ? n.domContentLoadedEventEnd > 0 : document.readyState === 'complete'; })()",
            ),
            WaitUntil::NetworkIdle | WaitUntil::None => None,
        };
        if let Some(expression) = already_reached {
            let probe = tokio::time::timeout(
                Duration::from_secs(2),
                self.client.send_command_typed::<_, EvaluateResult>(
                    "Runtime.evaluate",
                    &EvaluateParams {
                        expression: expression.to_string(),
                        return_by_value: Some(true),
                        await_promise: Some(false),
                    },
                    Some(session_id),
                ),
            )
            .await;
            if let Ok(Ok(result)) = probe {
                if result.result.value.as_ref().and_then(|v| v.as_bool()) == Some(true) {
                    return Ok(());
                }
            }
        }

        self.wait_for_lifecycle(wait_until, session_id, &mut rx, timeout_ms)
            .await
    }

    pub async fn close(&mut self) -> Result<(), String> {
        if self.browser_process.is_some() {
            // Only send Browser.close when we launched the browser ourselves.
            // For external connections (--auto-connect, --cdp) we just disconnect
            // without shutting down the user's browser.
            let _ = self
                .client
                .send_command_no_params("Browser.close", None)
                .await;
        } else {
            // Connected to the user's real Chrome: we must NOT close their
            // browser, but we DO own the tabs this session created. Close them so
            // they don't pile up in the user's window (in their per-session tab
            // group) every time a session explicitly ends or the daemon shuts
            // down. `created_targets` only holds tabs we made via
            // Target.createTarget or native duplicate — never the user's
            // existing tabs or other sessions' — so this is always safe.
            // Best-effort per tab.
            //
            // Concurrently, under one deadline (issue #192). This used to await
            // each close in turn, which loses tabs two ways: the relay's
            // per-command budget is 8s (RELAY_COMMAND_TIMEOUT_MS in
            // relay-timeout.js), so ONE wedged tab could outlast the caller's
            // whole grace period and strand every tab behind it in the queue;
            // and `session stop` force-kills us shortly after SIGTERM, so a
            // sequential walk over N tabs never finished N round trips. Firing
            // them together means one stuck tab costs only itself, and the total
            // stays inside the shutdown budget the caller allows us.
            //
            // Tabs taken with `--force` are the user's (or another session's):
            // never closed here, only released from the debugger.
            let _ = self.release_forced_targets().await;
            if !self.created_targets.is_empty() {
                let remaining_before_cleanup = self.created_targets.len();
                close_created_targets(
                    &self.client,
                    &mut self.created_targets,
                    tokio::time::Instant::now() + OWNED_TAB_CLEANUP_BUDGET,
                )
                .await;
                if self.created_targets.len() != remaining_before_cleanup {
                    if let Err(error) = self.persist_created_targets() {
                        eprintln!("{error}");
                    }
                }
            }
        }

        if let Some(mut process) = self.browser_process.take() {
            let timeout = std::time::Duration::from_secs(5);
            let _ = tokio::task::spawn_blocking(move || {
                process.wait_or_kill(timeout);
            })
            .await;
        }

        Ok(())
    }

    /// `close` for an explicit `chrome-use close` (and the last-tab
    /// `tab close`): closes the tabs this session created, then reads each one
    /// back from an authoritative source (see [`TabPresence`]) before calling
    /// it closed. Only `created_targets` are closed: tabs this session opened
    /// and agent pop-ups the extension confirmed; never adopted or user tabs.
    ///
    /// Tabs confirmed gone leave the ownership record and the tab list. Tabs
    /// still open, or that cannot be confirmed gone, stay in both, so a retry
    /// (or `session stop`) still has the right to close them. The caller turns
    /// an incomplete report into `close incomplete` and keeps the session.
    pub async fn close_verified(&mut self) -> Result<CloseReport, String> {
        if self.browser_process.is_some() {
            self.close().await?;
            return Ok(CloseReport {
                browser_closed: true,
                verified_by: Some("browser-exit"),
                ..Default::default()
            });
        }
        if self.created_targets.is_empty() {
            return Ok(CloseReport::default());
        }
        let started = tokio::time::Instant::now();
        let created = self.created_targets.clone();
        let unsure = self
            .follow_replaced_targets(&created, started + FOLLOW_REPLACED_BUDGET)
            .await;
        let targets = self.created_targets.clone();
        // Chrome's own list describes a tab the record names that never had a
        // page here (taken over from an ended session), and has the title of
        // one that was still loading when the session last looked.
        let listed = describe_listed_tabs(
            &self.client,
            self.on_relay(),
            started + FOLLOW_REPLACED_BUDGET,
        )
        .await;
        let budget = CLOSE_TOTAL_BUDGET.saturating_sub(started.elapsed());
        let (mut verdicts, already_gone) = self.close_and_verify(&targets, budget).await;
        keep_unfollowed_unverified(&mut verdicts, &unsure);
        let closed_before = std::mem::take(&mut self.close_sent);
        self.close_sent = targets.difference(&already_gone).cloned().collect();
        self.close_sent.extend(closed_before.iter().cloned());

        let mut report = CloseReport {
            verified_by: Some(self.verification_source()),
            ..Default::default()
        };
        let mut ordered: Vec<&String> = targets.iter().collect();
        ordered.sort_by_key(|t| {
            self.pages
                .iter()
                .find(|p| &p.target_id == *t)
                .map(|p| p.tab_id)
                .unwrap_or(u32::MAX)
        });
        let mut gone = Vec::new();
        for target in ordered {
            let mut tab = self.tab_descriptor(target);
            match verdicts.get(target) {
                Some(TabPresence::Absent) => {
                    gone.push(target.clone());
                    if already_gone.contains(target) && !closed_before.contains(target) {
                        tab["alreadyGone"] = json!(true);
                    }
                    report.tabs_closed.push(tab);
                }
                Some(TabPresence::Present) => report.still_open.push(tab),
                Some(TabPresence::Unverified(reason)) => {
                    tab["reason"] = json!(reason);
                    report.unverified.push(tab);
                }
                Some(TabPresence::Unsupported(reason)) => {
                    tab["reason"] = json!(reason);
                    tab["extensionUpdate"] = json!(true);
                    report.unverified.push(tab);
                }
                None => {
                    tab["reason"] = json!("not read back");
                    report.unverified.push(tab);
                }
            }
        }
        let dropped = self.vanished_inherited_records(&report.unverified).await;
        if !dropped.is_empty() {
            let (out, kept): (Vec<Value>, Vec<Value>) = std::mem::take(&mut report.unverified)
                .into_iter()
                .partition(|t| {
                    t.get("targetId")
                        .and_then(Value::as_str)
                        .is_some_and(|id| dropped.contains(id))
                });
            report.unverified = kept;
            report.ownership_dropped = out;
            gone.extend(dropped);
        }
        self.forget_closed_targets(&gone);
        Ok(report.with_details(&listed))
    }

    /// Of the `unverified` tabs, the records this session took over from an
    /// ended session of its project (#937) with no page and no Chrome tab id,
    /// whose target Chrome's registry omits on two reads. Nothing else can
    /// ever confirm them: the ended session's record had no tab id, and a
    /// target id never comes back, so `close` would stay incomplete for
    /// every later session that inherits them. Relay only. The caller drops
    /// them from the record without reporting them closed.
    async fn vanished_inherited_records(&self, unverified: &[Value]) -> HashSet<String> {
        if !self.on_relay() || unverified.is_empty() {
            return HashSet::new();
        }
        let Some(session) = DAEMON_SESSION.get() else {
            return HashSet::new();
        };
        let inherited = crate::connection::created_target_inherited(session, &self.ws_url);
        let known = self.known_chrome_tabs();
        let candidates: Vec<String> = unverified
            .iter()
            .filter_map(|t| t.get("targetId").and_then(Value::as_str))
            .filter(|t| {
                inherited.contains(*t)
                    && !known.contains_key(*t)
                    && !self.pages.iter().any(|p| p.target_id == *t)
            })
            .map(str::to_string)
            .collect();
        if candidates.is_empty() {
            return HashSet::new();
        }
        let deadline = tokio::time::Instant::now() + CLOSE_VERIFY_BUDGET;
        let client = &self.client;
        futures_util::stream::iter(candidates)
            .map(|target| async move {
                let gone = registry_omits_twice(client, &target, deadline).await;
                (target, gone)
            })
            .buffer_unordered(CLOSE_VERIFY_CONCURRENCY)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .filter_map(|(target, gone)| gone.then_some(target))
            .collect()
    }

    /// Over the relay, before closing `targets` (tabs this session created):
    /// follow those Chrome replaced to their replacements by `deadline`, and
    /// take each into the session's records in place of the old tab through
    /// the alias check of `resync_targets`, keeping its ref. Returns the
    /// targets that may still have an open replacement this session could not
    /// take over, for which the absence of the old tab proves nothing.
    async fn follow_replaced_targets(
        &mut self,
        targets: &HashSet<String>,
        deadline: tokio::time::Instant,
    ) -> HashSet<String> {
        if !self.on_relay() {
            return HashSet::new();
        }
        let tabs: Vec<(String, i64)> = self
            .known_chrome_tabs()
            .into_iter()
            .filter(|(target, _)| targets.contains(target))
            .collect();
        if tabs.is_empty() {
            return HashSet::new();
        }
        let mut unsure = HashSet::new();
        let mut followed = Vec::new();
        for (target, outcome) in follow_replaced_tabs(&self.client, tabs, deadline).await {
            match outcome {
                Replacement::Followed { .. } => followed.push(target),
                Replacement::Restored { target_id, tab_id } => {
                    self.take_restored_tab(&target, target_id, tab_id);
                }
                Replacement::Unknown => {
                    unsure.insert(target);
                }
                Replacement::Gone => {}
            }
        }
        if !followed.is_empty() {
            // Within the same deadline, so a relay that stops answering cannot
            // use up the close's budget. A replacement the resync could not
            // take over, or not by then, may still be open.
            let _ = tokio::time::timeout_at(deadline, self.resync_targets()).await;
            unsure.extend(
                followed
                    .into_iter()
                    .filter(|target| self.created_targets.contains(target)),
            );
        }
        unsure
    }

    /// Take the tab Chrome restored for `old` into the session's records in its
    /// place, to be closed. It is not attached, so the resync, which takes a
    /// replacement over, does not see it. Where this connection still has the
    /// old tab's page, its ref now names the restored tab.
    fn take_restored_tab(&mut self, old: &str, target_id: String, tab_id: i64) {
        for page in self.pages.iter_mut().filter(|p| p.target_id == old) {
            page.target_id = target_id.clone();
            page.session_id = format!("cb-tab-{tab_id}");
        }
        if self.active_target_id.as_deref() == Some(old) {
            self.active_target_id = Some(target_id.clone());
        }
        self.dropped_chrome_tabs.remove(old);
        self.dropped_chrome_tabs.insert(target_id.clone(), tab_id);
        self.created_targets.remove(old);
        self.remember_created_target(&target_id);
    }

    /// Which source `close_and_verify` reads tabs back from.
    fn verification_source(&self) -> &'static str {
        if self.on_relay() {
            "extension-tabs"
        } else {
            "cdp-targets"
        }
    }

    /// Close `targets` (the caller has checked they are this session's to
    /// close) and read each back, under `budget` (what is left of
    /// [`CLOSE_TOTAL_BUDGET`]). Seeds the read-back with every Chrome tab id
    /// the session knows for them. Also returns the targets that were gone
    /// before the close.
    async fn close_and_verify(
        &self,
        targets: &HashSet<String>,
        budget: Duration,
    ) -> (HashMap<String, TabPresence>, HashSet<String>) {
        let chrome_tabs: HashMap<String, i64> = self
            .known_chrome_tabs()
            .into_iter()
            .filter(|(t, _)| targets.contains(t))
            .collect();
        let outcome = close_and_verify_targets_tracking(
            &self.client,
            targets,
            chrome_tabs,
            self.on_relay(),
            budget,
            &|_, _| {},
        )
        .await;
        (outcome.verdicts, outcome.already_gone)
    }

    /// The relay Chrome tab id (`cb-tab-<id>`) each created tab was last seen
    /// in: its page, or the id kept when the page left the list. `close` hands
    /// these to the read-back, which needs the exact tab id to confirm a tab
    /// whose target Chrome no longer lists is gone, including over a new
    /// connection after this one died (#485).
    pub fn known_chrome_tabs(&self) -> HashMap<String, i64> {
        let mut tabs: HashMap<String, i64> = self
            .dropped_chrome_tabs
            .iter()
            .filter(|(t, _)| self.created_targets.contains(*t))
            .map(|(t, id)| (t.clone(), *id))
            .collect();
        for page in &self.pages {
            if self.created_targets.contains(&page.target_id) {
                if let Some(id) = relay_chrome_tab_id(&page.session_id) {
                    tabs.insert(page.target_id.clone(), id);
                }
            }
        }
        tabs
    }

    /// Explicit recovery of stale ownership only. Two authoritative registry
    /// reads must omit the exact target and supply no Chrome tab identity.
    /// No close or attach is sent, and no physical tab closure is claimed.
    pub async fn forget_untracked_records(&mut self) -> Result<Vec<String>, String> {
        if !self.on_relay() {
            return Err("--forget-untracked requires the extension relay".into());
        }
        let known = self.known_chrome_tabs();
        let mut candidates: Vec<String> = self
            .created_targets
            .iter()
            .filter(|t| !known.contains_key(*t) && !self.pages.iter().any(|p| &p.target_id == *t))
            .cloned()
            .collect();
        candidates.sort();
        if candidates.is_empty() {
            return Ok(candidates);
        }
        let endpoint = match crate::connection::session_relay_profile(
            DAEMON_SESSION
                .get()
                .map(String::as_str)
                .unwrap_or("default"),
        )? {
            Some(id) => {
                crate::connect::relay_endpoint_for_profile(&id).map_err(|e| e.to_string())?
            }
            None => self.ws_url.clone(),
        };
        let deadline = tokio::time::Instant::now() + CLOSE_TOTAL_BUDGET;
        let observer = within_deadline(deadline, Self::connect_cdp_for_inventory(&endpoint))
            .await
            .ok_or("Cannot forget untracked ownership: diagnostic connection timed out")??;
        for target in &candidates {
            if !registry_omits_twice(&observer.client, target, deadline).await {
                return Err(format!("Cannot forget untracked target {target}: two valid target-registry absence reads were not obtained. Ownership was retained; no Chrome tab was closed."));
            }
        }
        let session = DAEMON_SESSION
            .get()
            .ok_or("Cannot forget ownership without a session identity")?;
        let old = self.created_targets.clone();
        for target in &candidates {
            self.created_targets.remove(target);
        }
        if let Err(error) =
            crate::connection::write_created_targets(session, &endpoint, &self.created_targets)
        {
            self.created_targets = old;
            return Err(error);
        }
        Ok(candidates)
    }

    /// `{tabId, label, targetId, ownership, title, url}` of a tab the session
    /// created, as far as it knows it.
    fn tab_descriptor(&self, target: &str) -> Value {
        let known = self
            .pages
            .iter()
            .find(|p| p.target_id == target)
            .map(|p| (p.tab_id, &p.label, &p.title, &p.url))
            .or_else(|| {
                self.dropped_tabs
                    .get(target)
                    .map(|d| (d.tab_id, &d.label, &d.title, &d.url))
            });
        match known {
            Some((tab_id, label, title, url)) => json!({
                "tabId": format_tab_id(tab_id),
                "label": label,
                "targetId": target,
                "ownership": "created",
                "title": title,
                "url": url,
            }),
            None => json!({ "targetId": target, "ownership": "created" }),
        }
    }

    /// Drop tabs confirmed closed from the ownership record and the tab list.
    fn forget_closed_targets(&mut self, gone: &[String]) {
        if gone.is_empty() {
            return;
        }
        for target in gone {
            self.created_targets.remove(target);
            self.dropped_chrome_tabs.remove(target);
            self.dropped_tabs.remove(target);
            self.close_sent.remove(target);
            if let Some(pos) = self.pages.iter().position(|p| &p.target_id == target) {
                self.pages.remove(pos);
                self.update_active_page_after_removal(pos);
                if self.active_target_id.as_deref() == Some(target.as_str()) {
                    self.active_target_id = None;
                }
            }
        }
        if let Err(error) = self.persist_created_targets() {
            // The record still names closed tabs: a later close re-reads
            // them and finds them gone, so this only costs a round trip.
            eprintln!("{error}");
        }
    }

    pub fn has_pages(&self) -> bool {
        !self.pages.is_empty()
    }

    pub fn default_timeout_ms(&self) -> u64 {
        self.default_timeout_ms
    }

    /// Checks if the CDP connection is alive by sending a `Browser.getVersion`
    /// probe. See [`connection_alive_from_probe`] for how the outcome maps to a
    /// liveness verdict — in particular why a timeout does NOT tear down an
    /// externally-attached browser.
    pub async fn is_connection_alive(&self) -> bool {
        let timeout = tokio::time::Duration::from_secs(3);
        let probe = match tokio::time::timeout(
            timeout,
            self.client
                .send_command_no_params("Browser.getVersion", None),
        )
        .await
        {
            Ok(Ok(_)) => LivenessProbe::Responded,
            Ok(Err(_)) => LivenessProbe::TransportError,
            Err(_) => LivenessProbe::TimedOut,
        };
        // No child process => we attached to an external browser (the user's
        // real Chrome — the stealth fork's default).
        let is_external_attach = self.browser_process.is_none();
        connection_alive_from_probe(probe, is_external_attach)
    }

    /// Non-blocking check whether the locally-launched browser process has exited
    /// (crashed or terminated). Also reaps the zombie if it has exited.
    /// Returns false for external CDP connections (no child process to monitor).
    pub fn has_process_exited(&mut self) -> bool {
        if let Some(ref mut process) = self.browser_process {
            process.has_exited()
        } else {
            false
        }
    }

    pub fn get_cdp_url(&self) -> &str {
        &self.ws_url
    }

    /// Returns the Chrome debug server address as "host:port".
    pub fn chrome_host_port(&self) -> &str {
        let stripped = self
            .ws_url
            .strip_prefix("ws://")
            .or_else(|| self.ws_url.strip_prefix("wss://"))
            .unwrap_or(&self.ws_url);
        stripped.split('/').next().unwrap_or(stripped)
    }

    pub fn active_target_id(&self) -> Result<&str, String> {
        self.pages
            .get(self.resolved_active_index())
            .map(|p| p.target_id.as_str())
            .ok_or_else(|| "No active page".to_string())
    }

    /// Stop owning a tab — drop it from `created_targets` so it survives `close()`
    /// and idle-shutdown (the agent is leaving it for the user). Returns whether it
    /// was owned, and fails if the durable ownership record cannot be updated.
    /// Used by `keep`.
    pub fn unown_target(&mut self, target_id: &str) -> Result<bool, String> {
        let was_owned = self.forget_created_target(target_id)?;
        if was_owned {
            self.kept_targets.insert(target_id.to_string());
        }
        Ok(was_owned)
    }

    /// The target id and page session of one of this session's tabs, named
    /// the way `tab` commands name it: `t<N>`, a label, a target id or a
    /// relay `chrome-tab:<id>` handle.
    pub fn resolve_tab_spec(&self, spec: &str) -> Result<(String, String), String> {
        let tab_id = match self.tab_id_for_target(spec) {
            Some(id) => id,
            None => {
                let spec = match parse_chrome_tab_handle(spec) {
                    Some(_) => self.owned_tab_ref_for_handle(spec).ok_or_else(|| {
                        format!("`{spec}` is not one of this session's tabs; run `tab list`")
                    })?,
                    None => spec.to_string(),
                };
                self.resolve_tab_ref(&TabRef::parse(&spec)?)?
            }
        };
        self.pages
            .iter()
            .find(|p| p.tab_id == tab_id)
            .map(|p| (p.target_id.clone(), p.session_id.clone()))
            .ok_or_else(|| format!("tab `{spec}` is no longer open; run `tab list`"))
    }

    /// Resolve a confirmation's intended page without selecting or adopting it.
    /// External browsers must still own the exact target when approval is used.
    pub fn confirmation_page(
        &self,
        spec: Option<&str>,
    ) -> Result<(String, String, String), String> {
        let (target, session) = match spec {
            Some(spec) => self.resolve_tab_spec(spec)?,
            None => self.active_tab_spec()?,
        };
        if self.browser_process.is_none() && !self.owned_targets().contains(&target) {
            return Err("Confirmation target is no longer owned by this session".into());
        }
        let url = self
            .target_url(&target)
            .ok_or("Confirmation target is no longer open")?;
        Ok((target, session, url.to_string()))
    }

    /// Read the renderer security origin without inferring it from its URL.
    /// A sandbox can give an HTTP URL an opaque origin. Without selecting a tab or evaluating
    /// JavaScript in either the page or an isolated world.
    pub async fn confirmation_page_origin(&self, target: &str) -> Result<String, String> {
        let (_, session, _) = self.confirmation_page(Some(target))?;
        self.client
            .send_command("Page.getFrameTree", None, Some(&session))
            .await?
            .pointer("/frameTree/frame/securityOrigin")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "Could not verify confirmation target origin".into())
    }

    /// The url this session last saw on `target_id`, if it is one of its pages.
    pub fn target_url(&self, target_id: &str) -> Option<&str> {
        self.pages
            .iter()
            .find(|p| p.target_id == target_id)
            .map(|p| p.url.as_str())
    }

    /// The page session of the active tab.
    pub fn active_tab_spec(&self) -> Result<(String, String), String> {
        Ok((
            self.active_target_id()?.to_string(),
            self.active_session_id()?.to_string(),
        ))
    }

    /// Re-take a tab this session created and later released with `keep`.
    ///
    /// The caller MUST establish that we created it — `handle_keep` does that by
    /// requiring a `kept-tabs` record, which is only ever written for a target
    /// that was owned at the time it was kept. Re-owning on any other basis
    /// would mint deletion rights over a tab we never created, which is the
    /// v1.5.95 shape: rights must be restored from a record, never inferred
    /// from the fact that a tab happens to be active right now.
    ///
    /// Returns whether this call changed anything (false = already owned).
    pub fn reown_target(&mut self, target_id: &str) -> Result<bool, String> {
        if self.created_targets.contains(target_id) {
            self.kept_targets.remove(target_id);
            return Ok(false);
        }
        self.created_targets.insert(target_id.to_string());
        if let Err(error) = self.persist_created_targets() {
            self.created_targets.remove(target_id);
            return Err(error);
        }
        self.kept_targets.remove(target_id);
        Ok(true)
    }

    /// The active tab, when it is one this session may hand to its successor
    /// across an upgrade restart: on the user's Chrome (a launched browser
    /// closes with the daemon), and created or adopted by this session.
    pub fn handoff_target(&self) -> Option<String> {
        if self.browser_process.is_some() {
            return None;
        }
        let target_id = self.active_target_id().ok()?.to_string();
        self.owned_targets()
            .contains(&target_id)
            .then_some(target_id)
    }

    /// After an upgrade restart, make `target_id` the active tab again — but
    /// only a tab this session owns: one discovery found in its own relay group
    /// (created, or adopted by it before), or one its persisted record says it
    /// created. Never a foreign tab. Returns whether the tab is now active.
    pub async fn resume_owned_target(&mut self, target_id: &str) -> Result<bool, String> {
        if self.browser_process.is_some() {
            return Ok(false);
        }
        let index = self.pages.iter().position(|p| p.target_id == target_id);
        match index {
            Some(index) if self.owned_targets().contains(target_id) => {
                let already = self.active_target_id.as_deref() == Some(target_id);
                if !already {
                    self.tab_switch(index).await?;
                }
                self.close_leftover_blank_scratch(target_id).await;
                Ok(true)
            }
            Some(_) => Ok(false),
            // Discovery can miss a live tab in a flaky relay snapshot. Re-adopt
            // it by exact id only when we hold the right to it.
            None if self.created_targets.contains(target_id) => {
                match self.adopt_existing_target(target_id).await {
                    Ok(()) => {
                        let session_id = self.active_session_id()?.to_string();
                        self.enable_domains(&session_id).await?;
                        // Discovery opened a scratch tab when it missed ours.
                        self.close_leftover_blank_scratch(target_id).await;
                        Ok(true)
                    }
                    Err(_) => Ok(false),
                }
            }
            None => Ok(false),
        }
    }

    /// Returns true if this manager was connected via CDP (as opposed to local launch).
    /// The tabs this session created through this manager (deletion rights).
    pub fn created_target_ids(&self) -> HashSet<String> {
        self.created_targets.clone()
    }

    /// True when this session has no tab registered to drive: none created or
    /// adopted (a fresh external session, or one that only ran `read <url>`).
    /// A locally launched browser drives its first tab without registering it,
    /// so callers pair this with `is_cdp_connection`.
    pub fn owns_no_tab(&self) -> bool {
        self.created_targets.is_empty() && self.adopted_targets.is_empty()
    }

    pub fn is_cdp_connection(&self) -> bool {
        self.browser_process.is_none()
    }

    /// The WebSocket URL this manager is connected to. Lets `handle_launch`
    /// compare an explicitly requested `connect <port|url>` endpoint against
    /// the connection it already holds (e.g. the auto-connect relay).
    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    async fn first_tab_readback(&self, detail: &str) {
        let answer = tokio::time::timeout(
            Duration::from_millis(750),
            self.chrome_call("windows", "getAll", json!([{ "windowTypes": ["normal"] }])),
        )
        .await
        .ok()
        .and_then(Result::ok);
        first_tab::note_window_readback(detail, answer.as_ref());
    }

    /// Ensures the browser has at least one page. If `pages` is empty, creates a new
    /// about:blank page and attaches to it.
    pub async fn ensure_page(&mut self) -> Result<(), String> {
        if !self.pages.is_empty() {
            return Ok(());
        }
        self.open_first_tab().await
    }

    /// The first tab of a session that has none (at connect, or
    /// `ensure_page`): created, its delete right saved, attached and its
    /// domains enabled, and only then recorded as the session's page (#486).
    ///
    /// Everything runs under [`first_tab::FIRST_TAB_TOTAL_BUDGET`], with
    /// [`first_tab::FIRST_TAB_CLEANUP_RESERVE`] kept for cleanup. On the relay
    /// nothing is created unless the profile shows an open window. A tab that
    /// cannot be recorded or set up is closed and read back; one that is not
    /// confirmed gone keeps its delete right and is reported as such, never as
    /// "nothing left behind".
    async fn open_first_tab(&mut self) -> Result<(), String> {
        let total = tokio::time::Instant::now() + first_tab::FIRST_TAB_TOTAL_BUDGET;
        let work = total - first_tab::FIRST_TAB_CLEANUP_RESERVE;
        let opens_window = self.require_open_profile_window_by(work).await?;

        let agent_group = self.agent_group();
        let tab_group = self.tab_group_hint();
        let dedicated_window = if opens_window {
            Some(true)
        } else {
            self.dedicated_window()
        };
        let mut params = serde_json::to_value(CreateTargetParams {
            auto_cleanup_ms: crate::group_lifecycle::cleanup_hint(self.via_relay()),
            url: "about:blank".to_owned(),
            agent_group,
            background: None,
            dedicated_window,
            tab_group,
        })
        .map_err(|e| e.to_string())?;
        let creation_id = self
            .via_relay()
            .then(|| uuid::Uuid::new_v4().simple().to_string());
        if let Some(id) = &creation_id {
            params["creationId"] = json!(id);
        }
        // Leave time to verify a late acknowledgement and finish setup, without
        // borrowing any of the ten seconds reserved for cleanup.
        let create_by = if creation_id.is_some() {
            work - Duration::from_secs(3)
        } else {
            work
        };
        let created = tokio::time::timeout_at(
            create_by,
            self.client.send_command_typed::<_, CreateTargetResult>(
                "Target.createTarget",
                &params,
                None,
            ),
        )
        .await
        .unwrap_or_else(|_| Err("no answer within the first-tab budget".into()));
        let target_id =
            match created {
                Ok(result) => {
                    note_tab_group(tab_group, result.tab_group);
                    result.target_id
                }
                Err(error) => {
                    let opened = first_tab::window_opened_after(&error);
                    let mut recovered = None;
                    if let (Some(id), None) = (creation_id, opened) {
                        // The extension consumes a receipt before checking the tab.
                        // A 300 ms per-read timeout lost valid, slower answers. Keep
                        // time for setup and never send a second create request.
                        let receipt_by = (work - Duration::from_secs(1))
                            .min(tokio::time::Instant::now() + Duration::from_secs(2));
                        for attempt in 0..5 {
                            if attempt > 0 {
                                let delay = 180 + super::humanize::next_seed() % 120;
                                tokio::time::sleep_until(receipt_by.min(
                                    tokio::time::Instant::now() + Duration::from_millis(delay),
                                ))
                                .await;
                            }
                            if tokio::time::Instant::now() >= receipt_by {
                                break;
                            }
                            let check = self.client.send_command(
                                "ABExt.firstTabReceipt",
                                Some(json!({"creationId": id})),
                                None,
                            );
                            match tokio::time::timeout_at(receipt_by, check).await {
                                Ok(Ok(reply)) => {
                                    if let Some(tid) =
                                        reply["targetId"].as_str().filter(|t| !t.is_empty())
                                    {
                                        note_tab_group(tab_group, reply["tabGroup"].as_bool());
                                        recovered = Some(tid.to_owned());
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                    }
                    if let Some(tid) = recovered {
                        tid
                    } else {
                        if opens_window {
                            if let Some(value) = opened {
                                first_tab::note_recovery(Some(value), &error);
                            } else {
                                self.first_tab_readback(&error).await;
                            }
                        }
                        return Err(first_tab::create_failure(&error));
                    }
                }
            };
        if opens_window {
            first_tab::note_recovery(Some(true), "opened a background window in this profile");
        }

        // The delete right goes to disk before anything else can fail, so a
        // later `close` can still find the tab if this daemon goes away.
        if let Err(error) = self.try_remember_created_target(&target_id) {
            // Held before any await: if this future is dropped during the
            // cleanup below, the daemon still has the right (#486).
            first_tab::hold_unsaved(&self.ws_url, &target_id);
            let mine = HashSet::from([target_id.clone()]);
            let cleanup = self.clean_up_first_tab(&target_id, total).await;
            let cause =
                format!("saving this session's delete right for its new tab failed ({error})");
            return Err(match cleanup {
                first_tab::Cleanup::Gone => {
                    first_tab::release_unsaved(&self.ws_url, &mine);
                    let _ = self.forget_created_target(&target_id);
                    format!(
                        "{}: {cause}, so the tab was closed again and Chrome confirms it is \
                         gone; nothing is left attached. Fix the session directory, then rerun.",
                        first_tab::FIRST_TAB_SETUP_FAILED
                    )
                }
                first_tab::Cleanup::NotConfirmed { why } => {
                    // One more try at the record before reporting; failing
                    // that, this daemon keeps holding the right.
                    let recorded = self.save_first_tab_record().is_ok();
                    if recorded {
                        first_tab::release_unsaved(&self.ws_url, &mine);
                    }
                    first_tab::cleanup_incomplete(&target_id, &cause, &why, recorded)
                }
            });
        }

        let setup = async {
            let attach: AttachToTargetResult = self
                .client
                .send_command_typed(
                    "Target.attachToTarget",
                    &AttachToTargetParams {
                        target_id: target_id.clone(),
                        flatten: true,
                    },
                    None,
                )
                .await?;
            self.enable_created_domains(&target_id, &attach.session_id, "about:blank", work)
                .await?;
            Ok::<String, String>(attach.session_id)
        };
        let failed = match tokio::time::timeout_at(work, setup).await {
            Ok(Ok(session_id)) => {
                let tab_id = self.next_tab_id;
                self.next_tab_id += 1;
                // A window opened for this tab (the profile had none) is the
                // tab's own: it is not swapped for a tab at the URL.
                if !opens_window {
                    self.connect_scratch = Some(target_id.clone());
                }
                self.pages.push(PageInfo {
                    tab_id,
                    label: None,
                    target_id,
                    session_id,
                    url: "about:blank".to_string(),
                    title: String::new(),
                    target_type: "page".to_string(),
                });
                self.active_page_index = 0;
                // Pin this freshly-created tab (matches `add_page`) so it's a
                // stable anchor from the first command (issue #14).
                self.pin_active_target();
                return Ok(());
            }
            Ok(Err(error)) => error,
            Err(_) => "setting up the new tab did not finish in time".to_string(),
        };
        let cleanup = self.clean_up_first_tab(&target_id, total).await;
        let recorded = match cleanup {
            first_tab::Cleanup::Gone => {
                // A stale entry is harmless (a later close finds it gone), so
                // a failed rewrite does not change what is reported.
                let _ = self.forget_created_target(&target_id);
                true
            }
            first_tab::Cleanup::NotConfirmed { .. } => true,
        };
        Err(first_tab::setup_failure(
            &target_id, &failed, &cleanup, recorded,
        ))
    }

    /// Record `target_id` as created by this session and save the record,
    /// returning the save's failure (the in-memory right is kept either way).
    /// Used only by [`Self::open_first_tab`].
    fn try_remember_created_target(&mut self, target_id: &str) -> Result<(), String> {
        self.created_targets.insert(target_id.to_string());
        self.save_first_tab_record()
    }

    /// Save the ownership record on the first-tab path. A test can make the
    /// save fail on its own thread ([`first_tab_save_fails_for_test`]).
    fn save_first_tab_record(&self) -> Result<(), String> {
        #[cfg(test)]
        if FIRST_TAB_SAVE_FAILS.with(|f| f.get()) {
            return Err("the record could not be written (test)".to_string());
        }
        self.persist_created_targets()
    }

    /// Close a first tab that could not be kept and read it back with
    /// `close`'s own verifier ([`close_and_verify_targets`], #496), never past
    /// `deadline`. Only `Absent` counts as gone.
    async fn clean_up_first_tab(
        &mut self,
        target_id: &str,
        deadline: tokio::time::Instant,
    ) -> first_tab::Cleanup {
        let targets = HashSet::from([target_id.to_string()]);
        let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
        let endpoint = self.ws_url.clone();
        // Kept the moment the lookup confirms it, for this endpoint and
        // target only: if this future is dropped during the close or the
        // read-back, a later `close` can still read the tab back by id.
        let keep = move |target: &str, tab: i64| first_tab::remember_tab_id(&endpoint, target, tab);
        let CloseOutcome {
            verdicts,
            chrome_tabs: tabs,
            ..
        } = close_and_verify_targets_tracking(
            &self.client,
            &targets,
            HashMap::new(),
            self.via_relay(),
            budget,
            &keep,
        )
        .await;
        // The tab id the verifier ended on (a replacement may have moved it),
        // kept for this endpoint and target; dropped once the tab is gone.
        if matches!(verdicts.get(target_id), Some(TabPresence::Absent)) {
            first_tab::forget_tab_ids(&self.ws_url, &targets);
        } else if let Some(tab) = tabs.get(target_id) {
            first_tab::remember_tab_id(&self.ws_url, target_id, *tab);
        }
        let why = match verdicts.get(target_id) {
            Some(TabPresence::Absent) => return first_tab::Cleanup::Gone,
            Some(TabPresence::Present) => "Chrome still lists it".to_string(),
            Some(TabPresence::Unverified(why)) | Some(TabPresence::Unsupported(why)) => why.clone(),
            None => "it was not read back".to_string(),
        };
        if let Some(tab) = tabs.get(target_id) {
            // A live manager's own `close` reads it back with this id too.
            self.dropped_chrome_tabs.insert(target_id.to_string(), *tab);
        }
        first_tab::Cleanup::NotConfirmed { why }
    }

    /// On the relay, refuse before creating a tab unless the profile shows an
    /// open window (#486). Off the relay (a browser we launched, a plain CDP
    /// endpoint) creating a target never brings the user's Chrome forward.
    ///
    /// `Ok(true)`: the profile has no window and this command opted in to
    /// opening one (#883); the tab is then created in a new unfocused window
    /// of this same profile (the extension answering is the one in it).
    /// A window list that cannot be read is still refused.
    async fn require_open_profile_window_by(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<bool, String> {
        if !self.via_relay() {
            return Ok(false);
        }
        let cap = std::cmp::min(
            deadline,
            tokio::time::Instant::now() + first_tab::WINDOW_CHECK_TIMEOUT,
        );
        let answer = tokio::time::timeout_at(
            cap,
            self.chrome_call("windows", "getAll", json!([{ "windowTypes": ["normal"] }])),
        )
        .await
        .unwrap_or_else(|_| Err("the window check got no answer in time".to_string()));
        let ws_url = self.ws_url.clone();
        match first_tab::profile_window_verdict_with(answer, || {
            crate::connect::old_extension_update_steps(&ws_url)
        }) {
            Ok(()) => Ok(false),
            Err(e)
                if e == first_tab::PROFILE_NOT_OPEN && first_tab::open_profile_window_enabled() =>
            {
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    // -----------------------------------------------------------------------
    // Tab management
    // -----------------------------------------------------------------------

    /// Checks if `active_page_index` is still valid and adjusts it if not
    /// (e.g., after a tab was closed).
    pub fn update_active_page_if_needed(&mut self) {
        if self.pages.is_empty() {
            self.active_page_index = 0;
            return;
        }
        if self.active_page_index >= self.pages.len() {
            self.active_page_index = self.pages.len() - 1;
        }
    }

    fn update_active_page_after_removal(&mut self, removed_index: usize) {
        self.active_page_index = active_page_index_after_removal(
            self.active_page_index,
            removed_index,
            self.pages.len(),
        );
    }

    /// The tab this session is pinned to, as `(handle, url)` — for saying which
    /// page a failure was actually about.
    ///
    /// A `debugger_access_denied` reads as a permissions bug and gives the
    /// reader nothing to check (issue #217). Naming the pinned tab and its url
    /// settles it either way: a `chrome-extension://` url IS the cause, and the
    /// expected page rules out "the relay followed the user's active tab" and
    /// sends the next report somewhere useful.
    pub fn pinned_tab_summary(&self) -> Option<(String, String)> {
        let pinned = self.active_target_id.as_deref()?;
        let page = self.pages.iter().find(|p| p.target_id == pinned)?;
        Some((format_tab_id(page.tab_id), page.url.clone()))
    }

    /// One allow-listed `chrome.*` call through the relay (`ABExt.call`),
    /// returning Chrome's result. Needs no debugger access.
    /// Whether Chrome window `window_id` holds a tab the relay does not own
    /// (the user's own tab). `true` when it cannot tell: guessing "agent-only"
    /// is how a recovery ends up switching the user's tab.
    async fn window_holds_user_tabs(&self, window_id: i64) -> bool {
        let Ok(tabs) = self
            .chrome_call("tabs", "query", json!([{ "windowId": window_id }]))
            .await
        else {
            return true;
        };
        let Ok(ext_state) = self.client.send_command("ABExt.state", None, None).await else {
            return true;
        };
        let owned: HashSet<i64> = ext_state
            .get("ownedTabs")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        window_has_unowned_tab(&tabs, &owned)
    }

    async fn chrome_call(
        &self,
        namespace: &str,
        method: &str,
        args: Value,
    ) -> Result<Value, String> {
        let out: Value = self
            .client
            .send_command(
                "ABExt.call",
                Some(json!({ "namespace": namespace, "method": method, "args": args })),
                None,
            )
            .await?;
        Ok(out.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Whether Chrome refuses debugger commands on the pinned tab right now
    /// (#373). One no-op evaluate; `false` when it cannot tell.
    /// The pinned tab's URL as Chrome's tab record has it (`ABExt.inspectTab`,
    /// a browser-level call), for when the page itself cannot be read: a
    /// password manager's frame refuses every page command while it is open.
    /// `None` off the relay or when the extension cannot say.
    async fn pinned_tab_browser_record(&self) -> Result<Value, String> {
        if !self.on_relay() {
            return Err("not on the extension relay".to_string());
        }
        self.active_session_id()?;
        let pinned = self.active_target_id.as_ref().ok_or("no pinned tab")?;
        let page = self
            .pages
            .iter()
            .find(|p| &p.target_id == pinned)
            .ok_or("pinned tab not tracked")?;
        self.client
            .send_command_typed(
                "ABExt.inspectTab",
                &json!({ "sessionId": page.session_id, "targetId": page.target_id }),
                None,
            )
            .await
    }

    /// Recover before dispatch, after the command layer has checked policy and
    /// routed to its actual target. A no-op renderer read can trigger recovery;
    /// the original operation has not run and is never replayed here.
    pub(crate) async fn prepare_native_focus_recovery(
        &self,
        before_policy_url: Option<&str>,
    ) -> Result<(), String> {
        if !super::focus_recovery::enabled() || !self.on_relay() {
            return Ok(());
        }
        let session = self.active_session_id()?.to_string();
        let target = self.active_target_id()?.to_string();
        let live = self.pinned_tab_browser_record().await?;
        let url = live["url"]
            .as_str()
            .ok_or("native recovery could not read the bound tab URL")?
            .to_string();
        let live_target = live["targetId"]
            .as_str()
            .filter(|target| !target.is_empty())
            .ok_or("native recovery could not read the live target binding")?
            .to_string();
        let chrome_tab = live["chromeTabId"]
            .as_i64()
            .ok_or("native recovery could not read the Chrome tab binding")?;
        if Some(url.as_str()) != before_policy_url {
            return Err("native recovery page changed during policy checks; the current page operation was not run".into());
        }
        let probe = || {
            self.client.send_command(
                "Runtime.evaluate",
                Some(json!({"expression":"location.href","returnByValue":true})),
                Some(&session),
            )
        };
        match probe().await {
            Ok(value)
                if value.pointer("/result/value").and_then(Value::as_str) == Some(url.as_str()) =>
            {
                return Ok(())
            }
            Ok(_) => {
                return Err(
                    "native recovery found a different renderer URL; the command was not run"
                        .into(),
                )
            }
            Err(error) if !is_debugger_access_denied(&error) => return Ok(()),
            Err(_) => {}
        }
        if !self.created_targets.contains(&target) {
            return Err(
                "native focus recovery refuses a tab this session did not create; no focus changed"
                    .into(),
            );
        }
        let _permit = super::focus_recovery::take_permit().ok_or(
            "native recovery was already attempted in this invocation; the command was not run",
        )?;
        let prepared = self
            .client
            .send_command(
                "ABExt.nativeFocusPrepare",
                Some(json!({
                    "allowFocusRecovery":true, "targetId":live_target, "sessionId":session, "chromeTabId":chrome_tab, "url":url,
                })),
                None,
            )
            .await?;
        if prepared["prepared"].as_bool() != Some(true) {
            return Err(
                "native preparation was not confirmed; the current page operation was not run"
                    .into(),
            );
        }
        let token = prepared["token"]
            .as_str()
            .filter(|token| token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("malformed native recovery lease; the current page operation was not run")?
            .to_string();
        // Own the cleanup capability before the extension may request focus.
        // A canceled command can now revoke the remaining native sequence.
        super::focus_recovery::register(self.client.clone(), token.clone(), Value::Null)?;
        #[cfg(all(
            windows,
            target_arch = "x86_64",
            feature = "windows-build-identity-prototype",
            feature = "windows-tcp-owner-prototype"
        ))]
        {
            use super::focus_recovery::control::{self, Decision, RelayHint};
            let descriptor =
                control::descriptor_if_negotiated(|| self.client.native_focus_transport())
                    .map_err(|error| format!("{error}; the current page operation was not run"))?;
            if let Some((hint, generation)) = descriptor {
                let (local, host) = hint.endpoints();
                let authorization = match control::request_current(RelayHint {
                    local_port: local.port(), host_port: host.port(), generation,
                }).await {
                    Ok(decision @ (Decision::Admitted | Decision::AlreadyForegroundProcess
                        | Decision::OsDenied { .. } | Decision::Unavailable { .. })) => decision,
                    Ok(Decision::Refused { .. }) => return Err("native foreground authorization was refused; the current page operation was not run".into()),
                    Err(error) => return Err(format!("native foreground authorization failed ({error:?}); the current page operation was not run")),
                };
                super::focus_recovery::record_authorization(authorization)?;
                if !self.client.native_focus_transport_is_current(generation) {
                    return Err("the selected relay connection changed during foreground authorization; the current page operation was not run".into());
                }
            } else {
                super::focus_recovery::record_authorization(Decision::Unavailable {
                    reason: "client did not negotiate the private foreground protocol".into(),
                })?;
            }
        }
        let begun = self
            .client
            .send_command("ABExt.nativeFocusBegin", Some(json!({"token":token})), None)
            .await?;
        super::focus_recovery::record_input(begun["input"].clone())?;
        if begun["started"].as_bool() != Some(true) {
            return Err(format!(
                "{}; the current page operation was not run",
                begun["error"]
                    .as_str()
                    .unwrap_or("native focus recovery was not confirmed")
            ));
        }
        if begun
            .pointer("/input/keyDownAdmitted")
            .and_then(Value::as_u64)
            != Some(1)
            || begun
                .pointer("/input/keyUpAdmitted")
                .and_then(Value::as_u64)
                != Some(1)
            || begun.pointer("/input/delivery").and_then(Value::as_str) != Some("unverified")
            || begun.pointer("/input/replayed").and_then(Value::as_bool) != Some(false)
        {
            return Err("native key admission is unconfirmed; original command was not run".into());
        }
        // Menu removal can finish asynchronously after native key admission.
        // Recheck only this read, never Escape or the original operation.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let verified = tokio::time::timeout_at(deadline, probe()).await
                .map_err(|_| "renderer readiness timed out after native recovery; original command was not run")?;
            match verified {
                Ok(value) => {
                    if value.pointer("/result/value").and_then(Value::as_str) != Some(url.as_str())
                    {
                        return Err("renderer URL changed after native recovery; original command was not run".into());
                    }
                    break;
                }
                Err(error)
                    if is_debugger_access_denied(&error)
                        && tokio::time::Instant::now() < deadline =>
                {
                    let pause = super::humanize::key_dwell(
                        super::humanize::HumanizeLevel::Fast,
                        super::humanize::next_seed(),
                    );
                    tokio::time::sleep(
                        pause.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
                    )
                    .await;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub async fn pinned_tab_url_from_browser(&self) -> Option<String> {
        let live = self.pinned_tab_browser_record().await.ok()?;
        live.get("url").and_then(Value::as_str).map(str::to_string)
    }

    /// Show a hidden pinned tab again before the block check of a click or key
    /// press, so a password manager's menu opens before the check, not during
    /// the press.
    ///
    /// Bitwarden starts opening its inline menu when a field gets the focus,
    /// but on a hidden page the open waits until the page is shown. `fill`
    /// focuses fields while the agent tab is hidden (behind the user's
    /// full-screen window it turns hidden on that focus), so the menu came up
    /// 10-80 ms after the click's own `restore_rendering_before_press` showed
    /// the page, even with the field long blurred, and the press failed with
    /// `action_outcome_unknown` or `debugger_access_denied` (measured in a real
    /// Chrome with Bitwarden 2026.10). Shown here, the menu is in place when
    /// [`Self::pinned_tab_blocked`] looks, and the recovery runs before the
    /// press. `blur` takes the focus out of the field first, as the press would.
    pub async fn wake_pinned_tab(&self, blur: bool) {
        let Ok(session_id) = self.active_session_id().map(str::to_string) else {
            return;
        };
        let shown = if blur {
            super::interaction::restore_rendering_blurring(&self.client, &session_id).await
        } else {
            super::interaction::restore_rendering_if_hidden(&self.client, &session_id).await
        };
        if shown {
            tokio::time::sleep(PENDING_MENU_WAIT).await;
        }
    }

    async fn pinned_tab_debugger_access(&self) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        // This protocol read does not need an isolated world. A cached world
        // setup failure must not masquerade as successful menu cleanup.
        let tree = self
            .client
            .send_command("Page.getFrameTree", None, Some(session_id))
            .await?;
        if tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err("the pinned tab did not return a readable frame tree".to_string());
        }
        Ok(())
    }

    pub async fn pinned_tab_blocked(&self) -> bool {
        matches!(self.pinned_tab_debugger_access().await, Err(error) if is_debugger_access_denied(&error))
    }

    async fn pinned_tab_accessible(&self) -> bool {
        self.pinned_tab_debugger_access().await.is_ok()
    }

    /// Close another extension's frame by hiding the pinned tab for a moment
    /// (#373). A password manager's inline menu blocks every debugger command
    /// while it is open, and closes when its page is hidden (Bitwarden:
    /// `visibilitychange` to `hidden` force-closes it). `chrome.tabs` can do that
    /// with no debugger command, the only kind still refused.
    ///
    /// Only for a tab this session created. A blank tab of our own is put next
    /// to the tab in front of the pinned tab's window and shown for a moment:
    ///
    /// - pinned tab in front: the blank tab hides it, the focused field is
    ///   blurred while it is hidden (so the menu does not reopen when it is
    ///   shown), and the pinned tab comes back;
    /// - pinned tab in the background: a background tab is already hidden, so it
    ///   is shown for a moment and then hidden by the blank tab, which sits where
    ///   the user's tab was; closing it hands the front back to that tab. The
    ///   user sees a flash of well under a second and ends on the tab they were
    ///   on.
    ///
    /// Before #373's fix the blank tab was never shown: the relay creates every
    /// tab inactive (the CLI's `background: false` is ignored), so the tab
    /// in front never changed and the menu stayed open.
    ///
    /// Returns a note for the caller's warning when the front tab could not be
    /// put back exactly; errors when nothing was tried or the menu stayed open.
    ///
    /// `blur_focused: false` (a key press that must reach the focused field):
    /// in the background the field keeps focus, since the tab ends hidden. In
    /// front the tab is shown again, and a focused login field reopens the menu
    /// at once (#449: `press` / `keyboard type` stayed blocked), so focus leaves
    /// the field while the tab is hidden and goes back to it at the end, right
    /// before the command.
    ///
    /// A tab in front whose menu is open again after that gets one more try
    /// with a longer hidden moment: a sign-in widget (Apple's, in an iframe)
    /// puts the cursor back into its field when the tab is shown.
    pub async fn cycle_pinned_tab_visibility(
        &mut self,
        blur_focused: bool,
    ) -> Result<Option<String>, String> {
        // `--clear-extension-frames`: a frame another extension keeps in the
        // tab (1Password's hidden sign-in frame) blocks it whatever the
        // window does, so remove it first; the tab flips below are for menus.
        let mut cleared: Option<String> = None;
        if clear_extension_frames_enabled() {
            match self.clear_extension_frames().await {
                Ok(note) => match self.confirm_frame_cleanup(&note).await {
                    Ok(()) => return Ok(Some(note)),
                    Err((true, detail)) => cleared = Some(detail),
                    Err((false, detail)) => return Err(detail),
                },
                Err(e) => cleared = Some(e),
            }
        }
        let out = self.cycle_pinned_tab_visibility_menus(blur_focused).await;
        match (out, cleared) {
            (Err(e), Some(c)) => Err(format!("{e}; {c}")),
            (Ok(note), Some(detail)) => Ok(Some(match note {
                Some(note) => format!("{detail}; {note}"),
                None => detail,
            })),
            (out, _) => out,
        }
    }

    /// [`Self::clear_extension_frames`], and `Ok` only when the tab then
    /// answers the debugger again.
    pub async fn clear_extension_frames_unblocking(&self) -> Result<String, String> {
        let note = self.clear_extension_frames().await?;
        self.confirm_frame_cleanup(&note)
            .await
            .map_err(|(_, detail)| detail)?;
        Ok(note)
    }

    /// Keep a missing or unreadable frame-tree reply distinct from an explicit
    /// access denial. Neither confirms that cleanup restored debugger access.
    async fn confirm_frame_cleanup(&self, note: &str) -> Result<(), (bool, String)> {
        match self.pinned_tab_debugger_access().await {
            Ok(()) => {
                record_frame_cleanup(
                    "removed",
                    &format!("{note}; Chrome accepted a frame-tree read"),
                );
                Ok(())
            }
            Err(error) => {
                let denied = is_debugger_access_denied(&error);
                let detail = format!("{note}; frame-tree read failed: {error}");
                record_frame_cleanup(
                    if denied {
                        "still_blocked"
                    } else {
                        "unconfirmed"
                    },
                    &detail,
                );
                Err((denied, detail))
            }
        }
    }

    /// Remove the frames other extensions keep in the pinned tab, through
    /// ab-connect (`ABExt.clearExtensionFrames`, 0.5.108+). Only a tab this
    /// session created. The note names what went.
    async fn clear_extension_frames(&self) -> Result<String, String> {
        let not_applicable = |detail: &str| {
            record_frame_cleanup("not_applicable", detail);
            detail.to_string()
        };
        if !self.on_relay() {
            return Err(not_applicable("not on the extension relay"));
        }
        let pinned = self
            .active_target_id
            .as_ref()
            .ok_or_else(|| not_applicable("no pinned tab"))?;
        if !self.created_targets.contains(pinned) {
            return Err(not_applicable(
                "the pinned tab was not created by this session",
            ));
        }
        let page = self
            .pages
            .iter()
            .find(|p| &p.target_id == pinned)
            .ok_or_else(|| not_applicable("pinned tab not tracked"))?;
        let out = self
            .client
            .send_command(
                "ABExt.clearExtensionFrames",
                Some(json!({ "sessionId": page.session_id, "targetId": page.target_id })),
                None,
            )
            .await
            .map_err(|error| {
                if extension_method_unsupported(&error, "ABExt.clearExtensionFrames") {
                    not_applicable("the installed extension does not support frame cleanup")
                } else if error.contains("clearExtensionFrames: no site access") {
                    not_applicable(CLEANUP_NO_SITE_ACCESS)
                } else if error.contains("clearExtensionFrames: only a tab chrome-use created") {
                    not_applicable("the extension does not own this tab")
                } else if error.contains("clearExtensionFrames: the tab has no web frame") {
                    not_applicable("the tab has no web frame eligible for cleanup")
                } else {
                    record_frame_cleanup("unconfirmed", &error);
                    error
                }
            })?;
        extension_frames_note(&out).inspect_err(|detail| {
            let status = if out["removed"].as_array().is_some_and(Vec::is_empty) {
                "none_removed"
            } else {
                "unconfirmed"
            };
            record_frame_cleanup(status, detail);
        })
    }

    pub async fn cycle_pinned_tab_visibility_menus(
        &mut self,
        blur_focused: bool,
    ) -> Result<Option<String>, String> {
        match self
            .cycle_pinned_tab_visibility_once(blur_focused, false)
            .await
        {
            Err(e) if e == MENU_STILL_OPEN_IN_FRONT => self
                .cycle_pinned_tab_visibility_once(blur_focused, true)
                .await
                .map_err(|e| {
                    if e == MENU_STILL_OPEN_IN_FRONT {
                        format!(
                            "{MENU_STILL_OPEN}, twice. Either the page puts the cursor back \
                             into its login field whenever the tab is shown, which reopens the \
                             menu, or the frame is the password manager's \"save login?\" bar \
                             (it appears after a sign-in and does not close when the tab is \
                             hidden; the user closes it with its X or Save)"
                        )
                    } else {
                        e
                    }
                }),
            other => other,
        }
    }

    /// One cycle; on every exit (refocused, menu still open, a tab call that
    /// failed) the remembered field handles are released.
    async fn cycle_pinned_tab_visibility_once(
        &mut self,
        blur_focused: bool,
        second_try: bool,
    ) -> Result<Option<String>, String> {
        let session = self.active_target_id.as_ref().and_then(|t| {
            self.pages
                .iter()
                .find(|p| &p.target_id == t)
                .map(|p| p.session_id.clone())
        });
        let Some(session) = session else {
            return self
                .cycle_pinned_tab_visibility_inner(blur_focused, second_try)
                .await;
        };
        super::element::release_after(
            self.client.clone(),
            &session,
            REFOCUS_GROUP,
            self.cycle_pinned_tab_visibility_inner(blur_focused, second_try),
        )
        .await
    }

    async fn cycle_pinned_tab_visibility_inner(
        &mut self,
        blur_focused: bool,
        second_try: bool,
    ) -> Result<Option<String>, String> {
        if !self.on_relay() {
            return Err("not on the extension relay".to_string());
        }
        let pinned = self.active_target_id.clone().ok_or("no pinned tab")?;
        if !self.created_targets.contains(&pinned) {
            return Err(
                "the pinned tab was not created by this session, and chrome-use \
                        does not switch the user's own tabs"
                    .to_string(),
            );
        }
        let page = self
            .pages
            .iter()
            .find(|p| p.target_id == pinned)
            .ok_or("pinned tab not tracked")?;
        let session_id = page.session_id.clone();
        let live: Value = self
            .client
            .send_command_typed(
                "ABExt.inspectTab",
                &json!({ "sessionId": page.session_id, "targetId": page.target_id }),
                None,
            )
            .await?;
        let chrome_tab = live
            .get("chromeTabId")
            .and_then(Value::as_i64)
            .ok_or("no Chrome tab id")?;
        let window_id = live
            .get("windowId")
            .and_then(Value::as_i64)
            .ok_or("no Chrome window id")?;
        let in_front = live.get("active").and_then(Value::as_bool) == Some(true);
        // In front, focus that must stay in the field leaves it while the tab
        // is hidden and is put back at the end (see above).
        let refocus = in_front && !blur_focused;
        let window = self
            .chrome_call("windows", "get", json!([window_id]))
            .await
            .unwrap_or(Value::Null);
        if window.get("state").and_then(Value::as_str) == Some("minimized") {
            return Err(
                "its window is minimized, so switching tabs in it hides nothing".to_string(),
            );
        }
        // Chrome is not the frontmost app: every tab of the window already
        // counts as hidden, so the flip below changes nothing (#449). Take
        // focus out of the field instead, which closes Bitwarden's menu the
        // way a click elsewhere does. Not when the key press must reach the
        // field: focusing it again reopens the menu. A background tab is
        // hidden whatever the window: Bitwarden can reopen its menu there
        // after closing it, and the agent-window nudge below did not close
        // that one in a real Chrome, so it gets the same first try.
        let mut blur_failure = None;
        let unfocused = window.get("focused").and_then(Value::as_bool) == Some(false);
        if blur_focused && (unfocused || !in_front) {
            match self.close_menu_by_blur(&session_id, &pinned).await {
                Ok(()) => return Ok(None),
                Err(e) => blur_failure = Some(e),
            }
        }
        // The flip below switches tabs in this window. For a tab in the
        // background that means showing it next to the front tab, which in a
        // window with the user's own tabs would grab their tab, even for
        // 150ms. There (where agent tabs live since 1.5.236) the menu is
        // closed without touching that window: see
        // `close_menu_from_agent_window`.
        //
        // A tab in front is this session's own tab (checked above), so the
        // flip only puts a blank tab right of it for a moment and switches
        // back: none of the user's tabs is activated, and the user's window
        // keeps the focus. Bitwarden does not close the menu of the tab in
        // front of the focused window on another window's tab switch, so
        // this is the only way it closes without the user pressing Escape
        // (#750).
        if !in_front && self.window_holds_user_tabs(window_id).await {
            return self
                .close_menu_from_agent_window(window_id)
                .await
                .map_err(|e| with_blur_failure(e, blur_failure.as_deref()));
        }
        let front = self
            .chrome_call(
                "tabs",
                "query",
                json!([{ "active": true, "windowId": window_id }]),
            )
            .await?;
        let front = front
            .as_array()
            .and_then(|tabs| tabs.first())
            .cloned()
            .ok_or("no tab is in front of its window")?;
        let front_tab = front
            .get("id")
            .and_then(Value::as_i64)
            .ok_or("no front tab id")?;
        let front_index = front.get("index").and_then(Value::as_i64).unwrap_or(0);
        // The user picked another tab since the tab was inspected: it is not
        // in front any more, and the flip would take their choice away.
        if in_front && front_tab != chrome_tab {
            return Err(
                "the user switched to another tab in that window just now, so chrome-use \
                 left the tabs alone"
                    .to_string(),
            );
        }
        // Activating a tab expands its collapsed group; put that back after.
        let collapsed_group =
            match live_group(&self.chrome_call("tabs", "get", json!([chrome_tab])).await) {
                Some(group) => {
                    let info = self
                        .chrome_call("tabGroups", "get", json!([group]))
                        .await
                        .unwrap_or(Value::Null);
                    (info.get("collapsed").and_then(Value::as_bool) == Some(true)).then_some(group)
                }
                None => None,
            };

        let created: Value = self
            .client
            .send_command(
                "Target.createTarget",
                // In the agent window, never the user's active window: the
                // extension otherwise creates it wherever the user is.
                Some(json!({ "url": "about:blank", "background": false, "dedicatedWindow": true })),
                None,
            )
            .await?;
        // Owned from the start, so `close` cleans it up if closing it here
        // fails; released only once Chrome confirms it is gone.
        let temp = created
            .get("targetId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or("the blank tab has no target id")?;
        self.remember_created_target(&temp);
        let temp_tab = self
            .client
            .send_command_typed::<_, Value>("ABExt.inspectTab", &json!({ "targetId": temp }), None)
            .await
            .ok()
            .and_then(|v| v.get("chromeTabId").and_then(Value::as_i64));

        let flipped = match temp_tab {
            Some(temp_tab) => {
                self.flip_visibility(
                    chrome_tab,
                    temp_tab,
                    window_id,
                    front_index,
                    in_front,
                    (blur_focused || refocus).then_some(session_id.as_str()),
                    refocus,
                    if second_try { 900 } else { 300 },
                )
                .await
            }
            None => Err("the blank tab has no Chrome tab id".to_string()),
        };

        let closed = self
            .client
            .send_command(
                "Target.closeTarget",
                Some(json!({ "targetId": temp })),
                None,
            )
            .await
            .ok()
            .and_then(|v| v.get("success").and_then(Value::as_bool))
            .unwrap_or(false);
        if closed {
            let _ = self.forget_created_target(&temp);
        }
        // The field focus was taken from, to be focused again at the end.
        let remembered = flipped?;

        let mut note = None;
        if in_front {
            // Bitwarden re-inserts its overlay frame for a moment when the tab is
            // shown again, even with no field focused; a command sent at once hits
            // it. Let that settle before the caller repeats anything (#373).
            tokio::time::sleep(Duration::from_millis(700)).await;
        } else {
            // Closing the blank tab hands the front to the tab now at its index:
            // the one the user was on. Check, and say so if Chrome chose another.
            tokio::time::sleep(Duration::from_millis(120)).await;
            let now = self
                .chrome_call(
                    "tabs",
                    "query",
                    json!([{ "active": true, "windowId": window_id }]),
                )
                .await
                .ok()
                .and_then(|v| v.as_array().and_then(|t| t.first()).cloned());
            let now_id = now
                .as_ref()
                .and_then(|t| t.get("id"))
                .and_then(Value::as_i64);
            if now_id.is_some() && now_id != Some(front_tab) {
                let back = self
                    .chrome_call("tabs", "update", json!([front_tab, { "active": true }]))
                    .await;
                if back.is_err() {
                    let title = now
                        .as_ref()
                        .and_then(|t| t.get("title"))
                        .and_then(Value::as_str)
                        .map(sanitize_title)
                        .unwrap_or_default();
                    note = Some(format!(
                        "Chrome put a different tab in front of that window afterwards \
                         (\"{title}\") instead of the one that was there (Chrome tab \
                         {front_tab}); tell the user if it matters"
                    ));
                }
            }
            if let Some(session) = blur_focused.then_some(session_id.as_str()) {
                // The pinned tab is hidden again; take focus out of the field so
                // the menu does not reopen the next time it is shown.
                tokio::time::sleep(Duration::from_millis(150)).await;
                self.blur_focused_field(session, false).await;
            }
        }
        if let Some(group) = collapsed_group {
            let _ = self
                .chrome_call("tabGroups", "update", json!([group, { "collapsed": true }]))
                .await;
        }
        // The menu closes asynchronously (a message round trip inside the
        // password manager). Give it a moment before calling it a failure.
        for _ in 0..6 {
            if self.pinned_tab_accessible().await {
                if refocus {
                    self.refocus_remembered_field(&session_id, &remembered)
                        .await;
                }
                return Ok(note);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        // Hiding the tab closes the menu only when the page was visible to
        // begin with. Chrome on macOS reports every tab of a window that
        // another app covers (or that sits on another Space) as hidden, so
        // with the user working in another app the switches change nothing
        // (#449: the agent's terminal was in front of Chrome).
        let window_focused = self
            .chrome_call("windows", "get", json!([window_id]))
            .await
            .ok()
            .and_then(|w| w.get("focused").and_then(Value::as_bool));
        if window_focused == Some(false) {
            return Err(with_blur_failure(
                MENU_COVERED_WINDOW.to_string(),
                blur_failure.as_deref(),
            ));
        }
        Err(if in_front {
            MENU_STILL_OPEN_IN_FRONT
        } else {
            MENU_STILL_OPEN
        }
        .to_string())
    }

    /// Close a password manager's menu by blurring the focused field of the
    /// pinned tab from the extension (`ABExt.blurFocusedField`, 0.5.90): no
    /// debugger command, no tab switch. Bitwarden closes its menu when its
    /// field blurs and none of its frames has the focus; on a hidden page
    /// that is not enough, and the extension also sends `visibilitychange`
    /// (0.5.92, stealth mode off). Needs the extension's optional site
    /// access; an older extension does not know the method. Either way the
    /// error says why, for the caller's message.
    async fn close_menu_by_blur(&self, session_id: &str, target_id: &str) -> Result<(), String> {
        let out: Value = self
            .client
            .send_command(
                "ABExt.blurFocusedField",
                Some(json!({ "sessionId": session_id, "targetId": target_id })),
                None,
            )
            .await?;
        let count = |key: &str| out.get(key).and_then(Value::as_u64).unwrap_or(0);
        // With stealth mode on the extension does not send the page the
        // `visibilitychange` that makes Bitwarden close a menu it reopened
        // on a hidden page (menu-blur.js, 0.5.92); older extensions never do.
        let stealth = out.get("stealth").and_then(Value::as_bool) == Some(true);
        let why_open = if stealth {
            " (stealth mode is on, so chrome-use did not send a synthetic visibility event; \
             close the password manager's UI manually if its menu remains open)"
        } else {
            ""
        };
        if count("blurred") == 0 && count("nudged") == 0 {
            return Err(format!("no field had the focus{why_open}"));
        }
        // The menu closes after a message round trip inside the password manager.
        for _ in 0..6 {
            if self.pinned_tab_accessible().await {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(format!(
            "the field lost the focus and the menu stayed open{why_open}"
        ))
    }

    /// Close a password manager's menu on a background tab of the user's
    /// window without switching anything there: activate a blank tab of our
    /// own in the agent window instead.
    ///
    /// Bitwarden (2026.10, `OverlayBackground.handleOverlayCiphersUpdate`)
    /// runs on every `tabs.onActivated` in any window and force-closes the
    /// inline menu of the tab holding the focused field whenever that tab is
    /// not the one in front of the last focused window, which a background
    /// tab never is. Activating a tab in another window fires that event
    /// while the user's window, its front tab and the focus stay as they
    /// were.
    ///
    /// The agent window is kept minimized for this. A tab activated in a
    /// minimized window fires the event and shows nothing (measured on macOS
    /// with Chrome for Testing 155: no window on screen, no focus change).
    /// Chrome cannot open a window minimized without showing and focusing it
    /// first, so when there is no agent window, the first recovery opens one
    /// unfocused (it is seen for about a second while it minimizes), keeps
    /// its blank tab, and minimizes it; every later recovery in the session
    /// only adds and removes a tab there. The kept tab is a tab this session
    /// created, so it closes with the session, and the window with it. An
    /// agent window that holds other agent tabs (`--window dedicated`) is
    /// used as it is and never minimized.
    ///
    /// The menu has to be seen closed (a debugger command on the tab runs
    /// again); a password manager that does not close it this way, or a
    /// locked vault (Bitwarden only refreshes an unlocked one), is reported.
    /// The field keeps the focus: the tab is never shown, so nothing focuses
    /// it again, and writing into a field that has the focus fires no focus
    /// event to reopen the menu on.
    async fn close_menu_from_agent_window(
        &mut self,
        user_window: i64,
    ) -> Result<Option<String>, String> {
        let created: Value = self
            .client
            .send_command(
                "Target.createTarget",
                Some(json!({ "url": "about:blank", "background": false, "dedicatedWindow": true })),
                None,
            )
            .await
            .map_err(|e| {
                format!("{USER_WINDOW_MENU}, and no tab could be opened in the agent window ({e})")
            })?;
        let temp = created
            .get("targetId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or("the blank tab has no target id")?;
        self.remember_created_target(&temp);
        let nudged = self.activate_in_agent_window(&temp, user_window).await;
        // A window opened just now for this holds only the blank tab: keep
        // the tab and minimize the window, for the next time.
        let parked = match &nudged {
            Ok(n) if n.only_tab && !n.minimized => self
                .chrome_call(
                    "windows",
                    "update",
                    json!([n.window, { "state": "minimized" }]),
                )
                .await
                .is_ok(),
            _ => false,
        };
        if !parked {
            let closed = self
                .client
                .send_command(
                    "Target.closeTarget",
                    Some(json!({ "targetId": temp })),
                    None,
                )
                .await
                .ok()
                .and_then(|v| v.get("success").and_then(Value::as_bool))
                .unwrap_or(false);
            if closed {
                let _ = self.forget_created_target(&temp);
            }
        }
        if let Some(tab) = nudged?.before {
            // The tab that was in front of the agent window before.
            let _ = self
                .chrome_call("tabs", "update", json!([tab, { "active": true }]))
                .await;
        }
        // The password manager closes its menu after a message round trip.
        for _ in 0..8 {
            if self.pinned_tab_accessible().await {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(MENU_STILL_OPEN_ELSEWHERE.to_string())
    }

    /// Put the blank tab `temp` in front of its window, which must be the
    /// agent window (only agent tabs), never `user_window`.
    async fn activate_in_agent_window(
        &self,
        temp: &str,
        user_window: i64,
    ) -> Result<AgentWindowNudge, String> {
        let info: Value = self
            .client
            .send_command_typed("ABExt.inspectTab", &json!({ "targetId": temp }), None)
            .await?;
        let (Some(tab), Some(window)) = (
            info.get("chromeTabId").and_then(Value::as_i64),
            info.get("windowId").and_then(Value::as_i64),
        ) else {
            return Err("the blank tab has no Chrome tab or window id".to_string());
        };
        if window == user_window || self.window_holds_user_tabs(window).await {
            return Err(format!(
                "{USER_WINDOW_MENU}, and the extension opened the blank tab in a window with \
                 the user's own tabs, so nothing was switched there"
            ));
        }
        let tabs = self
            .chrome_call("tabs", "query", json!([{ "windowId": window }]))
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let before = tabs
            .iter()
            .find(|t| t.get("active").and_then(Value::as_bool) == Some(true))
            .and_then(|t| t.get("id").and_then(Value::as_i64))
            .filter(|id| *id != tab);
        let minimized = self
            .chrome_call("windows", "get", json!([window]))
            .await
            .ok()
            .and_then(|w| {
                w.get("state")
                    .and_then(Value::as_str)
                    .map(|s| s == "minimized")
            })
            .unwrap_or(false);
        self.chrome_call("tabs", "update", json!([tab, { "active": true }]))
            .await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok(AgentWindowNudge {
            window,
            before,
            only_tab: tabs.len() == 1,
            minimized,
        })
    }

    /// The tab switches of [`Self::cycle_pinned_tab_visibility`]; the caller
    /// closes the blank tab whatever happens here.
    #[allow(clippy::too_many_arguments)]
    async fn flip_visibility(
        &self,
        chrome_tab: i64,
        temp_tab: i64,
        window_id: i64,
        front_index: i64,
        in_front: bool,
        blur_session: Option<&str>,
        remember_focus: bool,
        hidden_ms: u64,
    ) -> Result<Vec<String>, String> {
        let activate = |tab: i64| json!([tab, { "active": true }]);
        // In front: right of the pinned tab. In the background: where the
        // user's tab is, so that closing the blank tab returns the front to it.
        let index = if in_front {
            front_index + 1
        } else {
            front_index
        };
        self.chrome_call(
            "tabs",
            "move",
            json!([temp_tab, { "windowId": window_id, "index": index }]),
        )
        .await?;
        let mut remembered = Vec::new();
        if in_front {
            self.chrome_call("tabs", "update", activate(temp_tab))
                .await?;
            tokio::time::sleep(Duration::from_millis(hidden_ms)).await;
            // While the tab is hidden the menu's frame is gone and debugger
            // commands work again. Take focus out of the field it was attached
            // to: Bitwarden reopens its menu on a focused login field as soon
            // as the tab is shown, so the repeat hit the same block (#373).
            // The value typed so far stays.
            if let Some(session) = blur_session {
                remembered = self.blur_focused_field(session, remember_focus).await;
            }
            // Back to the pinned tab only if the blank tab is still the one in
            // front: a tab the user picked meanwhile stays in front.
            let now = self
                .chrome_call(
                    "tabs",
                    "query",
                    json!([{ "active": true, "windowId": window_id }]),
                )
                .await
                .ok()
                .and_then(|v| v.as_array().and_then(|t| t.first()).cloned())
                .and_then(|t| t.get("id").and_then(Value::as_i64));
            if now.is_some() && now != Some(temp_tab) {
                return Err(
                    "the user switched to another tab while chrome-use was closing the menu; \
                     that tab stays in front"
                        .to_string(),
                );
            }
            self.chrome_call("tabs", "update", activate(chrome_tab))
                .await?;
        } else {
            // Shown, then hidden: the hide is what closes the menu.
            self.chrome_call("tabs", "update", activate(chrome_tab))
                .await?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            self.chrome_call("tabs", "update", activate(temp_tab))
                .await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(remembered)
    }

    /// Take focus out of the focused field: in the page, and in its
    /// same-process child frames, where a sign-in form in an iframe keeps its
    /// own focused field (#449). With `remember`, returns handles to the
    /// fields it blurred (the page's first) for
    /// [`Self::refocus_remembered_field`]. A handle, not a marker attribute:
    /// a MutationObserver on the page sees an attribute written and removed.
    pub(crate) async fn blur_focused_field(&self, session_id: &str, remember: bool) -> Vec<String> {
        let keep = if remember {
            "return a.tagName !== 'IFRAME' && a.tagName !== 'FRAME' ? a : null;"
        } else {
            "return null;"
        };
        let expression = format!(
            "(() => {{ const a = document.activeElement; \
             if (a && a !== document.body && a.blur) {{ a.blur(); {keep} }} return null; }})()"
        );
        let blur = |context: Option<i64>| {
            let mut params = json!({
                "expression": expression,
                "returnByValue": false,
                "objectGroup": REFOCUS_GROUP,
            });
            if let Some(context) = context {
                params["contextId"] = json!(context);
            }
            self.client
                .send_command("Runtime.evaluate", Some(params), Some(session_id))
        };
        let held = |reply: Result<Value, String>| {
            reply.ok().and_then(|v| {
                v.pointer("/result/objectId")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
        };
        let _ = self
            .client
            .send_command(
                "Runtime.releaseObjectGroup",
                Some(json!({ "objectGroup": REFOCUS_GROUP })),
                Some(session_id),
            )
            .await;
        // Frames first: the page's own blur moves focus off the frame element.
        let mut frames = Vec::new();
        for context in self.child_frame_worlds(session_id).await {
            frames.extend(held(blur(Some(context)).await));
        }
        let mut remembered: Vec<String> = held(blur(None).await).into_iter().collect();
        remembered.extend(frames);
        remembered
    }

    /// Put focus back on the field [`Self::blur_focused_field`] remembered, in
    /// the page or in a child frame. Last, right before the command that needs
    /// it: the menu reopens on it a moment later.
    pub(crate) async fn refocus_remembered_field(&self, session_id: &str, remembered: &[String]) {
        for object in remembered {
            let focused = self
                .client
                .send_command(
                    "Runtime.callFunctionOn",
                    Some(json!({
                        "objectId": object,
                        "functionDeclaration": "function() { if (!this.isConnected) return false; \
                            this.focus({ preventScroll: true }); return true; }",
                        "returnByValue": true,
                    })),
                    Some(session_id),
                )
                .await
                .ok()
                .and_then(|v| v.pointer("/result/value").and_then(Value::as_bool))
                == Some(true);
            if focused {
                break;
            }
        }
        let _ = self
            .client
            .send_command(
                "Runtime.releaseObjectGroup",
                Some(json!({ "objectGroup": REFOCUS_GROUP })),
                Some(session_id),
            )
            .await;
    }

    /// An isolated world in each same-process child frame of the page (at most
    /// a handful), to reach a field focused inside a frame.
    async fn child_frame_worlds(&self, session_id: &str) -> Vec<i64> {
        let Ok(tree) = self
            .client
            .send_command_no_params("Page.getFrameTree", Some(session_id))
            .await
        else {
            return Vec::new();
        };
        let mut frames = Vec::new();
        super::element::flatten_frame_tree(&tree["frameTree"], true, &mut frames);
        let mut worlds = Vec::new();
        for (frame_id, _, is_top) in frames.into_iter().take(9) {
            if is_top {
                continue;
            }
            if let Some(id) = self
                .client
                .send_command(
                    "Page.createIsolatedWorld",
                    Some(json!({ "frameId": frame_id, "worldName": "chrome_use_focus" })),
                    Some(session_id),
                )
                .await
                .ok()
                .and_then(|v| v.get("executionContextId").and_then(Value::as_i64))
            {
                worlds.push(id);
            }
        }
        worlds
    }

    /// Like `pinned_tab_summary`, but with the url Chrome reports for the tab
    /// right now. While debugger access is blocked the daemon receives no page
    /// events, so its cached url stays on the page where the block began. After
    /// the user logs in and the tab moves on, the note kept naming the old page
    /// (#357). `chrome.tabs` metadata needs no debugger access, so ask it and
    /// refresh the cache. Falls back to the cached url when it cannot ask.
    /// After a renderer command timed out on the relay (#661): ask the
    /// extension about the pinned tab through `chrome.tabs`, which does not
    /// need the page's renderer. `None` off the relay or with no pinned tab.
    pub async fn probe_pinned_tab(&self) -> Option<TabProbe> {
        if !self.on_relay() {
            return None;
        }
        let pinned = self.active_target_id.clone()?;
        let page = self.pages.iter().find(|p| p.target_id == pinned)?;
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            self.client.send_command_typed::<_, Value>(
                "ABExt.inspectTab",
                &json!({ "sessionId": page.session_id, "targetId": page.target_id }),
                None,
            ),
        )
        .await;
        Some(match reply {
            Ok(Ok(info)) => TabProbe::Alive {
                status: info.get("status").and_then(Value::as_str).map(String::from),
                discarded: info.get("discarded") == Some(&Value::Bool(true)),
                frozen: info.get("frozen") == Some(&Value::Bool(true)),
            },
            Ok(Err(error)) => TabProbe::Unreachable(error),
            Err(_) => TabProbe::Unreachable(
                "the extension did not answer about the tab within 3 s either".into(),
            ),
        })
    }

    pub async fn live_pinned_tab_summary(&mut self) -> Option<(String, String)> {
        let pinned = self.active_target_id.clone()?;
        let index = self.pages.iter().position(|p| p.target_id == pinned)?;
        if self.on_relay() {
            let page = &self.pages[index];
            let live: Option<Value> = self
                .client
                .send_command_typed(
                    "ABExt.inspectTab",
                    &json!({ "sessionId": page.session_id, "targetId": page.target_id }),
                    None,
                )
                .await
                .ok();
            if let Some(url) = live
                .as_ref()
                .and_then(|v| v.get("url"))
                .and_then(|v| v.as_str())
                .filter(|u| !u.is_empty())
            {
                let title = live
                    .as_ref()
                    .and_then(|v| v.get("title"))
                    .and_then(|v| v.as_str())
                    .map(sanitize_title);
                let page = &mut self.pages[index];
                page.url = url.to_string();
                if let Some(title) = title {
                    page.title = title;
                }
            }
        }
        let page = &self.pages[index];
        Some((format_tab_id(page.tab_id), page.url.clone()))
    }

    /// Which tab this observation is about: `(tabId, targetId, url)`.
    ///
    /// Deliberately no account or profile email. The point is only "is this
    /// still the same target as last time" — a caller that cannot tell reuses
    /// refs from one page against another, which is how a rebinding or a
    /// navigation turns into a mis-click (issue #237).
    pub fn observed_target(&self) -> Option<(String, String, String)> {
        let i = self.resolved_active_index();
        let page = self.pages.get(i)?;
        Some((
            format_tab_id(page.tab_id),
            page.target_id.clone(),
            page.url.clone(),
        ))
    }

    /// The page this session's tools are pointed at, read from the manager's
    /// own fields: no CDP call. See [`ActingTarget`].
    pub fn acting_target(&self) -> Option<ActingTarget> {
        self.pages
            .get(self.resolved_active_index())
            .map(ActingTarget::of)
    }

    /// A manager on `url` (see [`fake_cdp`]) holding `pages`, pinned to the
    /// first one.
    #[cfg(test)]
    pub(crate) async fn for_test(url: &str, pages: Vec<PageInfo>) -> Self {
        Self {
            setup_pending: true,
            connect_scratch: None,
            client: Arc::new(CdpClient::connect(url).await.unwrap()),
            browser_process: None,
            ws_url: url.to_string(),
            next_tab_id: pages.iter().map(|p| p.tab_id + 1).max().unwrap_or(1),
            active_target_id: pages.first().map(|p| p.target_id.clone()),
            pages,
            active_page_index: 0,
            default_timeout_ms: 25_000,
            download_path: None,
            ignore_https_errors: false,
            visited_origins: HashSet::new(),
            created_targets: HashSet::new(),
            adopted_targets: HashSet::new(),
            foreign_at_connect: HashSet::new(),
            requested_page_targets: HashSet::new(),
            forced_targets: HashMap::new(),
            kept_targets: HashSet::new(),
            dropped_chrome_tabs: HashMap::new(),
            persisted_chrome_tabs: Default::default(),
            persisted_adopted: Default::default(),
            named_adoptions: HashSet::new(),
            dropped_tabs: HashMap::new(),
            close_sent: HashSet::new(),
            relay_target_misses: HashMap::new(),
            listing_aliases: HashMap::new(),
            relay_scoped: false,
            lost_tab_refs: Vec::new(),
            capture_console: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_active_for_test(&mut self, target_id: &str) {
        self.active_target_id = Some(target_id.to_string());
    }

    /// The session's page with this tab ref (`t3`), from its own fields.
    pub fn tab_target(&self, tab_ref: &str) -> Option<ActingTarget> {
        self.pages
            .iter()
            .find(|p| format_tab_id(p.tab_id) == tab_ref)
            .map(ActingTarget::of)
    }

    pub fn tab_list(&self) -> Vec<Value> {
        let active = self.resolved_active_index();
        let pinned = self.active_target_id.as_deref();
        let enforce_pin = self.agent_group().is_some();
        self.pages
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let mut tab = json!({
                    "tabId": format_tab_id(p.tab_id),
                    // Stable CDP target id. Unlike `t<N>` (per-session, reassigned
                    // each connect) this is the same handle across every session
                    // attached to the relayed Chrome, so it's how you adopt a
                    // specific pre-existing tab from another session (issue #21).
                    "targetId": p.target_id,
                    "label": p.label,
                    "title": p.title,
                    "url": p.url,
                    "type": p.target_type,
                    // A dangling relay pin is a deliberate tombstone after the
                    // bound tab disappears. Do not render a surviving scratch
                    // tab as active merely because the lenient index fallback
                    // points there (issue #149).
                    "active": if enforce_pin {
                        pinned == Some(p.target_id.as_str())
                    } else {
                        i == active
                    },
                });
                if let Some((target, discarded)) = self.listing_aliases.get(&p.target_id) {
                    tab["targetId"] = json!(target);
                    tab["discarded"] = json!(discarded);
                }
                if let Some(ownership) = tab_ownership(
                    self.browser_process.is_none(),
                    &p.target_id,
                    &self.created_targets,
                    &self.adopted_targets,
                ) {
                    tab["ownership"] = json!(ownership);
                }
                tab
            })
            .collect()
    }

    /// The active tab's stable handle + current location, for `chrome-use
    /// current` (#26). `targetId` survives cross-process navigation, so it's the
    /// handle an agent should hold across a multi-step flow.
    pub fn active_page_info(&self) -> Option<Value> {
        let i = self.resolved_active_index();
        if self.agent_group().is_some()
            && self
                .active_target_id
                .as_deref()
                .is_some_and(|tid| self.pages.get(i).is_none_or(|p| p.target_id != tid))
        {
            return None;
        }
        self.pages.get(i).map(|p| {
            json!({
                "tabId": format_tab_id(p.tab_id),
                "targetId": p.target_id,
                "label": p.label,
                "url": p.url,
                "title": p.title,
            })
        })
    }

    /// Stable `tab_id` for a page identified by its CDP `targetId`, if tracked.
    /// Lets callers adopt a tab by the cross-session-stable target id.
    pub fn tab_id_for_target(&self, target_id: &str) -> Option<u32> {
        self.pages
            .iter()
            .find(|p| p.target_id == target_id)
            .map(|p| p.tab_id)
    }

    /// Re-pull the live target set and reconcile `self.pages`: adopt tabs that
    /// appeared since connect (another session's tab, or one that just
    /// re-attached after a cross-process nav), refresh url/title on known tabs,
    /// and drop tabs that are gone (clearing phantom rows). Never steals focus —
    /// the active tab is preserved, and re-pinned if it was pruned. Powers a live
    /// `tab list` and adopt-by-targetId so a fresh session can reach a stranded,
    /// still-filled tab without reloading it (issue #21).
    /// Detect targets that appeared since the `before` set (e.g. a click that
    /// opened a new tab via a `target=_blank` link or `window.open`), attach +
    /// track each in the background, and return the first newly-opened page.
    ///
    /// Lighter than [`resync_targets`] — one `getTargets` and work only on the
    /// new targets, no whole-tab url/title refresh — so it's cheap enough to run
    /// after every click. The new tab is added in the background (never steals
    /// the active tab, per #7/#8.1); the caller surfaces it so the agent knows a
    /// tab opened instead of seeing the old page (issue #24-A).
    pub async fn adopt_newly_opened(
        &mut self,
        before: &HashSet<String>,
        relay_before: Option<&RelayTabBaseline>,
        follow: bool,
    ) -> NewTabCheck {
        // STRICT MULTI-AGENT ISOLATION: on the relay this session's `before` set is
        // only its OWN tabs, so EVERY foreign tab (the user's, other agents') looks
        // "new" relative to it and would be adopted by a plain diff — exactly the
        // leak where a concurrent agent's tabs (github/Lark/iphone-use) showed up
        // in this session mid-flow. So on the relay a new tab is adopted only when
        // it can be attributed to this session: through the relay's group-scoped
        // getTargets (#40), or through Chrome's own tab metadata (#456, below).
        // A direct CDP connection to someone else's browser adopts nothing.
        let on_relay = self.browser_process.is_none() && self.agent_group().is_some();
        if self.browser_process.is_none() && !on_relay {
            return NewTabCheck::default();
        }
        // A click in a user tab taken with `tab adopt` opens the USER's tab.
        // Chrome's metadata cannot tell: for a click in a background tab it
        // names the window's front tab (possibly ours) as opener and puts the
        // pop-up in that tab's group. So on the relay only a click in a tab
        // this session created can yield a tab the session adopts.
        if on_relay && !clicked_tab_is_created(self.active_target_id().ok(), &self.created_targets)
        {
            // Not adopted, as above — but not silent either: `click --follow`
            // on such a tab used to come back as a plain success while the
            // link's tab sat open in the user's window, and the agent went on
            // reading the old page.
            return match relay_before {
                Some(baseline) => self.report_foreign_popup(baseline, follow).await,
                None => NewTabCheck::default(),
            };
        }
        let mut check = NewTabCheck::default();
        // The target-list diff upgrades every new target to created, so it is
        // only for a browser this daemon launched (every tab in it is ours).
        // Over the relay a target that merely appeared after the click (the
        // group-scoped list included) proves nothing about whose it is; the
        // relay path below adopts only a pop-up the extension confirmed.
        if adopts_new_targets_by_diff(self.browser_process.is_some()) {
            check.opened = self.adopt_new_targets(before).await;
        }
        // The extension announces a pop-up only when Chrome names one of our tabs
        // as its opener, and Chrome names the window's FRONT tab instead when the
        // click landed in a background tab — which is where the relay's tabs
        // live. So a pop-up from our tab reached neither getTargets nor the
        // event stream (#456). Find it in chrome.tabs instead.
        if check.opened.is_none() && on_relay {
            if let Some(baseline) = relay_before {
                check = self.adopt_relay_popup(baseline).await;
            }
        }
        check
    }

    /// A tab a click opened from a tab this session drives but does not own
    /// (taken with `tab adopt`, or `--tab <handle> --force`): the clicked tab
    /// as its opener, or in its group. Reported, never attached — the pop-up
    /// of the user's tab is the user's — with the command that takes it.
    ///
    /// One look by default, as every click pays for it; with `--follow`, which
    /// asked for the new tab, it keeps looking for up to
    /// [`FOREIGN_POPUP_FIND_BUDGET`].
    async fn report_foreign_popup(&self, baseline: &RelayTabBaseline, follow: bool) -> NewTabCheck {
        let Some(clicked) = self.active_session_id().ok().and_then(relay_chrome_tab_id) else {
            return NewTabCheck::default();
        };
        let ours = HashSet::from([clicked]);
        let deadline = tokio::time::Instant::now() + FOREIGN_POPUP_FIND_BUDGET;
        loop {
            let tabs = match tokio::time::timeout_at(
                deadline,
                self.chrome_call("tabs", "query", json!([{}])),
            )
            .await
            {
                Ok(Ok(v)) => v.as_array().cloned().unwrap_or_default(),
                _ => return NewTabCheck::default(),
            };
            if let Some(popup) = relay_popup_candidate(&tabs, &baseline.tab_ids, &ours) {
                let s = |k: &str| popup.get(k).and_then(Value::as_str).unwrap_or("");
                return NewTabCheck::unadopted(foreign_popup_note(
                    popup.get("id").and_then(Value::as_i64).unwrap_or(-1),
                    s("url"),
                    s("pendingUrl"),
                ));
            }
            if !follow || tokio::time::Instant::now() + Duration::from_millis(100) >= deadline {
                return NewTabCheck::default();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Over the relay, the Chrome tab ids that exist right before a click, so
    /// the click's tab check can tell a tab it opened from one that was already
    /// there (#456). `None` off the relay, or when the extension cannot answer
    /// `chrome.tabs.query` (before ab-connect 0.5.25) — the check then falls
    /// back to the relay's scoped target list alone.
    pub async fn relay_tab_baseline(&self) -> Option<RelayTabBaseline> {
        if self.browser_process.is_some() || self.agent_group().is_none() {
            return None;
        }
        let tabs = self.chrome_call("tabs", "query", json!([{}])).await.ok()?;
        let tab_ids = tabs
            .as_array()?
            .iter()
            .filter_map(|t| t.get("id").and_then(Value::as_i64))
            .collect();
        Some(RelayTabBaseline { tab_ids })
    }

    /// Chrome tab ids of the tabs this session drives over the relay, read
    /// from their `cb-tab-<tabId>` relay sessions.
    fn relay_own_chrome_tabs(&self) -> HashSet<i64> {
        relay_created_chrome_tabs(&self.pages, &self.created_targets)
    }

    /// Adopt the tab a click on one of this session's tabs opened, found in
    /// chrome.tabs (see [`relay_popup_candidate`] for what counts as ours).
    ///
    /// The tab is attached by its Chrome tab id (`ABExt.attachTabById`,
    /// ab-connect 0.5.30), never by URL: a URL lookup attaches whichever tab
    /// shows that URL first — possibly the user's — and announces it to every
    /// relay client before anything could be checked. An extension without
    /// that capability gets the pop-up reported, not attached.
    ///
    /// Bounded: finding the pop-up takes at most [`RELAY_POPUP_FIND_BUDGET`]
    /// and attaching it at most [`RELAY_POPUP_ATTACH_BUDGET`], each including
    /// the calls in flight. Running out while finding means nothing is known
    /// about a pop-up; running out while attaching means it may be attached
    /// but is not tracked. Both are reported as `unknown`.
    async fn adopt_relay_popup(&mut self, baseline: &RelayTabBaseline) -> NewTabCheck {
        let find_deadline = tokio::time::Instant::now() + RELAY_POPUP_FIND_BUDGET;
        let (tab_id, url, title) = loop {
            let read = tokio::time::timeout_at(
                find_deadline,
                self.chrome_call("tabs", "query", json!([{}])),
            )
            .await;
            let tabs = match read {
                Ok(Ok(v)) => v.as_array().cloned().unwrap_or_default(),
                // The extension cannot list tabs (older than 0.5.25): the
                // scoped target list was the only check, as before.
                Ok(Err(_)) => return NewTabCheck::default(),
                Err(_) => {
                    return NewTabCheck::unknown(format!(
                        "could not read Chrome's tabs within {} ms, so whether the click \
                         opened a tab is unknown. Run `tab list`.",
                        RELAY_POPUP_FIND_BUDGET.as_millis()
                    ))
                }
            };
            let ours = self.relay_own_chrome_tabs();
            let Some(popup) = relay_popup_candidate(&tabs, &baseline.tab_ids, &ours) else {
                return NewTabCheck::default();
            };
            let tab_id = popup.get("id").and_then(Value::as_i64).unwrap_or(-1);
            let url = popup
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let title = popup
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if relay_url_is_attachable(&url) {
                break (tab_id, url, title);
            }
            if tokio::time::Instant::now() + Duration::from_millis(100) >= find_deadline {
                let shown = if url.is_empty() { "about:blank" } else { &url };
                return NewTabCheck::unadopted(format!(
                    "the click opened a tab (Chrome tab {tab_id}, still on {shown}) and it was \
                     not adopted within {} ms. Run `tab adopt <url-substring>` once it has loaded.",
                    RELAY_POPUP_FIND_BUDGET.as_millis()
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let attach_deadline = tokio::time::Instant::now() + RELAY_POPUP_ATTACH_BUDGET;
        let capable = tokio::time::timeout_at(attach_deadline, self.relay_capabilities())
            .await
            .unwrap_or_default()
            .iter()
            .any(|c| c == ATTACH_TAB_BY_ID_CAPABILITY);
        if !capable {
            return NewTabCheck::unadopted(format!(
                "the click opened a tab (Chrome tab {tab_id}, {url}) but it was not adopted: \
                 this ab-connect cannot attach a tab by its id (needs 0.5.30), and attaching \
                 by URL could take another tab. Update the extension, or run `tab adopt <url>`."
            ));
        }
        let attached = tokio::time::timeout_at(
            attach_deadline,
            self.client.send_command_typed::<_, Value>(
                "ABExt.attachTabById",
                &json!({ "chromeTabId": tab_id }),
                None,
            ),
        )
        .await;
        let resp = match attached {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                return NewTabCheck::unadopted(format!(
                    "the click opened a tab (Chrome tab {tab_id}, {url}) but the extension \
                     did not attach it ({e})."
                ))
            }
            Err(_) => {
                return NewTabCheck::unknown(format!(
                    "the click opened a tab (Chrome tab {tab_id}, {url}); the extension did not \
                     answer within {} ms, so it may be attached but is not tracked. Run \
                     `tab list`, or `tab adopt <url>`.",
                    RELAY_POPUP_ATTACH_BUDGET.as_millis()
                ))
            }
        };
        let target_id = match relay_popup_attach_verdict(&resp, tab_id) {
            RelayPopupVerdict::Confirmed(target_id) => target_id,
            RelayPopupVerdict::NotAttached => {
                return NewTabCheck::unadopted(format!(
                    "the click opened a tab (Chrome tab {tab_id}, {url}) but the extension did \
                     not attach it (it answered {resp})."
                ))
            }
            // Attached, but the extension could not confirm the tab is the
            // agent's (e.g. a user tab shares its window, where Chrome's opener
            // and group metadata cannot be trusted). It keeps its unconfirmed
            // identity: not created, not followed, never closed by `close`.
            RelayPopupVerdict::Unconfirmed => {
                return NewTabCheck::unadopted(format!(
                    "a tab opened (Chrome tab {tab_id}, {url}) but the extension could not \
                     confirm it came from this session's tab, so it was not adopted, followed \
                     or closed with the session. If it is yours, run `tab adopt <url>`."
                ))
            }
        };
        if let Some(page) = self
            .pages
            .iter()
            .find(|p| p.target_id == target_id)
            .cloned()
        {
            self.remember_created_target(&target_id);
            return NewTabCheck {
                opened: Some(page),
                ..NewTabCheck::default()
            };
        }
        let attach = tokio::time::timeout_at(
            attach_deadline,
            self.client.send_command_typed::<_, AttachToTargetResult>(
                "Target.attachToTarget",
                &AttachToTargetParams {
                    target_id: target_id.clone(),
                    flatten: true,
                },
                None,
            ),
        )
        .await;
        let attach = match attach {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return NewTabCheck::unadopted(format!(
                    "the click opened a tab (Chrome tab {tab_id}, {url}); the extension attached \
                     it but the relay session failed ({e}). Run `tab adopt {target_id}`."
                ))
            }
            Err(_) => {
                return NewTabCheck::unknown(format!(
                    "the click opened a tab (Chrome tab {tab_id}, {url}); the extension attached \
                     it but the relay did not answer within {} ms. Run `tab adopt {target_id}`.",
                    RELAY_POPUP_ATTACH_BUDGET.as_millis()
                ))
            }
        };
        let page = PageInfo {
            tab_id: self.assign_tab_id(),
            label: None,
            target_id: target_id.clone(),
            session_id: attach.session_id.clone(),
            url,
            title: sanitize_title(&title),
            target_type: "page".to_string(),
        };
        // Opened by our own tab, so it is this session's: closed with it, and
        // closable with `tab close`.
        self.remember_created_target(&target_id);
        self.add_background_page(page.clone());
        // Domain setup is the caller's next step's business; bounded so the
        // click's budget holds even when the renderer is slow.
        let _ =
            tokio::time::timeout_at(attach_deadline, self.enable_domains(&attach.session_id)).await;
        NewTabCheck {
            opened: Some(page),
            ..NewTabCheck::default()
        }
    }

    /// The capabilities the connected extension advertised in its hello.
    async fn relay_capabilities(&self) -> Vec<String> {
        self.client
            .send_command_typed::<_, Value>("ABRelay.getCapabilities", &json!({}), None)
            .await
            .ok()
            .and_then(|v| {
                v.get("capabilities").and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(|c| c.as_str().map(str::to_string))
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// The target-list half of [`adopt_newly_opened`]: every target that is
    /// not in `before`, attached and tracked; the first one is returned.
    async fn adopt_new_targets(&mut self, before: &HashSet<String>) -> Option<PageInfo> {
        let result: GetTargetsResult = self
            .client
            .send_command_typed("Target.getTargets", &json!({}), None)
            .await
            .ok()?;
        let live: Vec<TargetInfo> = result
            .target_infos
            .into_iter()
            .filter(should_track_target)
            .collect();
        // A tab another session of the project opened meanwhile is not the
        // one this action opened (#687).
        let live = self.without_leased_elsewhere(self.live_relay_targets(live).await);
        let mut opened: Option<PageInfo> = None;
        for target in &live {
            if before.contains(&target.target_id) {
                continue;
            }
            // Not in `before` but already tracked: the session's event drain
            // picked up its `targetCreated` between the click and this check
            // (an observed click settles first, and the settle drains events).
            // It is still the tab this action opened, already attached.
            if let Some(page) = self
                .pages
                .iter()
                .find(|p| p.target_id == target.target_id)
                .cloned()
            {
                self.remember_created_target(&target.target_id);
                if opened.is_none() {
                    opened = Some(page);
                }
                continue;
            }
            let attach: AttachToTargetResult = match self
                .client
                .send_command_typed(
                    "Target.attachToTarget",
                    &AttachToTargetParams {
                        target_id: target.target_id.clone(),
                        flatten: true,
                    },
                    None,
                )
                .await
            {
                Ok(r) => r,
                Err(_) => continue,
            };
            let tab_id = self.assign_tab_id();
            let page = PageInfo {
                tab_id,
                label: None,
                target_id: target.target_id.clone(),
                session_id: attach.session_id.clone(),
                url: target.url.clone(),
                title: sanitize_title(&target.title),
                target_type: target.target_type.clone(),
            };
            // A tab that appeared right after THIS session's action (a click that
            // opened a popup/new tab) is ours — record it as owned so it's tracked,
            // protected from churn-pruning, and cleaned up on close, consistent with
            // strict multi-agent isolation (we only ever own tabs we created/opened).
            self.remember_created_target(&target.target_id);
            self.add_background_page(page.clone());
            let _ = self.enable_domains(&attach.session_id).await;
            if opened.is_none() {
                opened = Some(page);
            }
        }
        opened
    }

    /// The extension follows Chrome's onReplaced chain and aliases the old
    /// session to the replacement. Only transfer a ref when both the actual
    /// tab id and target match a live, scoped page. Never guess by URL.
    async fn reconcile_relay_aliases(&mut self, live: &HashSet<String>) -> Result<(), String> {
        let missing: Vec<_> = self
            .pages
            .iter()
            .filter(|p| {
                !live.contains(&p.target_id)
                    && relay_chrome_tab_id(&p.session_id).is_some()
                    && !self.forced_targets.contains_key(&p.target_id)
                    && (self.created_targets.contains(&p.target_id)
                        || self.adopted_targets.contains(&p.target_id))
            })
            .map(|p| (p.tab_id, p.target_id.clone(), p.session_id.clone()))
            .collect();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        for (tab_id, old, old_session) in missing {
            let read = self.inspect_page(tab_id, true);
            let info = match tokio::time::timeout_at(deadline, read).await {
                Ok(Ok(info)) => info,
                Ok(Err(_)) => continue,
                Err(_) => break,
            };
            let (Some(next), Some(chrome_id)) =
                (info["targetId"].as_str(), info["chromeTabId"].as_i64())
            else {
                continue;
            };
            if info["sessionId"] != old_session
                || chrome_id <= 0
                || self.forced_targets.contains_key(next)
                || is_disowned(next)
            {
                continue;
            }
            if !live.contains(next) {
                if info["replacedTargetId"].as_str() == Some(old.as_str())
                    && !next.is_empty()
                    && next != old
                    && relay_chrome_tab_id(&old_session) != Some(chrome_id)
                    && !self.pages.iter().any(|p| p.target_id == next)
                {
                    self.listing_aliases
                        .insert(old, (next.to_owned(), info["discarded"] == true));
                }
                continue;
            }
            let Some(from) = self.pages.iter().position(|p| p.target_id == old) else {
                continue;
            };
            let Some(to) = self.pages.iter().position(|p| {
                p.target_id == next && relay_chrome_tab_id(&p.session_id) == Some(chrome_id)
            }) else {
                continue;
            };
            if !self.adopted_targets.contains(next) && !self.created_targets.contains(next) {
                continue;
            }
            // Keep the old index, ref, label and pin. Only the Chrome-side
            // identity and metadata change. Do not promote an adopted tab.
            let mut replacement = self.pages[to].clone();
            replacement.tab_id = tab_id;
            replacement.label = self.pages[from].label.clone();
            let was_active = self.active_page_index == from || self.active_page_index == to;
            self.pages[from] = replacement;
            self.pages.remove(to);
            if was_active {
                self.active_page_index = if to < from { from - 1 } else { from };
            } else {
                self.update_active_page_after_removal(to);
            }
            if self.active_target_id.as_deref() == Some(&old) {
                self.active_target_id = Some(next.to_owned());
            }
            self.relay_target_misses.remove(&old);
            self.dropped_chrome_tabs.remove(&old);
            self.adopted_targets.remove(&old);
            if self.named_adoptions.remove(&old) {
                self.named_adoptions.insert(next.to_owned());
            }
            if self.created_targets.remove(&old) {
                self.adopted_targets.remove(next);
                self.created_targets.insert(next.to_owned());
                self.persist_created_targets()?;
            }
        }
        Ok(())
    }

    pub async fn resync_targets(&mut self) -> Result<(), String> {
        self.listing_aliases.clear();
        self.client
            .send_command_typed::<_, Value>(
                "Target.setDiscoverTargets",
                &SetDiscoverTargetsParams { discover: true },
                None,
            )
            .await?;
        let result: GetTargetsResult = self
            .client
            .send_command_typed("Target.getTargets", &json!({}), None)
            .await?;
        let live: Vec<TargetInfo> = result
            .target_infos
            .into_iter()
            .filter(should_track_target)
            .collect();
        // Not another session's tabs: the relay lists the whole group (#687).
        let live = self.without_leased_elsewhere(self.live_relay_targets(live).await);
        let mut live_ids: HashSet<String> = live.iter().map(|t| t.target_id.clone()).collect();
        // Tabs this listing attaches for the first time that the session did
        // not create: a pop-up its own tab opened after a click returned is
        // among them.
        let unowned_before = self.new_tabs_not_created(&live);
        let on_relay = self.agent_group().is_some();
        if on_relay && self.relay_scoped {
            let target_ids: Vec<String> =
                live.iter().map(|target| target.target_id.clone()).collect();
            register_scoped_target_ownership(
                &target_ids,
                &self.created_targets,
                &mut self.adopted_targets,
                &self.foreign_at_connect,
            );
        }
        // When the relay scopes getTargets to our group (#40), `live` is already
        // only our own tabs, so adopting unknown ones is safe (a freshly-opened
        // pop-up). Without scoping, keep strict isolation: never adopt a tab we
        // didn't create — it belongs to the user or another agent.
        let strict_isolation = on_relay && !self.relay_scoped;

        for target in &live {
            if self.update_page_target_info(target) {
                continue;
            }
            if strict_isolation || is_disowned(&target.target_id) {
                continue;
            }
            let attach_result: AttachToTargetResult = match self
                .client
                .send_command_typed(
                    "Target.attachToTarget",
                    &AttachToTargetParams {
                        target_id: target.target_id.clone(),
                        flatten: true,
                    },
                    None,
                )
                .await
            {
                Ok(r) => r,
                // The tab may have closed between getTargets and attach, or be a
                // restricted page — skip it rather than failing the whole resync.
                Err(_) => continue,
            };
            let tab_id = self.assign_tab_id();
            self.add_background_page(PageInfo {
                tab_id,
                label: None,
                target_id: target.target_id.clone(),
                session_id: attach_result.session_id.clone(),
                url: target.url.clone(),
                title: sanitize_title(&target.title),
                target_type: target.target_type.clone(),
            });
            if self.browser_process.is_some() || self.owned_targets().contains(&target.target_id) {
                let _ = self.enable_domains(&attach_result.session_id).await;
            }
        }
        self.claim_opened_by_own_tabs(&unowned_before).await;

        if on_relay && self.relay_scoped {
            self.reconcile_relay_aliases(&live_ids).await?;
            live_ids.extend(self.listing_aliases.keys().cloned());
        }

        // Prune tabs that are gone. On a LAUNCHED browser a missing target really
        // is closed, so prune immediately. On the RELAY a single `getTargets`
        // snapshot routinely omits live tabs (multi-agent churn, a brief
        // cross-process-nav gap) — dropping the tab we're driving on one bad
        // snapshot is the failure we're fixing — so prune only after the tab has
        // been absent for several CONSECUTIVE snapshots (debounced). The pinned
        // active target is protected either way (issue #31).
        let gone = if on_relay {
            debounced_prune_ids(
                &self.pages,
                &live_ids,
                self.active_target_id.as_deref(),
                &mut self.relay_target_misses,
                std::time::Instant::now(),
            )
        } else {
            prunable_target_ids(&self.pages, &live_ids, self.active_target_id.as_deref())
        };
        for tid in &gone {
            self.relay_target_misses.remove(tid);
            self.remove_page_by_target_id(tid);
            self.adopted_targets.remove(tid);
        }

        // Refresh url/title from each live tab on direct CDP. The extension relay
        // keeps browser-level chrome.tabs metadata current in its synthesized
        // Target.getTargets response. Asking each relay page session for
        // Target.getTargetInfo would wait on a frozen renderer and turn a harmless
        // tab list/switch into an eight-second timeout (issue #157).
        if on_relay {
            return Ok(());
        }
        let sessions: Vec<(usize, String)> = self
            .pages
            .iter()
            .enumerate()
            .map(|(i, p)| (i, p.session_id.clone()))
            .collect();
        for (i, sid) in sessions {
            if sid.is_empty() {
                continue;
            }
            if let Ok(resp) = self
                .client
                .send_command("Target.getTargetInfo", None, Some(&sid))
                .await
            {
                if let Some(ti) = resp.get("targetInfo") {
                    if let Some(page) = self.pages.get_mut(i) {
                        if let Some(u) = ti.get("url").and_then(|v| v.as_str()) {
                            if !u.is_empty() {
                                page.url = u.to_string();
                            }
                        }
                        if let Some(t) = ti.get("title").and_then(|v| v.as_str()) {
                            page.title = sanitize_title(t);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Prefer an already-open copy of the page. A discarded tab can have both
    /// a URL and an attachment without a renderer (#916). Check Chrome's
    /// browser-side record before reusing it. If all copies are discarded,
    /// leave those tabs alone and navigate a fresh background tab.
    pub async fn relay_tab_for_open(
        &mut self,
        url: &str,
        reuse_tab: bool,
    ) -> Result<RelayOpenTab, String> {
        if reuse_tab {
            self.resync_targets().await.ok();
        }
        let want = crate::group_lifecycle::normalize_page_url(url);
        let broad = normalize_url_for_match(url);
        let rank = |candidate: &str| {
            if crate::group_lifecycle::normalize_page_url(candidate) == want {
                Some(0)
            } else if reuse_tab && !broad.is_empty() && normalize_url_for_match(candidate) == broad
            {
                Some(1)
            } else {
                None
            }
        };
        let active = self.active_target_id().ok();
        let owned = self.owned_targets();
        let mut candidates: Vec<_> = self
            .pages
            .iter()
            .filter(|p| owned.contains(&p.target_id))
            .filter_map(|p| Some((rank(&p.url)?, Some(p.target_id.as_str()) == active, p)))
            .collect();
        // Prefer another copy of the exact page, before a broader match or
        // an ordinary navigation in the active tab.
        candidates.sort_by_key(|&(rank, active, _)| (rank, active));
        let mut needs_fresh = false;
        for (_, is_active, page) in candidates {
            match self.tab_inspect_by_id(page.tab_id).await {
                Ok(tab) => {
                    if tab["active"] == true || tab["userSelected"] == true {
                        needs_fresh = true;
                        continue;
                    }
                    let current = tab["committedUrl"].as_str().or(tab["url"].as_str());
                    let matches_tab = tab["targetId"].as_str() == Some(page.target_id.as_str())
                        && tab["chromeTabId"]
                            .as_i64()
                            .is_some_and(|id| Some(id) == relay_chrome_tab_id(&page.session_id));
                    let changing_page = tab["pendingUrl"]
                        .as_str()
                        .is_some_and(|pending| !pending.is_empty() && rank(pending).is_none());
                    if matches_tab
                        && is_active
                        && self.created_targets.contains(&page.target_id)
                        && current == Some(url)
                        && tab["status"] == "complete"
                        && tab["discarded"] == false
                        && tab["active"] == false
                        && tab["userSelected"] == false
                        && tab["pendingUrl"] == ""
                        && !self.setup_pending
                        && (url.starts_with("https://") || url.starts_with("http://"))
                    {
                        return Ok(RelayOpenTab::Switch(page.tab_id));
                    }
                    if !matches_tab
                        || current.and_then(rank).is_none()
                        || changing_page
                        || tab["discarded"] == true
                        || tab["status"] == "unloaded"
                    {
                        needs_fresh = true;
                        continue;
                    }
                }
                Err(error) if inspect_tab_method_unsupported(&error) => {}
                Err(error) => {
                    let Some(tab_id) = relay_chrome_tab_id(&page.session_id) else {
                        return Err(error);
                    };
                    let missing = format!(
                        "CDP error (ABExt.inspectTab): inspectTab: Chrome tab {tab_id} no longer exists"
                    );
                    if error != missing {
                        return Err(error);
                    }
                    // inspectTab also gives this message when tabs.get failed. Only
                    // the versioned presence check distinguishes absence from denial.
                    let (presence, _) = read_tab_presence(
                        &self.client,
                        &page.target_id,
                        Some(tab_id),
                        tokio::time::Instant::now() + CLOSE_VERIFY_CALL_TIMEOUT,
                    )
                    .await;
                    match presence {
                        TabPresence::Absent => {
                            needs_fresh = true;
                            continue;
                        }
                        TabPresence::Present => {
                            return Err(format!("{error}; Chrome still lists the target"))
                        }
                        TabPresence::Unverified(reason) | TabPresence::Unsupported(reason) => {
                            return Err(format!("{error}; could not verify absence: {reason}"));
                        }
                    }
                }
            }
            return Ok(if is_active && !reuse_tab {
                RelayOpenTab::Navigate
            } else {
                RelayOpenTab::Switch(page.tab_id)
            });
        }
        Ok(if needs_fresh {
            RelayOpenTab::Fresh
        } else {
            RelayOpenTab::Navigate
        })
    }

    /// Direct CDP: switch to the tracked tab matching the same origin and
    /// path, ignoring volatile query strings and fragments (--reuse-tab).
    pub async fn reuse_tab_for_url(&mut self, url: &str) -> Result<Option<Value>, String> {
        self.resync_targets().await.ok();
        let want = normalize_url_for_match(url);
        let tab_id = self
            .pages
            .iter()
            .find(|p| !want.is_empty() && (p.url == url || normalize_url_for_match(&p.url) == want))
            .map(|p| p.tab_id);
        match tab_id {
            Some(id) => Ok(Some(self.tab_switch_by_id(id).await?)),
            None => Ok(None),
        }
    }

    /// Resolve a user-supplied `TabRef` (either `t<N>` or a label) to the
    /// stable numeric `tab_id`. Returns a teaching error for unknown tabs.
    pub fn resolve_tab_ref(&self, tab_ref: &TabRef) -> Result<u32, String> {
        resolve_tab_ref_in(&self.pages, &self.lost_tab_refs, tab_ref)
    }

    /// `tab select 0` (#781): a bare integer is a 0-based position in `tab
    /// list` order, mapped to that row's stable id. `None` when `input` is not
    /// a bare integer; positions shift as tabs open and close, so the caller
    /// tells the agent which stable id it picked.
    pub fn tab_id_at_position(&self, input: &str) -> Option<Result<u32, String>> {
        tab_id_at_position_in(&self.pages, input)
    }

    /// Returns true iff a tab already carries the given label, or a tab ref
    /// lost on a reconnect still holds it (#473).
    pub fn has_label(&self, label: &str) -> bool {
        label_in_use(&self.pages, &self.lost_tab_refs, label).is_some()
    }

    /// Give a page joining the session the id and label of a ref lost on a
    /// reconnect when it is that ref's Chrome tab coming back (#473), so the
    /// agent's `t2` / `docs` name it again instead of a new id.
    fn reclaim_lost_ref(&mut self, page: &mut PageInfo) {
        reclaim_lost_ref_in(&mut self.lost_tab_refs, page);
    }

    /// Chrome tab-group name for tabs this manager creates, or `None` when not
    /// driving the user's real Chrome via the `ab-connect` extension relay.
    ///
    /// Grouping only makes sense on the shared real browser (one Chrome, many
    /// agents): each session's tabs go into its own group. On a launched / direct
    /// CDP browser the endpoint is strict, so we must NOT send the custom param —
    /// hence `None` there. We detect the relay by matching our `ws_url` against
    /// the live relay URL the native-messaging host published.
    /// Whether this manager is driving the user's real Chrome through the
    /// `ab-connect` extension relay (vs. a browser we launched or a direct CDP
    /// endpoint). Detected by matching our `ws_url` against the live relay URL
    /// the native-messaging host published. Used to avoid relay-unsafe CDP that
    /// would disturb the user's window (e.g. Browser.setContentsSize, issue #47).
    fn via_relay(&self) -> bool {
        #[cfg(test)]
        if RELAY_FOR_TEST.with(|r| r.get()) {
            return true;
        }
        crate::connect::is_relay_url(&self.ws_url)
    }

    /// The label this session's tabs are grouped under in the user's Chrome.
    ///
    /// Read fresh each time rather than cached: `session name` can be run
    /// mid-task, and a tab opened after it should carry the new label. The
    /// title is presentation only — ownership is tracked by target id — so the
    /// session id remains the identity even when the label changes.
    fn agent_group(&self) -> Option<String> {
        if !self.via_relay() {
            return None;
        }
        let name = DAEMON_SESSION
            .get()
            .map(String::as_str)
            .unwrap_or("default");
        if name.is_empty() {
            None
        } else {
            Some(crate::session_title::display_name(name))
        }
    }

    /// Opt-in hint for the `ab-connect` extension to place this session's tabs
    /// in a dedicated agent window (same profile, separate window) instead of
    /// the window the user is working in. Off by default. Only
    /// meaningful on the relay path — the extension consumes it; `None` on
    /// launched/real-CDP so a strict endpoint never receives an unknown param.
    fn dedicated_window(&self) -> Option<bool> {
        if self.agent_group().is_some() && dedicated_window_enabled() {
            Some(true)
        } else {
            None
        }
    }

    /// `tabGroup` for the extension: `Some(false)` when this session asked for
    /// no tab group, else `None`, so nothing else ever sends it.
    fn tab_group_hint(&self) -> Option<bool> {
        (self.agent_group().is_some() && no_tab_group_enabled()).then_some(false)
    }

    /// Tell the relay which tab group this session owns so it can scope
    /// `Target.getTargets` to us (issue #40). Only meaningful on the relay; a
    /// no-op (returns false) on a launched/real-CDP connection. Sets and returns
    /// `relay_scoped`: when true, the daemon can trust getTargets to contain only
    /// our group and re-enable adopting new tabs (pop-ups, cross-session adopt).
    async fn announce_group(&mut self) -> bool {
        let Some(group) = self.agent_group() else {
            self.relay_scoped = false;
            return false;
        };
        let ok = self
            .client
            .send_command_typed::<_, Value>(
                "ABRelay.setGroup",
                &json!({ "group": group, "session": self.session_name() }),
                None,
            )
            .await
            .is_ok();
        self.relay_scoped = ok;
        if ok {
            self.move_legacy_group(&group).await;
        }
        ok
    }

    /// Take the agent's tabs out of this session's tab group (relay only), so
    /// the group goes away. Chrome keeps a group that is still open when its
    /// window closes or the browser quits as a saved tab group, and no
    /// extension API can delete one (#692). The tabs stay recorded: the
    /// project's next session takes them over and regroups them, or the sweep
    /// closes them. Best effort: the extension refuses a tab no agent created,
    /// which keeps the group.
    pub async fn ungroup_own_group(&self) {
        let Some(title) = self.agent_group() else {
            return;
        };
        let Ok(groups) = self
            .chrome_call("tabGroups", "query", json!([{ "title": title }]))
            .await
        else {
            return;
        };
        for id in groups
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| g.get("id").and_then(Value::as_i64))
        {
            let Ok(tabs) = self
                .chrome_call("tabs", "query", json!([{ "groupId": id }]))
                .await
            else {
                continue;
            };
            for tab in tabs
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.get("id").and_then(Value::as_i64))
            {
                let _ = self.chrome_call("tabs", "ungroup", json!([tab])).await;
            }
        }
    }

    /// Put this session's own ungrouped tabs back in its group (relay only):
    /// the tabs it took over from an ended session of the project, which
    /// ungrouped them on its way out. A tab in some other group stays there.
    /// For a session without a tab group the extension files them under its
    /// name instead; one from before that option gets the group, as it does for
    /// the tabs the session opens. Best effort.
    async fn regroup_own_tabs(&self) {
        let Some(title) = self.agent_group() else {
            return;
        };
        let hint = self.tab_group_hint();
        for page in &self.pages {
            if !self.created_targets.contains(&page.target_id) {
                continue;
            }
            if hint.is_some() {
                let params = json!({ "targetId": page.target_id, "agentGroup": title });
                let kept = self
                    .client
                    .send_command_typed::<_, Value>("ABExt.keepUngrouped", &params, None)
                    .await;
                if kept.is_ok() {
                    continue;
                }
            }
            let Ok(info) = self
                .client
                .send_command_typed::<_, Value>(
                    "ABExt.inspectTab",
                    &json!({ "targetId": page.target_id }),
                    None,
                )
                .await
            else {
                continue;
            };
            let Some(tab) = info.get("chromeTabId").and_then(Value::as_i64) else {
                continue;
            };
            let Ok(current) = self.chrome_call("tabs", "get", json!([tab])).await else {
                continue;
            };
            let (Some(window), Some(-1)) = (
                current.get("windowId").and_then(Value::as_i64),
                current.get("groupId").and_then(Value::as_i64),
            ) else {
                continue;
            };
            let existing = self
                .chrome_call(
                    "tabGroups",
                    "query",
                    json!([{ "windowId": window, "title": title }]),
                )
                .await
                .ok()
                .and_then(|groups| groups.as_array()?.first()?.get("id")?.as_i64());
            match existing {
                Some(group) => {
                    let _ = self
                        .chrome_call(
                            "tabs",
                            "group",
                            json!([{ "groupId": group, "tabIds": [tab] }]),
                        )
                        .await;
                }
                None => {
                    let created = self
                        .chrome_call(
                            "tabs",
                            "group",
                            json!([{ "tabIds": [tab], "createProperties": { "windowId": window } }]),
                        )
                        .await;
                    if let Some(group) = created.ok().and_then(|g| g.as_i64()) {
                        let _ = self
                            .chrome_call(
                                "tabGroups",
                                "update",
                                json!([group, { "title": title, "color": group_color(&title) }]),
                            )
                            .await;
                    }
                }
            }
            note_tab_group(hint, None);
        }
    }

    /// A session from a build that grouped tabs per session, joining its
    /// project's group: relabel its old group and re-tag its own tabs in the
    /// relay, which still files them under the old label, so they are found
    /// under the project's.
    async fn move_legacy_group(&mut self, group: &str) {
        let Some(old) = crate::group_lifecycle::take_legacy_label(&self.session_name()) else {
            return;
        };
        if old != group {
            let _ = self
                .client
                .send_command_typed::<_, Value>(
                    "ABExt.renameGroup",
                    &json!({ "from": old, "to": group }),
                    None,
                )
                .await;
        }
        // Attaching re-tags a target into this client's group.
        let mut own: Vec<String> = self.created_targets.iter().cloned().collect();
        own.sort();
        for target_id in own {
            let _ = self
                .client
                .send_command_typed::<_, Value>(
                    "Target.attachToTarget",
                    &AttachToTargetParams {
                        target_id,
                        flatten: true,
                    },
                    None,
                )
                .await;
        }
    }

    /// On the relay, close any OWNED tabs still sitting at about:blank except
    /// `keep` (the tab we just opened or navigated to a real page). The daemon
    /// creates an about:blank scratch tab on connect; once a real page exists
    /// that scratch is just clutter, and `navigate`/`tab new` could otherwise
    /// strand it (e.g. `eval` then `navigate <url>` left a stray about:blank).
    /// Re-pins `keep` afterwards since removing pages shifts indices.
    ///
    /// Relay-only: off the relay the initial about:blank is the browser's own
    /// first tab (not our scratch), so we must never close it.
    async fn close_leftover_blank_scratch(&mut self, keep: &str) {
        if self.agent_group().is_none() {
            return;
        }
        let blanks: Vec<String> = self
            .pages
            .iter()
            .filter(|p| {
                p.target_id != keep
                    && self.created_targets.contains(&p.target_id)
                    && !self.requested_page_targets.contains(&p.target_id)
                    && crate::group_lifecycle::is_blank_url(&p.url)
            })
            .map(|p| p.target_id.clone())
            .collect();
        if blanks.is_empty() {
            return;
        }
        for tid in blanks {
            let close_result = self
                .client
                .send_command_typed::<_, CloseTargetResult>(
                    "Target.closeTarget",
                    &CloseTargetParams {
                        target_id: tid.clone(),
                    },
                    None,
                )
                .await;
            if target_was_closed(&close_result) {
                if let Err(error) = self.forget_created_target(&tid) {
                    eprintln!("{error}");
                }
                self.remove_page_by_target_id(&tid);
            }
        }
        // Removing earlier pages shifts indices — re-pin the kept tab.
        if let Some(i) = self.pages.iter().position(|p| p.target_id == keep) {
            self.active_page_index = i;
            self.pin_active_target();
        }
    }

    /// Best-effort rollback for a tab that Chrome created but the daemon could
    /// not finish registering. The extension owns the underlying Chrome tab,
    /// so closing the stable target also clears its persisted ownership entry.
    async fn discard_created_target(&mut self, target_id: &str) {
        let close_result = self
            .client
            .send_command_typed::<_, CloseTargetResult>(
                "Target.closeTarget",
                &CloseTargetParams {
                    target_id: target_id.to_string(),
                },
                None,
            )
            .await;
        if target_was_closed(&close_result) {
            if let Err(error) = self.forget_created_target(target_id) {
                eprintln!("{error}");
            }
        }
    }

    pub async fn tab_new(
        &mut self,
        url: Option<&str>,
        label: Option<&str>,
    ) -> Result<Value, String> {
        self.tab_new_with_activation(url, label, false).await
    }

    /// Retain the created tab before initialization so a stalled renderer can
    /// be recovered in place. Foreground activation is explicitly requested.
    pub async fn tab_new_with_activation(
        &mut self,
        url: Option<&str>,
        label: Option<&str>,
        activate: bool,
    ) -> Result<Value, String> {
        if let Some(label) = label {
            if !is_valid_label(label) {
                return Err(format!(
                    "Invalid tab label `{}`; labels must start with a letter and contain only \
                     letters, digits, `-`, and `_`",
                    label
                ));
            }
            if let Some(err) = label_in_use(&self.pages, &self.lost_tab_refs, label) {
                return Err(err);
            }
        }

        let target_url = url.unwrap_or("about:blank");
        // As in `navigate_from`: over the relay no tab can be driven there,
        // and the extension refuses its own pages.
        if self.agent_group().is_some() && is_internal_chrome_target(target_url) {
            return Err(format!(
                "refusing to open a privileged Chrome page ({target_url}) in an agent tab. The \
                 extension relay cannot attach to chrome:// / chrome-extension:// / devtools:// \
                 pages. Open it by hand if you need it."
            ));
        }
        let opens_window = self
            .require_open_profile_window_by(
                tokio::time::Instant::now() + first_tab::WINDOW_CHECK_TIMEOUT,
            )
            .await?;

        let agent_group = self.agent_group();
        let tab_group = self.tab_group_hint();
        let dedicated_window = if opens_window {
            Some(true)
        } else {
            self.dedicated_window()
        };
        let created: Result<CreateTargetResult, String> = self
            .client
            .send_command_typed(
                "Target.createTarget",
                &CreateTargetParams {
                    auto_cleanup_ms: crate::group_lifecycle::cleanup_hint(self.via_relay()),
                    url: target_url.to_string(),
                    agent_group,
                    background: Some(true),
                    dedicated_window,
                    tab_group,
                },
                None,
            )
            .await;
        if opens_window {
            match &created {
                Ok(_) => first_tab::note_recovery(
                    Some(true),
                    "opened a background window in this profile",
                ),
                // A lost answer may still have opened the window.
                Err(error) => {
                    first_tab::note_recovery(first_tab::window_opened_after(error), error)
                }
            }
        }
        let result = created?;
        note_tab_group(tab_group, result.tab_group);
        // We created this tab — own it so close() can clean it up.
        self.remember_created_target(&result.target_id);
        if !crate::group_lifecycle::is_blank_url(target_url) {
            self.requested_page_targets.insert(result.target_id.clone());
        }

        let attach: AttachToTargetResult = self
            .client
            .send_command_typed(
                "Target.attachToTarget",
                &AttachToTargetParams {
                    target_id: result.target_id.clone(),
                    flatten: true,
                },
                None,
            )
            .await?;

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let index = self.pages.len();
        let label = label.map(|s| s.to_string());
        self.pages.push(PageInfo {
            tab_id,
            label: label.clone(),
            target_id: result.target_id.clone(),
            session_id: attach.session_id.clone(),
            url: target_url.to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
        self.active_page_index = index;
        self.pin_active_target();

        let initialize = async {
            if activate {
                // No result to carry a warning here; activate without the check.
                let target_id = self.active_target_id()?.to_string();
                self.emulate_focus_on_other_tabs(&target_id).await;
                self.client
                    .send_command(
                        "Target.activateTarget",
                        Some(json!({ "targetId": target_id })),
                        None,
                    )
                    .await?;
            }
            self.enable_new_tab_domains(
                &result.target_id,
                &attach.session_id,
                target_url,
                activate,
                tokio::time::Instant::now() + first_tab::FIRST_TAB_TOTAL_BUDGET
                    - first_tab::FIRST_TAB_CLEANUP_RESERVE,
            )
            .await
        };
        if let Err(error) = initialize.await {
            return Err(format!(
                "tab_initialization_incomplete: created tab {} ({}) is retained but initialization failed: {}. Recover this same tab with `tab select {} --activate`; do not repeat `tab new`.",
                format_tab_id(tab_id), result.target_id, error, result.target_id
            ));
        }

        // Once this real tab exists, close the daemon's leftover about:blank
        // scratch so the session's tab group isn't left showing a stray blank
        // page beside the work tab (every group otherwise carried one).
        if target_url != "about:blank" {
            // Subscribe before probing so an event between the read and wait
            // cannot be lost. A bounded fallback covers a relay missing events.
            let mut ready_events = self.client.subscribe();
            let ready_check = async {
                let mut fallback = Duration::from_millis(100);
                loop {
                    // The tab's first document is the initial about:blank,
                    // already "complete": wait for the requested page.
                    if let Ok(val) = self
                        .evaluate_simple("document.readyState + ' ' + location.href")
                        .await
                    {
                        if val
                            .as_str()
                            .is_some_and(|probe| new_tab_document_ready(probe, target_url))
                        {
                            break;
                        }
                    }
                    let signal = async {
                        loop {
                            match ready_events.recv().await {
                                Ok(event)
                                    if event.session_id.as_deref()
                                        == Some(attach.session_id.as_str())
                                        && matches!(
                                            event.method.as_str(),
                                            "Page.domContentEventFired" | "Page.loadEventFired"
                                        ) =>
                                {
                                    break
                                }
                                Err(broadcast::error::RecvError::Closed) => break,
                                _ => {}
                            }
                        }
                    };
                    tokio::select! {
                        _ = signal => {},
                        _ = tokio::time::sleep(fallback) => {},
                    }
                    fallback = (fallback * 2).min(Duration::from_secs(1));
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(5), ready_check).await;

            let current_url = self
                .get_url()
                .await
                .unwrap_or_else(|_| target_url.to_string());
            let current_title = self.get_title().await.unwrap_or_default();
            if let Some(page) = self.pages.get_mut(index) {
                page.url = current_url.clone();
                page.title = sanitize_title(&current_title);
            }

            if let Some(new_tid) = self.pages.get(index).map(|p| p.target_id.clone()) {
                self.close_leftover_blank_scratch(&new_tid).await;
            }

            // The tab exists and is kept, but the page asked for did not load.
            if let Some(error) = self.failed_load_error(target_url, &current_url).await {
                return Err(format!(
                    "{error} The new tab is {} ({}).",
                    format_tab_id(tab_id),
                    result.target_id
                ));
            }
        }

        // By target, not `index`: closing the leftover scratch above removes
        // an earlier page and shifts `pages`.
        let page = self.pages.iter().find(|p| p.target_id == result.target_id);
        let page_url = page
            .map(|p| p.url.clone())
            .unwrap_or_else(|| target_url.to_string());
        let page_title = page.map(|p| p.title.clone()).unwrap_or_default();
        let mut resp = json!({
            "tabId": format_tab_id(tab_id),
            "targetId": result.target_id,
            "label": label,
            "url": page_url,
            "total": self.pages.len(),
        });
        if !page_title.is_empty() {
            resp["title"] = json!(page_title);
        }
        if let Some(warning) = new_tab_still_blank_warning(target_url, &page_url) {
            resp["warning"] = json!(warning);
        }
        Ok(resp)
    }

    /// Duplicate a tab with Chrome's native duplicate primitive exposed by the
    /// `ab-connect` extension. URL-based recreation is deliberately unsupported:
    /// it does not preserve Chrome's duplicate-tab semantics.
    pub async fn tab_duplicate(
        &mut self,
        source_ref: Option<&str>,
        label: Option<&str>,
    ) -> Result<Value, String> {
        if !self.via_relay() || !self.relay_scoped {
            return Err(
                "Native tab duplication requires extension-connected real Chrome; it is not \
                 available for launched Chrome, raw CDP, Lightpanda, or providers without the \
                 ab-connect duplicate capability"
                    .to_string(),
            );
        }
        // The relay endpoint can become discoverable just before the extension's
        // asynchronous hello reaches it. Retry briefly so a command issued at
        // startup does not misclassify a capable extension as unsupported.
        let mut supports_duplicate = false;
        for attempt in 0..10 {
            let capabilities: Value = self
                .client
                .send_command_typed("ABRelay.getCapabilities", &json!({}), None)
                .await
                .map_err(|_| {
                    "Native tab duplication is unavailable because the connected relay does not \
                     advertise extension capabilities"
                        .to_string()
                })?;
            supports_duplicate = capabilities
                .get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|items| items.iter().any(|item| item == "nativeTabDuplicate"));
            if supports_duplicate || attempt == 9 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !supports_duplicate {
            return Err(
                "Native tab duplication is unavailable in the connected extension; update the \
                 chrome-use extension to a build that advertises `nativeTabDuplicate`"
                    .to_string(),
            );
        }
        self.resync_targets().await.ok();
        if let Some(label) = label {
            if !is_valid_label(label) {
                return Err(format!(
                    "Invalid tab label `{}`; labels must start with a letter and contain only \
                     letters, digits, `-`, and `_`",
                    label
                ));
            }
            if let Some(err) = label_in_use(&self.pages, &self.lost_tab_refs, label) {
                return Err(err);
            }
        }

        let source_index = match source_ref {
            Some(value) => match self.pages.iter().position(|p| p.target_id == value) {
                Some(index) => index,
                None => {
                    let tab_ref = TabRef::parse(value)?;
                    let tab_id = self.resolve_tab_ref(&tab_ref)?;
                    self.pages
                        .iter()
                        .position(|p| p.tab_id == tab_id)
                        .ok_or_else(|| format!("Tab ID {} not found", tab_id))?
                }
            },
            None => self.resolved_active_index(),
        };
        let source = self
            .pages
            .get(source_index)
            .cloned()
            .ok_or_else(|| "No active tab to duplicate".to_string())?;
        let agent_group = self.agent_group().ok_or_else(|| {
            "Native tab duplication requires an extension session group".to_string()
        })?;

        let tab_group = self.tab_group_hint();
        let mut params = json!({
            "sourceTargetId": source.target_id,
            "agentGroup": agent_group,
        });
        if let Some(grouped) = tab_group {
            params["tabGroup"] = json!(grouped);
        }

        let duplicate: CreateTargetResult = self
            .client
            .send_command_typed("ABExt.duplicateTab", &params, None)
            .await?;
        note_tab_group(tab_group, duplicate.tab_group);
        self.remember_created_target(&duplicate.target_id);

        let attach: AttachToTargetResult = match self
            .client
            .send_command_typed(
                "Target.attachToTarget",
                &AttachToTargetParams {
                    target_id: duplicate.target_id.clone(),
                    flatten: true,
                },
                None,
            )
            .await
        {
            Ok(attach) => attach,
            Err(error) => {
                self.discard_created_target(&duplicate.target_id).await;
                return Err(format!(
                    "Native duplicate was created but debugger attachment failed: {}",
                    error
                ));
            }
        };

        if let Err(error) = self.enable_domains(&attach.session_id).await {
            self.discard_created_target(&duplicate.target_id).await;
            return Err(format!(
                "Native duplicate was created but debugger setup failed: {}",
                error
            ));
        }

        let source_target_id = source.target_id.clone();
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let label = label.map(ToString::to_string);
        let index = self.pages.len();
        self.pages.push(PageInfo {
            tab_id,
            label: label.clone(),
            target_id: duplicate.target_id.clone(),
            session_id: attach.session_id,
            url: source.url,
            title: source.title,
            target_type: source.target_type,
        });
        self.active_page_index = index;
        self.pin_active_target();

        Ok(json!({
            "sourceTabId": format_tab_id(source.tab_id),
            "sourceTargetId": source_target_id,
            "tabId": format_tab_id(tab_id),
            "targetId": duplicate.target_id,
            "label": label,
            "duplicated": true,
            "native": true,
            "total": self.pages.len(),
        }))
    }

    pub async fn tab_switch(&mut self, index: usize) -> Result<Value, String> {
        if index >= self.pages.len() {
            return Err(format!(
                "Tab index {} out of range (0-{})",
                index,
                self.pages.len().saturating_sub(1)
            ));
        }

        self.active_page_index = index;
        self.pin_active_target();
        // Fail injection for the follow-failure E2E tests: fail exactly here,
        // after the pin moved and before the new tab is set up.
        #[cfg(feature = "e2e-tests")]
        if FAIL_NEXT_TAB_SWITCH_AFTER_PIN.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err("injected tab switch failure".to_string());
        }
        let on_relay = self.agent_group().is_some();
        if on_relay {
            // Refresh the stable session binding without requiring any response
            // from the page renderer. This keeps a listed but frozen tab selected
            // for the next screenshot/console/diagnostic command (issue #157).
            self.reattach_active_session().await?;
        } else {
            let session_id = self.pages[index].session_id.clone();
            self.enable_domains(&session_id).await?;
        }

        // Relay resync may prune an unrelated earlier tab while reattaching,
        // shifting vector positions. Resolve the selected tab again through its
        // pinned target id instead of reusing the now-stale caller index.
        self.active_page_index = self.resolved_active_index();
        let index = self.active_page_index;

        // Silent: switching the agent's *internal* active page must not yank the
        // user's foreground tab. The page is driven in the background (focus is
        // emulated in enable_domains); the explicit `bringToFront` command is the
        // only way a tab is deliberately surfaced.

        let (url, title) = if on_relay {
            let page = &self.pages[index];
            (page.url.clone(), page.title.clone())
        } else {
            (
                self.get_url().await.unwrap_or_default(),
                self.get_title().await.unwrap_or_default(),
            )
        };

        if let Some(page) = self.pages.get_mut(index) {
            page.url = url.clone();
            page.title = sanitize_title(&title);
        }

        let page = &self.pages[index];
        Ok(json!({
            "tabId": format_tab_id(page.tab_id),
            "label": page.label,
            "url": url,
            "title": title,
        }))
    }

    /// Whether closing this tab ends the session: it is the session's only
    /// tab, and the session may close it (it created it). `tab close` then
    /// runs the session close path (`close`), which closes it with every other
    /// tab the session created and verifies they are gone, instead of
    /// refusing and costing the agent another round. Errors are the same
    /// refusals `tab close` gives (out of range, not this session's tab).
    pub fn tab_close_ends_session(&self, tab_id: Option<u32>) -> Result<bool, String> {
        let target_index = self.tab_close_index(tab_id)?;
        self.check_tab_close_allowed(&self.pages[target_index])?;
        Ok(self.pages.len() <= 1)
    }

    /// The page `tab close` acts on: the one `tab_id` names, or else the
    /// session's active tab, resolved strictly. A pin to a tab that is gone
    /// refuses (`BOUND_TAB_GONE`) instead of falling back to whatever page
    /// `active_page_index` points at, which could be another tab entirely.
    fn tab_close_index(&self, tab_id: Option<u32>) -> Result<usize, String> {
        match tab_id {
            Some(id) => self
                .pages
                .iter()
                .position(|p| p.tab_id == id)
                .ok_or_else(|| {
                    format!(
                        "Tab {} not found; run `chrome-use tab list` for the session's tabs",
                        format_tab_id(id)
                    )
                }),
            None => {
                let index = strict_session_index(
                    &self.pages,
                    self.active_target_id.as_deref(),
                    self.active_page_index,
                    self.browser_process.is_none(),
                    &self.owned_targets(),
                )?;
                if index >= self.pages.len() {
                    return Err(
                        "No active tab to close; run `chrome-use tab list` and name one"
                            .to_string(),
                    );
                }
                Ok(index)
            }
        }
    }

    /// `t<N>` and label of the tab `tab close` would act on (see
    /// [`Self::tab_close_index`]).
    pub fn tab_ref_and_label(&self, tab_id: Option<u32>) -> Option<(String, Option<String>)> {
        let page = &self.pages[self.tab_close_index(tab_id).ok()?];
        Some((format_tab_id(page.tab_id), page.label.clone()))
    }

    /// The ownership check for `tab close`, with the refusal naming the next
    /// step.
    fn check_tab_close_allowed(&self, target: &PageInfo) -> Result<(), String> {
        if tab_close_is_allowed(
            self.browser_process.is_none(),
            &target.target_id,
            &self.created_targets,
        ) {
            return Ok(());
        }
        Err(refuse_unowned_tab_close_message(
            target.tab_id,
            self.adopted_targets.contains(&target.target_id),
            &self.owner_from_records(&target.target_id),
        ))
    }

    /// Close one tab of several. Like `close`, the tab is read back before it
    /// is reported closed; a tab still open, or one that cannot be confirmed
    /// gone, stays in the tab list and keeps its close right, and the error
    /// names it and the next step.
    pub async fn tab_close(&mut self, tab_id: Option<u32>) -> Result<Value, String> {
        let target_index = self.tab_close_index(tab_id)?;
        self.check_tab_close_allowed(&self.pages[target_index])?;

        if self.pages.len() <= 1 {
            // `tab close` routes this case to the session close path
            // (`tab_close_ends_session`); only a direct caller lands here.
            return Err(LAST_TAB_CLOSE_REFUSED.to_string());
        }

        // A tab Chrome replaced is closed where it is now (the follow keeps
        // its ref but can move its index).
        let started = tokio::time::Instant::now();
        let followed_target = self.pages[target_index].target_id.clone();
        let unsure = self
            .follow_replaced_targets(
                &HashSet::from([followed_target]),
                started + FOLLOW_REPLACED_BUDGET,
            )
            .await;
        let target_index = self.tab_close_index(tab_id)?;
        // The follow's resync can prune the session's other tabs (one the
        // relay stopped listing), which leaves this one the last.
        if self.pages.len() <= 1 {
            return Err(LAST_TAB_CLOSE_REFUSED.to_string());
        }
        let page = &self.pages[target_index];
        let closed_tab_id = page.tab_id;
        let closed_ref = format_tab_id(closed_tab_id);
        let closed_label = page.label.clone();
        let target_id = page.target_id.clone();
        let budget = CLOSE_TOTAL_BUDGET.saturating_sub(started.elapsed());
        let (mut verdicts, already_gone) = self
            .close_and_verify(&HashSet::from([target_id.clone()]), budget)
            .await;
        if !already_gone.contains(&target_id) {
            self.close_sent.insert(target_id.clone());
        }
        keep_unfollowed_unverified(&mut verdicts, &unsure);
        let kept = |what: String| {
            format!(
                "tab {closed_ref} was not closed: {what} (targetId {target_id}). It is still one \
                 of this session's tabs and keeps its close right. Run `chrome-use tab list` to \
                 check it, then retry `chrome-use tab close {closed_ref}`, or `chrome-use close` \
                 to end the session and close it with the rest"
            )
        };
        match verdicts.get(&target_id) {
            Some(TabPresence::Absent) => {}
            Some(TabPresence::Present) => {
                return Err(kept("Chrome still reports it open".to_string()));
            }
            Some(TabPresence::Unsupported(reason)) => {
                return Err(kept(format!(
                    "it could not be confirmed gone ({reason}); update the ab-connect extension \
                     to {TAB_PRESENCE_MIN_EXTENSION_VERSION} or newer"
                )));
            }
            Some(TabPresence::Unverified(reason)) => {
                return Err(kept(format!("it could not be confirmed gone ({reason})")));
            }
            None => return Err(kept("it was not read back".to_string())),
        }
        self.pages.remove(target_index);
        self.update_active_page_after_removal(target_index);
        // Closing the pinned tab moves the pin to the page that is now active.
        // Left on the closed tab, the pin is a tombstone: strict routing
        // refuses every later command until a manual `tab select`. A pin on
        // another tab stays where it is.
        if self.active_target_id.as_deref() == Some(target_id.as_str()) {
            self.pin_active_target();
        }
        self.dropped_chrome_tabs.remove(&target_id);
        self.forget_created_target(&target_id)?;

        let session_id = self.pages[self.active_page_index].session_id.clone();
        self.enable_domains(&session_id).await?;

        Ok(json!({
            "tabId": closed_ref,
            "label": closed_label,
            "closed": true,
            "verifiedAbsent": true,
            "verifiedBy": self.verification_source(),
        }))
    }

    // -----------------------------------------------------------------------
    // Emulation
    // -----------------------------------------------------------------------

    pub async fn set_viewport(
        &self,
        width: i32,
        height: i32,
        device_scale_factor: f64,
        mobile: bool,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setDeviceMetricsOverride",
                Some(json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": device_scale_factor,
                    "mobile": mobile,
                })),
                Some(session_id),
            )
            .await?;

        // Screencast captures the actual content area, not the emulated CSS
        // viewport, so resize the content area to match — but ONLY for a browser
        // we launched. Over the ab-connect relay the "window" is the user's real
        // Chrome window, and Browser.setContentsSize would physically resize it
        // (issue #47) — the exact thing the CDP device-metrics override exists to
        // avoid. The Emulation override above already gives the tab the requested
        // CSS viewport without touching the OS window, so skip the resize there.
        if !self.via_relay() {
            if let Ok(target_id) = self.active_target_id() {
                if let Ok(window_info) = self
                    .client
                    .send_command(
                        "Browser.getWindowForTarget",
                        Some(json!({ "targetId": target_id })),
                        None,
                    )
                    .await
                {
                    if let Some(window_id) = window_info.get("windowId").and_then(|v| v.as_i64()) {
                        if let Err(e) = self
                            .client
                            .send_command(
                                "Browser.setContentsSize",
                                Some(json!({
                                    "windowId": window_id,
                                    "width": width,
                                    "height": height,
                                })),
                                None,
                            )
                            .await
                        {
                            eprintln!("Browser.setContentsSize failed (experimental CDP): {e}");
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Clear the CDP device-metrics override (`viewport reset`), restoring the
    /// tab's real layout viewport. Never touches the OS window, so it is safe on
    /// the relay (we never physically resized the user's window — see
    /// `set_viewport`).
    pub async fn clear_viewport(&self) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.clearDeviceMetricsOverride",
                Some(json!({})),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn set_user_agent(&self, user_agent: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        super::stealth::set_user_agent_override(&self.client, session_id, user_agent).await?;
        Ok(())
    }

    pub async fn set_emulated_media(
        &self,
        media: Option<&str>,
        features: Option<Vec<(String, String)>>,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        let mut params = json!({});
        if let Some(m) = media {
            params["media"] = Value::String(m.to_string());
        }
        if let Some(feats) = features {
            let features_arr: Vec<Value> = feats
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect();
            params["features"] = Value::Array(features_arr);
        }
        self.client
            .send_command("Emulation.setEmulatedMedia", Some(params), Some(session_id))
            .await?;
        Ok(())
    }

    pub async fn bring_to_front(&self) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        let front = self.active_target_id()?.to_string();
        self.emulate_focus_on_other_tabs(&front).await;
        self.client
            .send_command("Page.bringToFront", None, Some(session_id))
            .await?;
        Ok(())
    }

    /// Explicit recovery uses the browser connection before renderer probing.
    /// Returns a warning when the activation hid another session's tab.
    pub async fn activate_active_tab(&self, force: bool) -> Result<Option<String>, String> {
        let target_id = self.active_target_id()?.to_string();
        self.activate_target(&target_id, force).await
    }

    /// Browser-level activation must not wait for a blocked renderer session.
    ///
    /// When another live session's tab is in front of the same window, the
    /// activation is refused unless `force`: bringing this tab forward would
    /// hide that tab, and a hidden page can ignore its session's clicks
    /// (#385). Agents sharing the agent window kept doing exactly that to each
    /// other, each "fixing" its own background tab by breaking another's. With
    /// `force` it goes ahead and the returned warning names who was hidden.
    async fn activate_target(
        &self,
        target_id: &str,
        force: bool,
    ) -> Result<Option<String>, String> {
        let conflict = self.foreground_conflict(target_id).await;
        if let (Some(conflict), false) = (&conflict, force) {
            return Err(conflict.refusal());
        }
        let conflict = conflict.map(|c| c.warning());
        self.emulate_focus_on_other_tabs(target_id).await;
        self.client
            .send_command(
                "Target.activateTarget",
                Some(json!({ "targetId": target_id })),
                None,
            )
            .await?;
        Ok(conflict)
    }

    /// On the relay, when bringing `target_id` forward would hide a tab another
    /// live session created in the same window, say which. A hidden page can
    /// ignore input (#385), so two sessions sharing a window keep breaking each
    /// other's clicks without either seeing why. Best effort: any failure to
    /// find out returns `None`.
    async fn foreground_conflict(&self, target_id: &str) -> Option<ForegroundConflict> {
        if !self.on_relay() {
            return None;
        }
        let ours: Value = self
            .client
            .send_command(
                "ABExt.inspectTab",
                Some(json!({ "targetId": target_id })),
                None,
            )
            .await
            .ok()?;
        if ours.get("active").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let window_id = ours.get("windowId")?.as_i64()?;
        let active: Value = self
            .client
            .send_command(
                "ABExt.call",
                Some(json!({
                    "namespace": "tabs",
                    "method": "query",
                    "args": [{ "active": true, "windowId": window_id }],
                })),
                None,
            )
            .await
            .ok()?;
        let front = active.get("result")?.as_array()?.first()?.clone();
        let front_tab = front.get("id")?.as_i64()?;
        let attached: Value = self
            .client
            .send_command("ABExt.attachedTargets", None, None)
            .await
            .ok()?;
        let front_target = attached
            .get("targets")?
            .as_array()?
            .iter()
            .find(|t| t.get("tabId").and_then(Value::as_i64) == Some(front_tab))?
            .get("targetId")?
            .as_str()?
            .to_string();
        let own = DAEMON_SESSION.get().cloned();
        let owner = tokio::task::spawn_blocking(move || {
            crate::connection::live_session_names()
                .into_iter()
                .filter(|name| Some(name) != own.as_ref())
                .find(|name| crate::connection::created_target_ids(name).contains(&front_target))
        })
        .await
        .ok()??;
        let title = front
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Some(ForegroundConflict { owner, title })
    }

    pub async fn set_timezone(&self, timezone_id: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setTimezoneOverride",
                Some(json!({ "timezoneId": timezone_id })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn set_locale(&self, locale: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setLocaleOverride",
                Some(json!({ "locale": locale })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn set_geolocation(
        &self,
        latitude: f64,
        longitude: f64,
        accuracy: Option<f64>,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setGeolocationOverride",
                Some(json!({
                    "latitude": latitude,
                    "longitude": longitude,
                    "accuracy": accuracy.unwrap_or(1.0),
                })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn grant_permissions(&self, permissions: &[String]) -> Result<(), String> {
        self.client
            .send_command(
                "Browser.grantPermissions",
                Some(json!({ "permissions": permissions })),
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn handle_dialog(
        &self,
        accept: bool,
        prompt_text: Option<&str>,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        let mut params = json!({ "accept": accept });
        if let Some(text) = prompt_text {
            params["promptText"] = Value::String(text.to_string());
        }
        self.client
            .send_command(
                "Page.handleJavaScriptDialog",
                Some(params),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn upload_files(
        &self,
        selector: &str,
        files: &[String],
        ref_map: &RefMap,
        iframe_sessions: &HashMap<String, String>,
        expect_origin: Option<&str>,
    ) -> Result<UploadOutcome, String> {
        let session_id = self.active_session_id()?;

        let (object_id, effective_session_id) =
            resolve_element_object_id(&self.client, session_id, ref_map, selector, iframe_sessions)
                .await
                .map_err(|e| {
                    if expect_origin.is_some()
                        && !(e.starts_with("Element not found:") || e.starts_with("Unknown ref:"))
                    {
                        format!("{UPLOAD_ORIGIN_UNVERIFIED} {e}")
                    } else {
                        e
                    }
                })?;

        // The selector/ref may point at the *trigger* rather than the file input
        // itself — e.g. Element-Plus `<el-upload>` renders a `display:none`
        // `<input type=file>` and the user clicks/snapshots the "选择文件"
        // `<el-button>` next to it. Resolve to the real `<input type=file>` so we
        // set files on the node the framework actually listens on, and so hidden
        // inputs are reachable (a11y/visibility-based locators miss them).
        let input_object_id = match self
            .resolve_file_input_object_id(&object_id, &effective_session_id, selector)
            .await
        {
            Ok(id) => id,
            // No file input in the DOM: a button that creates one on click and
            // opens the native chooser at once (#386). Catch the chooser, but
            // only behind something that looks like an upload control: a
            // wrong ref to a link or a submit button must not be clicked.
            Err(no_input)
                if self
                    .is_chooser_trigger(&object_id, &effective_session_id)
                    .await =>
            {
                // The click is real, so not on another site either. It looks
                // the selector up again; the input it yields is checked below.
                if let Some(origin) = expect_origin {
                    self.pin_input_to_origin(&object_id, &effective_session_id, origin)
                        .await?;
                }
                self.file_input_from_chooser(
                    session_id,
                    &effective_session_id,
                    selector,
                    files.len(),
                    ref_map,
                    iframe_sessions,
                )
                .await
                .map_err(|e| format!("{no_input}. Clicking it to catch a file chooser: {e}"))?
            }
            Err(no_input) => return Err(no_input),
        };

        let Some(origin) = expect_origin else {
            return self
                .upload_files_to_input_object(&input_object_id, files, &effective_session_id)
                .await;
        };
        let pinned = self
            .pin_input_to_origin(&input_object_id, &effective_session_id, origin)
            .await?;
        self.deliver_files(&pinned, files, &effective_session_id, true)
            .await
    }

    /// The same file input as an object of an isolated world of its own
    /// document, once that document's origin is the expected one.
    ///
    /// Asking the tab for its address and then uploading leaves a gap a
    /// scheduled redirect can use. This object cannot outlive its document: when
    /// the page goes elsewhere every later call on it fails, so what was checked
    /// is what gets the file. The isolated world keeps a page from answering for
    /// itself with a patched `ownerDocument`.
    pub(crate) async fn pin_input_to_origin(
        &self,
        input_object_id: &str,
        session_id: &str,
        origin: &str,
    ) -> Result<String, String> {
        let unverified =
            |why: &str| format!("{UPLOAD_ORIGIN_UNVERIFIED} {why}; nothing was uploaded");
        let refused = |found: &str| {
            format!(
                "{UPLOAD_ORIGIN_MISMATCH} the file input is not in a page of {origin} ({found}); nothing was uploaded"
            )
        };
        let described = self
            .client
            .send_command(
                "DOM.describeNode",
                Some(json!({ "objectId": input_object_id })),
                Some(session_id),
            )
            .await
            .map_err(|e| unverified(&e))?;
        let backend_node_id = described["node"]["backendNodeId"]
            .as_i64()
            .ok_or_else(|| unverified("Could not get backendNodeId for file input"))?;
        let tree = self
            .client
            .send_command("Page.getFrameTree", None, Some(session_id))
            .await
            .map_err(|e| unverified(&e))?;
        let frame_id = tree["frameTree"]["frame"]["id"]
            .as_str()
            .ok_or_else(|| unverified("its frame could not be read"))?;
        let context = super::element::isolated_frame_context(&self.client, session_id, frame_id)
            .await
            .ok_or_else(|| unverified("its page could not be checked"))?;
        let resolved = self
            .client
            .send_command(
                "DOM.resolveNode",
                Some(json!({
                    "backendNodeId": backend_node_id,
                    "executionContextId": context,
                    "objectGroup": "chrome-use",
                })),
                Some(session_id),
            )
            .await
            // Chrome will not hand a node to a context of another document.
            .map_err(|e| {
                unverified(&format!(
                    "it belongs to another frame, or the page changed: {e}"
                ))
            })?;
        let pinned = resolved["object"]["objectId"]
            .as_str()
            .ok_or_else(|| unverified("it could not be resolved"))?
            .to_string();
        let answer = self
            .client
            .send_command(
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": pinned,
                    "functionDeclaration": "function() { return this.ownerDocument === document ? self.origin : ''; }",
                    "returnByValue": true,
                })),
                Some(session_id),
            )
            .await.map_err(|e| unverified(&e))?;
        match answer["result"]["value"].as_str() {
            Some(found) if found == origin => Ok(pinned),
            Some("") => Err(refused("it belongs to another frame")),
            None => Err(unverified("its document could not be read")),
            Some(found) => Err(refused(&format!("it is {found}"))),
        }
    }

    /// Deliver to an already-resolved file input, including an adapter's private
    /// setOn(element) target. Share the relay fallback and live-count verification
    /// with ordinary upload; no marker, dropzone or duplicate change event is used.
    pub(crate) async fn upload_files_to_input_object(
        &self,
        input_object_id: &str,
        files: &[String],
        session_id: &str,
    ) -> Result<UploadOutcome, String> {
        self.deliver_files(input_object_id, files, session_id, false)
            .await
    }

    /// `pinned`: name the input by its object, which dies with its document, and
    /// not by a node number, which another renderer process may use again.
    pub(crate) async fn deliver_files(
        &self,
        input_object_id: &str,
        files: &[String],
        session_id: &str,
        pinned: bool,
    ) -> Result<UploadOutcome, String> {
        // Reject a stale/non-file target before native input or byte streaming.
        self.count_file_input(input_object_id, session_id).await?;
        let target = if pinned {
            json!({ "files": files, "objectId": input_object_id })
        } else {
            let describe: Value = self
                .client
                .send_command(
                    "DOM.describeNode",
                    Some(json!({ "objectId": input_object_id })),
                    Some(session_id),
                )
                .await?;
            let backend_node_id = describe
                .get("node")
                .and_then(|n| n.get("backendNodeId"))
                .and_then(|v| v.as_i64())
                .ok_or("Could not get backendNodeId for file input")?;
            json!({ "files": files, "backendNodeId": backend_node_id })
        };

        let set_files = self
            .client
            .send_command("DOM.setFileInputFiles", Some(target), Some(session_id))
            .await;

        let mut delivery = None;
        if let Err(e) = set_files {
            // Chrome's chrome.debugger API (the extension-relay transport) forbids
            // DOM.setFileInputFiles unless the extension has "Allow access to
            // file URLs" (a Web Store install starts without it), surfacing as
            // an opaque `-32000 "Not allowed"`. Fall back to constructing the File entirely
            // IN THE PAGE and assigning it to the input — the standard
            // Playwright/Cypress trick, which needs no privileged CDP and so works
            // over the relay (issue #13). We hand it the resolved INPUT (not the
            // trigger button), so it takes the `input.files = …` branch — never
            // the dropzone branch, whose uncancelled `drop` DragEvent made the
            // tab navigate to the dropped file (the about:blank side effect).
            if file_input_permission_denied(&e) {
                // `allow_dropzone = false`: we hand it a resolved `<input type=file>`,
                // so it takes the `input.files = …` branch. The drop/paste dropzone
                // branch stays gated OFF (and is nav-guarded even when enabled), so a
                // stray `drop` can never navigate the page.
                delivery = Some(
                    self.upload_files_via_page(
                        input_object_id.to_string(),
                        files,
                        session_id,
                        false,
                    )
                    .await?,
                );
            } else {
                return Err(format!("action_outcome_unknown: file delivery could not be confirmed; inspect the page before retrying. Original error: {e}"));
            }
        }

        // `DOM.setFileInputFiles` (or the relay fallback above) has already
        // delivered the files and fired input/change. Read the live input only
        // as confirmation — and only read it. This step used to dispatch a
        // second input/change "to be safe", which is the one thing a page's
        // upload handler cannot tolerate: React/Livewire queued the file twice,
        // and the second entry sat at 0% forever with no delete control and
        // the form's Save button disabled (#254). React dropzones are allowed
        // to consume the FileList and synchronously clear or replace the input;
        // that is successful page behavior, not a rejected upload (#208).
        match self
            .count_file_input(input_object_id, session_id)
            .await
        {
            Ok(attached) if attached > 0 => Ok(UploadOutcome {
                attached_count: Some(attached),
                warning: None,
                delivery,
            }),
            Ok(_) => Ok(UploadOutcome {
                attached_count: Some(0),
                warning: Some(
                    "upload events were delivered, but the file input is now empty; the page may have consumed or replaced it (common for React dropzones)"
                        .to_string(),
                ),
                delivery,
            }),
            Err(error) => Ok(UploadOutcome {
                attached_count: None,
                warning: Some(format!(
                    "upload events were delivered, but post-upload verification was unavailable: {error}"
                )),
                delivery,
            }),
        }
    }

    /// Whether an element with no file input could be a control that opens a
    /// file chooser: a button (not one that submits a form), a `role=button`,
    /// a `<label>`, or a focusable widget. Links, submit buttons and plain
    /// content are not, so `upload` never clicks them.
    async fn is_chooser_trigger(&self, object_id: &str, session_id: &str) -> bool {
        let func = r#"function() {
            const el = this;
            if (!el || !el.tagName) return false;
            const tag = el.tagName;
            if (tag === 'A' && el.hasAttribute('href')) return false;
            if (tag === 'INPUT') return false;
            if (tag === 'BUTTON') return !(el.type === 'submit' && el.form);
            const role = (el.getAttribute('role') || '').toLowerCase();
            return role === 'button' || tag === 'LABEL' || el.hasAttribute('tabindex');
        }"#;
        let result: Result<EvaluateResult, String> = self
            .client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: func.to_string(),
                    object_id: Some(object_id.to_string()),
                    arguments: None,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await;
        matches!(result, Ok(r) if r.result.value == Some(Value::Bool(true)))
    }

    /// Click `selector` with file-chooser interception on, and return the
    /// `<input type=file>` behind the chooser it opened (#386). Interception is
    /// enabled before the click and checked, so a native dialog never opens on
    /// the user's screen; it is switched off again whatever happens.
    async fn file_input_from_chooser(
        &self,
        session_id: &str,
        effective_session_id: &str,
        selector: &str,
        file_count: usize,
        ref_map: &RefMap,
        iframe_sessions: &HashMap<String, String>,
    ) -> Result<String, String> {
        let intercept = |enabled: bool| {
            self.client.send_command(
                "Page.setInterceptFileChooserDialog",
                Some(json!({ "enabled": enabled })),
                Some(effective_session_id),
            )
        };
        intercept(true)
            .await
            .map_err(|e| format!("this connection cannot intercept the file chooser ({e})"))?;
        let mut rx = self.client.subscribe();
        let clicked = super::interaction::click(
            &self.client,
            session_id,
            ref_map,
            selector,
            "left",
            1,
            iframe_sessions,
        )
        .await;
        let opened = match clicked {
            Err(e) => Err(format!("the click failed: {e}")),
            Ok(()) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                loop {
                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                        Ok(Ok(ev))
                            if ev.method == "Page.fileChooserOpened"
                                && ev.session_id.as_deref() == Some(effective_session_id) =>
                        {
                            break Ok(ev.params);
                        }
                        Ok(Ok(_)) => continue,
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                        Ok(Err(_)) => break Err("the connection closed".to_string()),
                        Err(_) => {
                            break Err("no file chooser opened within 5s; pass the \
                                       `<input type=file>` or the control that opens it"
                                .to_string())
                        }
                    }
                }
            }
        };
        let _ = intercept(false).await;
        let params = opened?;
        if params.get("mode").and_then(Value::as_str) == Some("selectSingle") && file_count > 1 {
            return Err(format!(
                "the chooser accepts one file, but {file_count} were given"
            ));
        }
        let backend_node_id = params
            .get("backendNodeId")
            .and_then(Value::as_i64)
            .ok_or("the file chooser did not name its input element")?;
        let resolved: Value = self
            .client
            .send_command(
                "DOM.resolveNode",
                Some(json!({ "backendNodeId": backend_node_id })),
                Some(effective_session_id),
            )
            .await?;
        resolved
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "could not resolve the chooser's input element".to_string())
    }

    /// Given an arbitrary resolved element, return the object id of the
    /// associated `<input type=file>`. Handles the input itself, a `<label>`
    /// (via `for=` or a wrapped input), a descendant input, or an ancestor
    /// upload container (e.g. `.el-upload`) that holds a hidden input. Works on
    /// `display:none` inputs — it never filters by visibility. Errors (without
    /// navigating or otherwise touching the page) if none is found.
    async fn resolve_file_input_object_id(
        &self,
        object_id: &str,
        session_id: &str,
        selector: &str,
    ) -> Result<String, String> {
        let func = r#"function() {
            const isFileInput = e => !!e && e.tagName === 'INPUT' && e.type === 'file';
            const el = this;
            if (isFileInput(el)) return el;
            // A <label> trigger: explicit `for=`, then a wrapped input.
            if (el.tagName === 'LABEL') {
                if (el.htmlFor) {
                    const t = el.ownerDocument.getElementById(el.htmlFor);
                    if (isFileInput(t)) return t;
                }
            }
            // A descendant input (el-upload wrapper passed directly).
            if (el.querySelector) {
                const within = el.querySelector('input[type=file]');
                if (within) return within;
            }
            // A trigger button/element: walk up to the nearest container that
            // owns a file input (el-upload puts the hidden input as a sibling).
            // Stop at <body>/<html>: a file input found only at page-root level
            // is not associated with this element — it's just "some other input
            // on the page". Matching it would be a false-success upload (e.g.
            // uploading to an <h1> that merely shares <body> with an unrelated
            // hidden input). A real upload widget wraps its input in a container.
            let p = el;
            for (let i = 0; i < 8 && p; i++, p = p.parentElement) {
                if (p.tagName === 'BODY' || p.tagName === 'HTML') break;
                if (p.querySelector) {
                    const found = p.querySelector('input[type=file]');
                    if (found) return found;
                }
            }
            return null;
        }"#;

        let result: EvaluateResult = self
            .client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: func.to_string(),
                    object_id: Some(object_id.to_string()),
                    arguments: None,
                    return_by_value: Some(false),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await
            .map_err(|e| format!("resolving file input failed: {}", e))?;

        if let Some(ref details) = result.exception_details {
            return Err(format!("resolving file input threw: {}", details.text));
        }

        // No file input under/around the target. Fail cleanly and LOUDLY here —
        // the caller must NOT fall through to any drop/paste path (an uncancelled
        // `drop` carrying a File makes Chrome navigate to open it → about:blank).
        // A failed upload leaves the tab exactly where it was.
        result.result.object_id.ok_or_else(|| {
            format!(
                "no <input type=file> resolved for \"{}\" — pass the file input \
                 (e.g. `input[type=file]`) or an upload trigger inside the same \
                 upload container (is the upload dialog open / the ref still valid?)",
                selector
            )
        })
    }

    /// How many files the input holds now. Deliberately does not dispatch
    /// anything: both delivery paths have already fired `input`/`change`
    /// (Chrome does it natively for `DOM.setFileInputFiles`; the relay
    /// fallback does it itself), and a page counts every `change` as a new
    /// upload.
    async fn count_file_input(
        &self,
        input_object_id: &str,
        session_id: &str,
    ) -> Result<u64, String> {
        let func = r#"function() {
            const el = this;
            if (!el || el.tagName !== 'INPUT' || el.type !== 'file') return -1;
            return el.files ? el.files.length : 0;
        }"#;

        let result: EvaluateResult = self
            .client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: func.to_string(),
                    object_id: Some(input_object_id.to_string()),
                    arguments: None,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await
            .map_err(|e| format!("verifying upload failed: {}", e))?;

        if let Some(ref details) = result.exception_details {
            return Err(format!("verifying upload threw: {}", details.text));
        }

        let count = result
            .result
            .value
            .as_ref()
            .and_then(|v| v.as_i64())
            .unwrap_or(-1);
        if count < 0 {
            return Err("resolved upload target is not a file input".to_string());
        }
        Ok(count as u64)
    }

    /// Relay-safe file upload: stream each file's bytes into the page and
    /// rebuild a `File` there — then either assign it to a file `<input>`
    /// (Chrome allows `input.files = dataTransfer.files`) or, for a
    /// dropzone/composer, dispatch synthetic `paste`/`drop` events carrying the
    /// `DataTransfer`. No `DOM.setFileInputFiles`, so chrome.debugger permits
    /// it. See `super::upload` for why the stream looks the way it does (#506).
    ///
    /// Returns what was delivered, for the reply.
    pub(crate) async fn upload_files_via_page(
        &self,
        object_id: String,
        files: &[String],
        session_id: &str,
        allow_dropzone: bool,
    ) -> Result<Value, String> {
        use super::upload::{self, QueueHolder, UploadQueue};

        // Open every file first: a missing file fails before anything is
        // queued or sent.
        let mut sources = Vec::with_capacity(files.len());
        for path in files {
            let file =
                std::fs::File::open(path).map_err(|e| format!("cannot read {}: {}", path, e))?;
            let size = file
                .metadata()
                .map_err(|e| format!("cannot read {}: {}", path, e))?
                .len();
            let name = std::path::Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("upload.bin")
                .to_string();
            sources.push((file, name, size));
        }
        let total: u64 = sources.iter().map(|(_, _, size)| size).sum();

        // One stream per browser at a time; the others wait their turn.
        let lock_path = UploadQueue::lock_path(&UploadQueue::lock_dir(), &self.ws_url);
        let holder = QueueHolder {
            session: self.session_name(),
            bytes: total,
            started_ms: upload::now_ms(),
        };
        let (_queue, queued) =
            UploadQueue::acquire(&lock_path, &holder, upload::QUEUE_MAX_WAIT).await?;

        let group = upload::object_group();
        let started = std::time::Instant::now();
        let streamed = self
            .stream_files_to_page(&object_id, &group, sources, total, session_id, started)
            .await;
        let buffer = match streamed {
            Ok(buffer) => buffer,
            Err(e) => {
                // Free the page's copy of whatever arrived.
                self.release_upload_buffer(&group, session_id).await;
                return Err(e);
            }
        };

        let result: Result<EvaluateResult, String> = self
            .client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: upload::ATTACH_FUNCTION.to_string(),
                    object_id: Some(object_id),
                    arguments: Some(vec![
                        CallArgument {
                            value: None,
                            object_id: Some(buffer),
                        },
                        CallArgument {
                            value: Some(json!(allow_dropzone)),
                            object_id: None,
                        },
                    ]),
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await;
        self.release_upload_buffer(&group, session_id).await;
        let result = result.map_err(|e| {
            if upload::buffer_gone(&e) {
                format!("relay file-injection failed: {}", upload::MISSING)
            } else {
                format!("relay file-injection failed: {}", e)
            }
        })?;

        if let Some(ref details) = result.exception_details {
            return Err(format!(
                "relay file-injection threw: {}",
                details
                    .exception
                    .as_ref()
                    .and_then(|ex| ex.description.as_deref())
                    .unwrap_or(&details.text)
            ));
        }

        // A `noinput:` sentinel means the target wasn't a file input and the
        // dropzone path was (correctly) gated off — surface it as a clean error
        // rather than a silent success, and without having touched the page.
        if let Some(s) = result.result.value.as_ref().and_then(|v| v.as_str()) {
            if s.starts_with("noinput") {
                return Err(
                    "relay upload target is not a file input (dropzone path disabled)".to_string(),
                );
            }
        }
        Ok(json!({
            "via": "relay-stream",
            "bytes": total,
            "streamMs": started.elapsed().as_millis() as u64,
            "queuedMs": queued.as_millis() as u64,
        }))
    }

    /// Send every file's bytes to a page buffer created next to the target
    /// element (in object group `group`), chunk by chunk, checking the page's
    /// running byte count after each one. Returns the buffer's handle.
    async fn stream_files_to_page(
        &self,
        target: &str,
        group: &str,
        sources: Vec<(std::fs::File, String, u64)>,
        total: u64,
        session_id: &str,
        started: std::time::Instant,
    ) -> Result<String, String> {
        use super::upload;
        use base64::Engine;

        let budget = upload::stream_budget(total);
        let begun = self
            .client
            .send_command(
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": target,
                    "functionDeclaration": upload::BEGIN_FUNCTION,
                    "returnByValue": false,
                    "objectGroup": group,
                })),
                Some(session_id),
            )
            .await
            .map_err(|e| format!("relay upload (start) failed: {e}"))?;
        let key = begun["result"]["objectId"]
            .as_str()
            .map(str::to_string)
            .ok_or("relay upload (start) failed: the page made no buffer")?;
        let key = key.as_str();
        let mut sent_total: u64 = 0;
        let mut buf = vec![0u8; upload::CHUNK_BYTES];
        for (mut file, name, size) in sources {
            let mime = mime_for_path(&name);
            self.upload_call(key, &upload::file_function(&name, mime, size), session_id)
                .await
                .map_err(|e| format!("relay upload (start {name}) failed: {e}"))?;
            let mut sent: u64 = 0;
            loop {
                let n = read_full(&mut file, &mut buf)
                    .map_err(|e| format!("cannot read {name}: {e}"))?;
                if n == 0 {
                    break;
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                let got = self
                    .upload_call(key, &upload::chunk_function(&b64), session_id)
                    .await
                    .map_err(|e| {
                        format!(
                            "relay upload (chunk) failed after {} of {} of {name}: {e}",
                            upload::mb(sent),
                            upload::mb(size)
                        )
                    })?;
                sent += n as u64;
                sent_total += n as u64;
                if got.as_u64() != Some(sent) {
                    return Err(format!(
                        "relay upload of {name} lost bytes: the page holds {got} bytes after \
                         {sent} were sent"
                    ));
                }
                if started.elapsed() > budget {
                    return Err(format!(
                        "relay upload too slow: {} of {} sent in {}s (the budget allows at \
                         least {} KB/s). The browser or this machine is overloaded; retry \
                         when it is quieter.",
                        upload::mb(sent_total),
                        upload::mb(total),
                        started.elapsed().as_secs(),
                        upload::MIN_BYTES_PER_SEC / 1024
                    ));
                }
            }
            if sent != size {
                return Err(format!(
                    "{name} changed while uploading: read {sent} bytes, expected {size}"
                ));
            }
        }
        Ok(key.to_string())
    }

    /// One upload step, called on the page buffer. A thrown exception is an
    /// error here: the old stream ignored it, so a page that navigated away
    /// mid-upload "succeeded". A buffer whose document is gone says so.
    async fn upload_call(
        &self,
        buffer: &str,
        function: &str,
        session_id: &str,
    ) -> Result<Value, String> {
        let reply = self
            .client
            .send_command(
                "Runtime.callFunctionOn",
                Some(json!({ "objectId": buffer, "functionDeclaration": function, "returnByValue": true })),
                Some(session_id),
            )
            .await
            .map_err(|e| {
                if super::upload::buffer_gone(&e) {
                    super::upload::MISSING.to_string()
                } else {
                    e
                }
            })?;
        if let Some(details) = reply.get("exceptionDetails") {
            let text = details
                .pointer("/exception/description")
                .and_then(|v| v.as_str())
                .or_else(|| details.get("text").and_then(|v| v.as_str()))
                .unwrap_or("exception");
            return Err(text.lines().next().unwrap_or(text).to_string());
        }
        Ok(reply
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    async fn release_upload_buffer(&self, group: &str, session_id: &str) {
        let _ = self
            .client
            .send_command(
                "Runtime.releaseObjectGroup",
                Some(json!({ "objectGroup": group })),
                Some(session_id),
            )
            .await;
    }

    pub async fn add_script_to_evaluate(&self, source: &str) -> Result<String, String> {
        let session_id = self.active_session_id()?;
        let result = self
            .client
            .send_command(
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": source })),
                Some(session_id),
            )
            .await?;
        Ok(result
            .get("identifier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn tab_switch_by_id(&mut self, tab_id: u32) -> Result<Value, String> {
        self.tab_switch_by_id_with_activation(tab_id, false, false)
            .await
    }

    /// Switch to `tab_id` for `click --follow`, all or nothing: when the switch
    /// fails after the pin has already moved (reattach or domain setup on the
    /// new tab), the session is pinned back on the tab it was driving, so no
    /// later command or observation lands on a half-switched tab.
    pub async fn follow_tab(&mut self, tab_id: u32) -> Result<Value, String> {
        let prev_target = self.active_target_id.clone();
        let prev_index = self.active_page_index;
        match self.tab_switch_by_id(tab_id).await {
            Ok(v) => Ok(v),
            Err(e) => {
                self.active_target_id = prev_target;
                self.active_page_index = prev_index;
                self.active_page_index = self.resolved_active_index();
                Err(e)
            }
        }
    }

    /// Check ownership before activation, then initialize the requested renderer.
    pub async fn tab_switch_by_id_with_activation(
        &mut self,
        tab_id: u32,
        activate: bool,
        force_activate: bool,
    ) -> Result<Value, String> {
        let index = self
            .pages
            .iter()
            .position(|p| p.tab_id == tab_id)
            .ok_or_else(|| format!("Tab ID {} not found", tab_id))?;
        let target = &self.pages[index];
        if !tab_switch_is_allowed(
            self.browser_process.is_none(),
            &target.target_id,
            &self.owned_targets(),
        ) {
            return Err(refuse_unowned_tab_message(
                target.tab_id,
                &target.target_id,
                &self.owner_from_records(&target.target_id),
            ));
        }
        let mut warning = None;
        if activate {
            let target_id = target.target_id.clone();
            warning = self.activate_target(&target_id, force_activate).await?;
        }
        let mut switched = self.tab_switch(index).await?;
        if let (Some(w), Some(obj)) = (warning, switched.as_object_mut()) {
            obj.insert("warning".to_string(), json!(w));
        }
        Ok(switched)
    }

    /// Return browser-level tab metadata without evaluating page JavaScript.
    /// This remains useful when the renderer main thread is blocked.
    /// Which targets the relay is actually holding right now.
    ///
    /// `tab_list` reports the session's pin as "active" — what was asked for.
    /// Whether the relay still has that tab is a different fact, and until now
    /// nothing could state it: a mismatch surfaced only as a command failing
    /// with Chrome's own words about a different extension's URL, which reads
    /// like a permissions bug (issue #217).
    ///
    /// `None` when the answer is unavailable rather than negative — an older
    /// extension has no such method, and "we could not ask" must not render as
    /// "not attached".
    pub async fn relay_attached_target_ids(&self) -> Option<std::collections::HashSet<String>> {
        if !self.on_relay() {
            return None;
        }
        let result: Value = self
            .client
            .send_command_typed("ABExt.attachedTargets", &json!({}), None)
            .await
            .ok()?;
        let rows = result.get("targets")?.as_array()?;
        Some(
            rows.iter()
                .filter(|r| r.get("attached").and_then(|v| v.as_bool()).unwrap_or(false))
                .filter_map(|r| r.get("targetId").and_then(|v| v.as_str()))
                .map(str::to_string)
                .collect(),
        )
    }

    pub async fn tab_inspect_by_id(&self, tab_id: u32) -> Result<Value, String> {
        self.inspect_page(tab_id, false).await
    }

    async fn inspect_page(&self, tab_id: u32, listing: bool) -> Result<Value, String> {
        let page = self
            .pages
            .iter()
            .find(|page| page.tab_id == tab_id)
            .ok_or_else(|| format!("Tab ID {} not found", tab_id))?;
        if self.agent_group().is_some() {
            let mut result: Value = self
                .client
                .send_command_typed(
                    "ABExt.inspectTab",
                    &json!({
                        "sessionId": page.session_id,
                        "listing": listing,
                        "targetId": page.target_id,
                    }),
                    None,
                )
                .await?;
            result["tabId"] = json!(format_tab_id(page.tab_id));
            result["label"] = json!(page.label);
            return Ok(result);
        }
        Ok(json!({
            "tabId": format_tab_id(page.tab_id),
            "label": page.label,
            "targetId": page.target_id,
            "url": page.url,
            "title": page.title,
            "debuggerAttached": true,
        }))
    }

    pub async fn tab_close_by_id(&mut self, tab_id: Option<u32>) -> Result<Value, String> {
        self.tab_close(tab_id).await
    }

    /// The session's tab refs, for carrying across a reconnect (#473). Refs
    /// already lost on an earlier reconnect are included, so one whose tab
    /// shows up again gets its own id back rather than a new one.
    pub fn tab_ref_snapshot(&self) -> TabRefSnapshot {
        let mut tabs: Vec<CarriedTabRef> = self
            .pages
            .iter()
            .map(|p| CarriedTabRef {
                tab_id: p.tab_id,
                label: p.label.clone(),
                target_id: p.target_id.clone(),
                url: p.url.clone(),
            })
            .collect();
        for lost in &self.lost_tab_refs {
            if !tabs.iter().any(|t| t.target_id == lost.target_id) {
                tabs.push(lost.clone());
            }
        }
        TabRefSnapshot {
            tabs,
            next_tab_id: self.next_tab_id,
            active_target_id: self.active_target_id.clone().or_else(|| {
                self.pages
                    .get(self.active_page_index)
                    .map(|p| p.target_id.clone())
            }),
        }
    }

    /// Bind this freshly connected manager's tabs to the refs the session held
    /// on its previous connection, by Chrome target id (#473). The tab the
    /// session was driving stays the active one when it is still there. Refs
    /// whose tab is not found are kept aside so using them is refused.
    pub fn restore_tab_refs(&mut self, snapshot: &TabRefSnapshot) -> TabRebind {
        let current_active = self.active_target_id.clone().or_else(|| {
            self.pages
                .get(self.active_page_index)
                .map(|p| p.target_id.clone())
        });
        let (next, rebind) = rebind_tab_refs(&mut self.pages, snapshot);
        self.next_tab_id = next;
        self.lost_tab_refs = rebind.lost.clone();
        let active = snapshot
            .active_target_id
            .as_deref()
            .and_then(|t| self.pages.iter().position(|p| p.target_id == t))
            .or_else(|| {
                current_active
                    .as_deref()
                    .and_then(|t| self.pages.iter().position(|p| p.target_id == t))
            });
        if let Some(index) = active {
            self.active_page_index = index;
            self.pin_active_target();
        } else if self.active_page_index >= self.pages.len() {
            self.active_page_index = 0;
            self.pin_active_target();
        }
        rebind
    }

    /// The active tab's id and url.
    /// `None` when the pin names a tab that is gone: the stale index would
    /// name a tab the session does not drive.
    pub fn active_tab_brief(&self) -> Option<(u32, String)> {
        if self.dangling_active_pin().is_some() {
            return None;
        }
        self.pages
            .get(self.resolved_active_index())
            .map(|p| (p.tab_id, p.url.clone()))
    }

    /// The pinned active target, when no session tab carries it any more.
    pub fn dangling_active_pin(&self) -> Option<&str> {
        let pin = self.active_target_id.as_deref()?;
        (!self.pages.iter().any(|p| p.target_id == pin)).then_some(pin)
    }

    pub fn assign_tab_id(&mut self) -> u32 {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    pub fn add_page(&mut self, mut page: PageInfo) {
        self.reclaim_lost_ref(&mut page);
        let index = self.pages.len();
        self.pages.push(page);
        self.active_page_index = index;
        self.pin_active_target();
    }

    /// Add a passively-discovered page WITHOUT changing the active tab.
    ///
    /// On a shared browser (ab-connect), `Target.targetCreated` events stream in
    /// for tabs the user or OTHER agent sessions open. Those are drained on every
    /// command; routing them through `add_page` made the active tab silently jump
    /// to a foreign tab, so the session's own `eval`/`get title`/`screenshot`
    /// landed on the wrong page. Passively-tracked pages must not steal focus —
    /// only explicit opens (`tab new`, switch) set the active tab.
    pub fn add_background_page(&mut self, mut page: PageInfo) {
        if self.pages.iter().any(|p| p.target_id == page.target_id) {
            return;
        }
        self.reclaim_lost_ref(&mut page);
        self.pages.push(page);
    }

    pub fn update_page_target_info(&mut self, target: &TargetInfo) -> bool {
        update_page_target_info_in_pages(&mut self.pages, target)
    }

    pub fn remove_page_by_target_id(&mut self, target_id: &str) {
        if let Some(pos) = self.pages.iter().position(|p| p.target_id == target_id) {
            let previous_pin = self.active_target_id.clone();
            let on_relay = self.agent_group().is_some();
            self.remember_dropped_tab(pos);
            self.pages.remove(pos);
            self.update_active_page_after_removal(pos);
            self.active_target_id = active_target_after_removal(
                &self.pages,
                self.active_page_index,
                previous_pin.as_deref(),
                target_id,
                on_relay,
            );
        }
    }

    pub fn has_target(&self, target_id: &str) -> bool {
        self.pages.iter().any(|p| p.target_id == target_id)
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// The `t<N>` of the tab commands are routed to: the pinned tab when there
    /// is a pin, else the page at `active_page_index`.
    ///
    /// A pin whose tab is gone answers `None`, not the page the index happens
    /// to point at. `--tab <ref>` compares against this to decide whether it
    /// must switch, so reading the index there left a session pinned to a
    /// closed tab unable to recover: every command to the tab it named failed
    /// with "the tab this command was driving is gone".
    pub fn active_tab_id(&self) -> Option<u32> {
        match self.active_target_id.as_deref() {
            Some(pin) => self
                .pages
                .iter()
                .find(|p| p.target_id == pin)
                .map(|p| p.tab_id),
            None => self.pages.get(self.active_page_index).map(|p| p.tab_id),
        }
    }

    /// Returns the stable `target_id` for a given `tab_id`, if open.
    pub fn target_id_for_tab(&self, tab_id: u32) -> Option<&str> {
        self.pages
            .iter()
            .find(|p| p.tab_id == tab_id)
            .map(|p| p.target_id.as_str())
    }

    /// Returns true if a tab with the given stable `tab_id` is still open.
    pub fn has_tab_id(&self, tab_id: u32) -> bool {
        self.pages.iter().any(|p| p.tab_id == tab_id)
    }

    pub fn pages_list(&self) -> Vec<PageInfo> {
        self.pages.clone()
    }

    pub fn visited_origins(&self) -> &HashSet<String> {
        &self.visited_origins
    }

    pub async fn set_download_behavior(&self, download_path: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Browser.setDownloadBehavior",
                Some(json!({
                    "behavior": "allowAndName",
                    "downloadPath": download_path,
                    "eventsEnabled": true,
                })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }
}

/// Core network-idle polling loop, extracted so it can be unit-tested without a
/// full `BrowserManager` / CDP connection.
///
/// Returns `Ok(())` once no network requests have been in-flight for at least
/// 500 ms, or `Err` if `overall_timeout` elapses first.
async fn poll_network_idle(
    session_id: &str,
    rx: &mut broadcast::Receiver<CdpEvent>,
    overall_timeout: tokio::time::Duration,
) -> Result<(), String> {
    let pending = Arc::new(Mutex::new(HashSet::<String>::new()));

    tokio::time::timeout(overall_timeout, async {
        let mut idle_start: Option<tokio::time::Instant> = None;

        loop {
            let recv_result =
                tokio::time::timeout(tokio::time::Duration::from_millis(600), rx.recv()).await;

            match recv_result {
                Ok(Ok(event)) if event.session_id.as_deref() == Some(session_id) => {
                    let mut p = pending.lock().await;
                    match event.method.as_str() {
                        "Network.requestWillBeSent" => {
                            if let Some(id) = event.params.get("requestId").and_then(|v| v.as_str())
                            {
                                p.insert(id.to_string());
                                idle_start = None;
                            }
                        }
                        "Network.loadingFinished" | "Network.loadingFailed" => {
                            if let Some(id) = event.params.get("requestId").and_then(|v| v.as_str())
                            {
                                p.remove(id);
                                if p.is_empty() {
                                    idle_start = Some(tokio::time::Instant::now());
                                }
                            }
                        }
                        "Page.loadEventFired" if p.is_empty() => {
                            idle_start = Some(tokio::time::Instant::now());
                        }
                        _ => {}
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break,
                Err(_) => {
                    // Timeout on recv -- if no pending requests, start (or
                    // continue) the idle timer instead of returning
                    // immediately.  This prevents false-positive idle
                    // detection when the subscription starts after the page
                    // has already loaded (e.g. cached pages).
                    let p = pending.lock().await;
                    if p.is_empty() && idle_start.is_none() {
                        idle_start = Some(tokio::time::Instant::now());
                    }
                }
            }

            if let Some(start) = idle_start {
                if start.elapsed() >= tokio::time::Duration::from_millis(500) {
                    return Ok(());
                }
            }
        }

        Ok(())
    })
    .await
    .map_err(|_| "Timeout waiting for networkidle".to_string())?
}

async fn connect_cdp_with_retry(
    ws_url: &str,
    total_timeout: Duration,
    poll_interval: Duration,
) -> Result<CdpClient, String> {
    let deadline = Instant::now() + total_timeout;

    loop {
        match CdpClient::connect(ws_url).await {
            Ok(client) => return Ok(client),
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err);
                }
            }
        }

        tokio::time::sleep(poll_interval).await;
    }
}

async fn initialize_lightpanda_manager(
    ws_url: String,
    process: BrowserProcess,
) -> Result<BrowserManager, String> {
    let deadline = Instant::now() + LIGHTPANDA_TARGET_INIT_TIMEOUT;
    let mut process = Some(process);

    loop {
        let client = match connect_cdp_with_retry(
            &ws_url,
            LIGHTPANDA_CDP_CONNECT_TIMEOUT,
            LIGHTPANDA_CDP_CONNECT_POLL_INTERVAL,
        )
        .await
        {
            Ok(client) => client,
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(lightpanda_target_init_timeout(Some(&err)));
                }
                tokio::time::sleep(LIGHTPANDA_CDP_CONNECT_POLL_INTERVAL).await;
                continue;
            }
        };

        let mut manager = BrowserManager {
            client: Arc::new(client),
            setup_pending: true,
            connect_scratch: None,
            browser_process: None,
            ws_url: ws_url.clone(),
            pages: Vec::new(),
            active_page_index: 0,
            default_timeout_ms: 25_000,
            download_path: None,
            ignore_https_errors: false,
            visited_origins: HashSet::new(),
            created_targets: HashSet::new(),
            adopted_targets: HashSet::new(),
            foreign_at_connect: HashSet::new(),
            requested_page_targets: HashSet::new(),
            forced_targets: HashMap::new(),
            kept_targets: HashSet::new(),
            dropped_chrome_tabs: HashMap::new(),
            persisted_chrome_tabs: Default::default(),
            persisted_adopted: Default::default(),
            named_adoptions: HashSet::new(),
            dropped_tabs: HashMap::new(),
            close_sent: HashSet::new(),
            active_target_id: None,
            relay_target_misses: HashMap::new(),
            listing_aliases: HashMap::new(),
            relay_scoped: false,
            next_tab_id: 1,
            lost_tab_refs: Vec::new(),
            capture_console: console_capture_enabled(),
        };

        match discover_and_attach_lightpanda_targets(&mut manager, deadline).await {
            Ok(()) => {
                manager.browser_process = process.take();
                return Ok(manager);
            }
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(lightpanda_target_init_timeout(Some(&err)));
                }
                tokio::time::sleep(LIGHTPANDA_CDP_CONNECT_POLL_INTERVAL).await;
            }
        }
    }
}

async fn discover_and_attach_lightpanda_targets(
    manager: &mut BrowserManager,
    deadline: Instant,
) -> Result<(), String> {
    run_with_lightpanda_deadline(
        deadline,
        manager.discover_and_attach_targets(),
        "Target domain initialization attempt exceeded the remaining startup deadline",
    )
    .await
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now())
}

async fn run_with_lightpanda_deadline<F, T>(
    deadline: Instant,
    operation: F,
    timeout_context: &'static str,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let remaining = remaining_until(deadline)
        .ok_or_else(|| lightpanda_target_init_timeout(Some("deadline expired before retry")))?;

    match tokio::time::timeout(remaining, operation).await {
        Ok(result) => result,
        Err(_) => Err(lightpanda_target_init_timeout(Some(timeout_context))),
    }
}

fn lightpanda_target_init_timeout(last_error: Option<&str>) -> String {
    let mut message = format!(
        "Timed out after {}ms waiting for Lightpanda Target domain to initialize",
        LIGHTPANDA_TARGET_INIT_TIMEOUT.as_millis(),
    );
    if let Some(last_error) = last_error {
        message.push_str(&format!("\nLast error: {}", last_error));
    }
    message
}

pub(crate) async fn resolve_cdp_url(input: &str) -> Result<String, String> {
    if input.starts_with("ws://") || input.starts_with("wss://") {
        return Ok(input.to_string());
    }

    if input.starts_with("http://") || input.starts_with("https://") {
        let parsed = url::Url::parse(input).map_err(|e| format!("Invalid CDP URL: {}", e))?;
        // If no explicit port and path is empty/root, this is likely a provider
        // WebSocket endpoint (e.g. https://xxx.cdp0.browser-use.com). Convert
        // the scheme to ws/wss and connect directly instead of probing :9222.
        if parsed.port().is_none() && (parsed.path().is_empty() || parsed.path() == "/") {
            let ws_scheme = if input.starts_with("https://") {
                "wss"
            } else {
                "ws"
            };
            let mut ws_url = parsed.clone();
            let _ = ws_url.set_scheme(ws_scheme);
            return Ok(ws_url.to_string());
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| format!("No host in CDP URL: {}", input))?;
        let port = parsed.port().unwrap_or(9222);
        let query = parsed.query().map(|q| q.to_string());
        return discover_cdp_url(host, port, query.as_deref()).await;
    }

    // Try as numeric port
    if let Ok(port) = input.parse::<u16>() {
        return discover_cdp_url("127.0.0.1", port, None).await;
    }

    Err(format!(
        "Invalid CDP target: {}. Use ws://, http://, or a port number.",
        input
    ))
}

#[cfg(test)]
mod honest_close_tests {
    use super::{
        presence_from_tab_presence, presence_from_targets, refuse_unowned_tab_close_message,
        tab_close_is_allowed, CloseReport, GetTargetsResult, TabOwner, TabPresence, TargetInfo,
    };
    use serde_json::json;
    use std::collections::HashSet;

    fn target(id: &str) -> TargetInfo {
        serde_json::from_value(json!({"targetId": id, "type": "page", "attached": true})).unwrap()
    }

    #[test]
    fn the_structured_tab_presence_contract_decides_and_nothing_else() {
        let reply = |v: serde_json::Value| Ok(v);
        let v1 = |presence: &str| json!({"tabPresenceVersion": 1, "targetId": "T", "tabId": 5, "presence": presence});
        assert_eq!(
            presence_from_tab_presence(&reply(v1("absent")), "T", Some(5)),
            (TabPresence::Absent, Some(5))
        );
        assert_eq!(
            presence_from_tab_presence(&reply(v1("present")), "T", Some(5)),
            (TabPresence::Present, Some(5))
        );
        // The target moved to a new Chrome tab (a replacement): present, and
        // the new tab id is followed.
        let moved = json!({"tabPresenceVersion": 1, "targetId": "T", "tabId": 9,
                           "presence": "present"});
        assert_eq!(
            presence_from_tab_presence(&reply(moved), "T", Some(5)),
            (TabPresence::Present, Some(9))
        );
        assert!(matches!(
            presence_from_tab_presence(&reply(v1("unknown")), "T", Some(5)).0,
            TabPresence::Unverified(_)
        ));
        // Another target's answer says nothing about this one.
        assert!(matches!(
            presence_from_tab_presence(&reply(v1("absent")), "OTHER", Some(5)).0,
            TabPresence::Unverified(_)
        ));
        // No contract version (ab-connect 0.5.32 and older answer other
        // methods, never this one): never absent, whatever it says.
        let unversioned = json!({"targetId": "T", "tabId": 5, "presence": "absent"});
        assert!(matches!(
            presence_from_tab_presence(&reply(unversioned), "T", Some(5)).0,
            TabPresence::Unsupported(_)
        ));
        // Only the V1 contract this CLI knows: not 0, not a future 2.
        for version in [0, 2, 99] {
            let other = json!({"tabPresenceVersion": version, "targetId": "T", "tabId": 5,
                               "presence": "absent"});
            assert!(matches!(
                presence_from_tab_presence(&reply(other), "T", Some(5)).0,
                TabPresence::Unverified(_)
            ));
        }
        // Absent needs the exact tab id asked about, named back and valid.
        for tab in [json!(null), json!(-1), json!("5"), json!(6), json!(5.5)] {
            let malformed = json!({"tabPresenceVersion": 1, "targetId": "T", "tabId": tab,
                                   "presence": "absent"});
            assert!(
                matches!(
                    presence_from_tab_presence(&reply(malformed.clone()), "T", Some(5)).0,
                    TabPresence::Unverified(_)
                ),
                "{malformed}"
            );
        }
        let no_tab = json!({"tabPresenceVersion": 1, "targetId": "T", "presence": "absent"});
        assert!(matches!(
            presence_from_tab_presence(&reply(no_tab), "T", Some(5)).0,
            TabPresence::Unverified(_)
        ));
        // Nothing asked, nothing proven.
        assert!(matches!(
            presence_from_tab_presence(&reply(v1("absent")), "T", None).0,
            TabPresence::Unverified(_)
        ));
        // Errors are never parsed: not even one that reads like a missing tab.
        for e in [
            "CDP error (ABExt.inspectTab): inspectTab: Chrome tab 5 no longer exists",
            "No tab with id: 5.",
            "timed out within the close budget",
        ] {
            assert!(matches!(
                presence_from_tab_presence(&Err(e.to_string()), "T", Some(5)).0,
                TabPresence::Unsupported(_)
            ));
        }
        // ab-connect 0.5.32's answer to the unknown method reads like a lost
        // tab; none of it reaches the close error, which the command layer
        // would otherwise retry and reword as a lost tab.
        let old = Err("no attached tab for targetId T (ABExt.tabPresence)".to_string());
        let TabPresence::Unsupported(reason) = presence_from_tab_presence(&old, "T", Some(5)).0
        else {
            panic!("not unsupported");
        };
        assert!(!super::is_stale_target_error(&reason), "{reason}");
        let unknown = json!({"tabPresenceVersion": 1, "targetId": "T", "presence": "unknown",
                             "error": "no attached tab for T"});
        let TabPresence::Unverified(reason) =
            presence_from_tab_presence(&Ok(unknown), "T", Some(5)).0
        else {
            panic!("not unverified");
        };
        assert!(!super::is_stale_target_error(&reason), "{reason}");
    }

    #[test]
    fn chrome_target_list_decides_on_a_direct_connection() {
        let list = Ok(GetTargetsResult {
            target_infos: vec![target("A"), target("B")],
        });
        assert_eq!(presence_from_targets(&list, "A"), TabPresence::Present);
        assert_eq!(presence_from_targets(&list, "C"), TabPresence::Absent);
        assert!(matches!(
            presence_from_targets(&Err("closed".into()), "A"),
            TabPresence::Unverified(_)
        ));
    }

    #[test]
    fn a_complete_report_says_which_tabs_closed_and_that_they_are_verified() {
        let report = CloseReport {
            tabs_closed: vec![json!({"tabId": "t1", "targetId": "A"})],
            verified_by: Some("extension-tabs"),
            ..Default::default()
        };
        assert!(report.is_complete());
        let out = report.to_json();
        assert_eq!(out["closed"], true);
        assert_eq!(out["verifiedAbsent"], true);
        assert_eq!(out["verifiedBy"], "extension-tabs");
        assert_eq!(out["tabsClosed"][0]["targetId"], "A");
        // Nothing to close is still a verified (empty) close.
        let empty = CloseReport::default().to_json();
        assert_eq!(empty["verifiedAbsent"], true);
        assert_eq!(empty["tabsClosed"], json!([]));
    }

    #[test]
    fn an_untracked_record_alone_points_at_forget_untracked_not_another_close() {
        // #837: after a dead connection, one tab closed and the other was a
        // record with only a target id that Chrome no longer listed.
        let report = CloseReport {
            tabs_closed: vec![json!({"tabId": "t1", "targetId": "A"})],
            unverified: vec![json!({"targetId": "C",
                "reason": "the target is not listed and no tab id was given to confirm it"})],
            verified_by: Some("extension-tabs"),
            ..Default::default()
        };
        let e = report.incomplete_error(false);
        assert!(
            e.contains("1 of the 2 tab(s) could not be confirmed closed (unverified): (untracked tab) (targetId C, the target is not listed"),
            "{e}"
        );
        assert!(e.contains("only its target id is known"), "{e}");
        assert!(e.contains("retrying `close` cannot confirm it"), "{e}");
        assert!(
            e.contains("It closes nothing and does not prove the tab is gone"),
            "{e}"
        );
        // The command to run comes first (#937).
        assert!(
            e.starts_with("close incomplete: next, run `chrome-use close --forget-untracked`"),
            "{e}"
        );
        assert!(!e.contains("retry `chrome-use close`"), "{e}");
    }

    #[test]
    fn recovery_never_recommends_itself_or_forgetting_a_possible_replacement() {
        for (requested, reason) in [
            (true, "target not listed"),
            (true, super::REPLACEMENT_NOT_FOLLOWED),
            (false, super::REPLACEMENT_NOT_FOLLOWED),
        ] {
            let report = CloseReport {
                unverified: vec![json!({"targetId": "C", "reason": reason})],
                ..Default::default()
            };
            let error = report.incomplete_error(requested);
            assert!(!error.contains("--forget-untracked"), "{error}");
            assert!(error.contains("session stop"), "{error}");
            assert!(error.contains("--force"), "{error}");
            assert!(error.contains("tab list"), "{error}");
            assert!(error.contains(reason), "{error}");
            let replaced = reason == super::REPLACEMENT_NOT_FOLLOWED;
            assert_eq!(error.contains("Retry `chrome-use close` once"), !replaced);
        }
        // A tab that is still open keeps its own way forward.
        let mixed = CloseReport {
            still_open: vec![json!({"tabId": "t3", "targetId": "A", "reason": "open"})],
            unverified: vec![json!({"targetId": "C", "reason": super::REPLACEMENT_NOT_FOLLOWED})],
            ..Default::default()
        };
        let error = mixed.incomplete_error(false);
        assert!(error.contains("retry `chrome-use close`"), "{error}");
        assert!(error.contains("chrome-use keep"), "{error}");
        assert!(error.contains("--force"), "{error}");
        assert!(!error.contains("--forget-untracked"), "{error}");
    }

    #[test]
    fn dropped_inherited_records_are_reported_but_not_as_closed() {
        let report = CloseReport {
            tabs_closed: vec![json!({"tabId": "t1", "targetId": "A"})],
            ownership_dropped: vec![json!({"targetId": "OLD"})],
            verified_by: Some("extension-tabs"),
            ..Default::default()
        };
        assert!(report.is_complete());
        let out = report.to_json();
        assert_eq!(out["tabsClosed"], json!([{"targetId": "A", "tabId": "t1"}]));
        assert_eq!(out["ownershipDropped"], json!(["OLD"]));
        assert_eq!(out["verifiedAbsent"], false);
        assert_eq!(out["tabClosureUnverified"], true);
    }

    #[test]
    fn an_incomplete_report_names_each_tab_and_the_next_step() {
        let report = CloseReport {
            tabs_closed: vec![json!({"tabId": "t1", "targetId": "A"})],
            still_open: vec![json!({"tabId": "t2", "label": "docs", "targetId": "B",
                                    "url": "https://example.com/"})],
            unverified: vec![json!({"targetId": "C", "reason": "no tab id"})],
            verified_by: Some("extension-tabs"),
            ..Default::default()
        };
        assert!(!report.is_complete());
        assert_eq!(report.to_json()["verifiedAbsent"], false);
        let e = report.incomplete_error(false);
        assert!(e.starts_with("close incomplete:"), "{e}");
        assert!(
            e.contains("1 of the 3 tab(s) this session created are still open"),
            "{e}"
        );
        assert!(
            e.contains("t2 \"docs\" (targetId B, https://example.com/)"),
            "{e}"
        );
        assert!(e.contains("unverified"), "{e}");
        assert!(e.contains("targetId C"), "{e}");
        assert!(e.contains("no tab id"), "{e}");
        assert!(e.contains("retry `chrome-use close`"), "{e}");
        assert!(e.contains("ownership were kept"), "{e}");
        assert!(!e.contains("update it"), "{e}");

        let old = CloseReport {
            unverified: vec![json!({"targetId": "C", "reason": "no tabPresenceVersion",
                                    "extensionUpdate": true})],
            ..Default::default()
        };
        let e = old.incomplete_error(false);
        assert!(e.contains("update it to 0.5.33 or newer"), "{e}");
    }

    #[test]
    fn earlier_closes_over_another_connection_are_reported() {
        let report = CloseReport::default().with_closed_ids(vec!["A".into()], "reconnect");
        assert_eq!(
            report.to_json()["tabsClosed"],
            json!([{"targetId": "A", "ownership": "created"}])
        );
        assert_eq!(report.to_json()["verifiedBy"], "reconnect");
        let none = CloseReport::default().with_closed_ids(Vec::new(), "reconnect");
        assert!(none.verified_by.is_none());
    }

    #[test]
    fn close_rights_stay_with_created_tabs_and_refusals_name_the_next_step() {
        let created: HashSet<String> = ["MINE".to_string()].into();
        assert!(tab_close_is_allowed(true, "MINE", &created));
        assert!(!tab_close_is_allowed(true, "ADOPTED", &created));
        assert!(!tab_close_is_allowed(true, "USER", &created));
        let adopted = refuse_unowned_tab_close_message(2, true, &TabOwner::User);
        assert!(adopted.contains("tab t2"), "{adopted}");
        assert!(adopted.contains("adopted"), "{adopted}");
        assert!(adopted.contains("`chrome-use close`"), "{adopted}");
        let foreign = refuse_unowned_tab_close_message(
            3,
            false,
            &TabOwner::Session {
                name: Some("other".into()),
                live: Some(true),
            },
        );
        assert!(foreign.contains("`chrome-use tab list`"), "{foreign}");
        assert!(
            foreign.contains("belongs to session other (live)"),
            "{foreign}"
        );
        assert!(foreign.contains("tab close t3 --force"), "{foreign}");
        assert!(adopted.contains("its owner, the user"), "{adopted}");
    }
}

#[cfg(test)]
mod relay_popup_tests {
    use super::{
        adopts_new_targets_by_diff, relay_chrome_tab_id, relay_popup_attach_verdict,
        relay_popup_candidate, relay_tab_opened_by_ours, relay_url_is_attachable,
        RelayPopupVerdict,
    };
    use serde_json::{json, Value};
    use std::collections::HashSet;

    /// The session's close list (created targets) after a pop-up's attach
    /// answer is applied, the way `adopt_relay_popup` applies it on both its
    /// "already tracked" and "newly attached" paths.
    fn close_list_after(resp: Value) -> HashSet<String> {
        let mut created: HashSet<String> = ["SRC".to_string()].into();
        if let RelayPopupVerdict::Confirmed(t) = relay_popup_attach_verdict(&resp, 77) {
            created.insert(t);
        }
        created
    }

    #[test]
    fn only_an_explicit_agent_popup_true_puts_a_popup_on_the_close_list() {
        let base = json!({ "attached": true, "chromeTabId": 77, "targetId": "POP" });
        let with = |v: Value| {
            let mut r = base.clone();
            r["agentPopup"] = v;
            r
        };
        let confirmed: HashSet<String> = ["SRC".to_string(), "POP".to_string()].into();
        let unchanged: HashSet<String> = ["SRC".to_string()].into();
        assert_eq!(close_list_after(with(json!(true))), confirmed);
        // false, missing, and non-bool keep the unconfirmed identity.
        assert_eq!(close_list_after(with(json!(false))), unchanged);
        assert_eq!(close_list_after(base.clone()), unchanged);
        assert_eq!(close_list_after(with(json!("true"))), unchanged);
        assert_eq!(close_list_after(with(json!(1))), unchanged);
        assert_eq!(close_list_after(with(Value::Null)), unchanged);
        assert_eq!(
            relay_popup_attach_verdict(&with(json!(false)), 77),
            RelayPopupVerdict::Unconfirmed
        );
        // Another tab, not attached, or no target id: never on the list.
        let mut other = with(json!(true));
        other["chromeTabId"] = json!(78);
        assert_eq!(close_list_after(other), unchanged);
        let mut detached = with(json!(true));
        detached["attached"] = json!(false);
        assert_eq!(close_list_after(detached), unchanged);
        let mut no_target = with(json!(true));
        no_target.as_object_mut().unwrap().remove("targetId");
        assert_eq!(close_list_after(no_target), unchanged);
    }

    #[test]
    fn a_target_that_merely_appeared_is_never_upgraded_over_the_relay() {
        // The target-list diff (which puts every new target on the close list)
        // runs only for a browser this daemon launched; over the relay, the
        // scoped list included, it does not run.
        assert!(adopts_new_targets_by_diff(true));
        assert!(!adopts_new_targets_by_diff(false));
    }

    const OURS: i64 = 344;
    const OUR_GROUP: i64 = 2124;

    /// Our source tab, in our group, in the background; the user's front tab.
    fn base() -> Vec<Value> {
        vec![
            json!({ "id": 326, "groupId": -1, "active": true,
                    "url": "https://example.com/?probe=helper-v2" }),
            json!({ "id": OURS, "groupId": OUR_GROUP, "active": false,
                    "url": "http://127.0.0.1:59080/popup-launch.html" }),
        ]
    }

    fn pick(extra: Vec<Value>) -> Option<i64> {
        let mut tabs = base();
        tabs.extend(extra);
        let before: HashSet<i64> = [326, OURS].into();
        let ours: HashSet<i64> = [OURS].into();
        relay_popup_candidate(&tabs, &before, &ours).map(|t| t["id"].as_i64().unwrap())
    }

    /// The chrome.tabs view recorded in #456: the pop-up our click opened is
    /// in our group, but Chrome names the FRONT tab as its openerTabId. No
    /// targetCreated and no attachedToTarget ever reached the daemon for it.
    #[test]
    fn a_popup_in_our_group_is_ours_even_when_chrome_names_the_front_tab_as_opener() {
        let popup = json!({ "id": 347, "groupId": OUR_GROUP, "openerTabId": 326,
                            "url": "http://127.0.0.1:59080/popup-busy.html" });
        assert_eq!(pick(vec![popup]), Some(347));
    }

    /// An ungrouped tab whose opener is ours (e.g. our tabs are the front tab
    /// and grouping failed, or a pop-up window) is ours.
    #[test]
    fn an_ungrouped_tab_opened_by_our_tab_is_ours() {
        let popup = json!({ "id": 500, "groupId": -1, "openerTabId": OURS, "url": "http://h/p" });
        assert_eq!(pick(vec![popup]), Some(500));
        let no_field = json!({ "id": 501, "openerTabId": OURS, "url": "http://h/p" });
        assert_eq!(pick(vec![no_field]), Some(501));
    }

    /// A session without a tab group: the extension names the tab whose page
    /// opened the pop-up. Chrome names the user's front tab, and puts the
    /// pop-up in that tab's group when it has one.
    #[test]
    fn a_source_the_extension_recorded_decides_alone() {
        let popup = |group: i64, opener: i64, source: i64| {
            json!({ "id": 347, "groupId": group, "openerTabId": opener, "sourceTabId": source,
                    "url": "http://h/p" })
        };
        assert_eq!(pick(vec![popup(-1, 326, OURS)]), Some(347));
        assert_eq!(pick(vec![popup(9999, 326, OURS)]), Some(347));
        // Opened by a tab of another session, whatever Chrome reports.
        assert_eq!(pick(vec![popup(-1, OURS, 999)]), None);
        assert_eq!(pick(vec![popup(OUR_GROUP, OURS, 999)]), None);

        let mut tabs = base();
        tabs.push(popup(9999, 326, OURS));
        let ours: HashSet<i64> = [OURS].into();
        assert!(relay_tab_opened_by_ours(&tabs, 347, &ours, true));
        let other: HashSet<i64> = [326].into();
        assert!(!relay_tab_opened_by_ours(&tabs, 347, &other, false));
    }

    /// Conflicting ownership: a tab in ANOTHER session's group whose opener is
    /// our tab. The foreign group is an explicit claim and wins — refuse.
    #[test]
    fn a_foreign_group_wins_over_an_opener_that_is_ours() {
        let contested = json!({ "id": 600, "groupId": 9999, "openerTabId": OURS,
                                "url": "http://h/other-session.html" });
        assert_eq!(pick(vec![contested]), None);
    }

    #[test]
    fn tabs_that_existed_before_the_click_are_never_picked() {
        let mut tabs = base();
        tabs.push(json!({ "id": 347, "groupId": OUR_GROUP, "url": "http://h/p" }));
        let before: HashSet<i64> = [326, OURS, 347].into();
        let ours: HashSet<i64> = [OURS].into();
        assert!(relay_popup_candidate(&tabs, &before, &ours).is_none());
    }

    /// The full negative chain at once: every way a new tab can belong to
    /// someone else. None of them is picked.
    #[test]
    fn no_tab_that_belongs_to_someone_else_is_picked() {
        let foreign = vec![
            // the user's: no group, opener is the user's front tab
            json!({ "id": 400, "groupId": -1, "openerTabId": 326, "url": "http://h/manual.html" }),
            // the user's: no group, no opener at all
            json!({ "id": 401, "url": "http://h/typed.html" }),
            // another session's: its own group, its own opener
            json!({ "id": 402, "groupId": 9999, "openerTabId": 326, "url": "http://h/b.html" }),
            // another session's group, but opener names our tab
            json!({ "id": 403, "groupId": 9999, "openerTabId": OURS, "url": "http://h/c.html" }),
            // another session's group, no opener
            json!({ "id": 404, "groupId": 8888, "url": "http://h/d.html" }),
            // no id at all
            json!({ "groupId": OUR_GROUP, "url": "http://h/e.html" }),
        ];
        assert_eq!(pick(foreign.clone()), None);
        // ...and with our real pop-up among them, exactly that one is picked.
        let mut mixed = foreign;
        mixed.push(json!({ "id": 700, "groupId": OUR_GROUP, "url": "http://h/popup-busy.html" }));
        assert_eq!(pick(mixed), Some(700));
    }

    /// Our tabs not grouped at all: a group-less candidate needs an opener of
    /// ours, and "no group" on both sides is not a shared group.
    #[test]
    fn ungrouped_tabs_do_not_share_a_group() {
        let tabs = vec![
            json!({ "id": OURS, "groupId": -1, "url": "http://h/src" }),
            json!({ "id": 800, "groupId": -1, "openerTabId": 326, "url": "http://h/user" }),
        ];
        let before: HashSet<i64> = [OURS].into();
        let ours: HashSet<i64> = [OURS].into();
        assert!(relay_popup_candidate(&tabs, &before, &ours).is_none());
    }

    #[test]
    fn blank_and_privileged_pages_are_not_attachable_yet() {
        assert!(relay_url_is_attachable(
            "http://127.0.0.1:59080/popup-busy.html"
        ));
        assert!(!relay_url_is_attachable("about:blank"));
        assert!(!relay_url_is_attachable(""));
        assert!(!relay_url_is_attachable("chrome://newtab/"));
    }

    #[test]
    fn relay_sessions_carry_their_chrome_tab_id() {
        assert_eq!(relay_chrome_tab_id("cb-tab-1655536344"), Some(1655536344));
        assert_eq!(relay_chrome_tab_id("8F3A..."), None);
        assert_eq!(relay_chrome_tab_id("cb-tab-"), None);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn blank_destination_keeps_the_original_session_tab() {
        assert!(!super::replace_connect_blank(true, true, "about:blank"));
        assert!(!super::replace_connect_blank(
            true,
            false,
            "https://example.com"
        ));
        assert!(super::replace_connect_blank(
            true,
            true,
            "https://example.com"
        ));
    }

    #[test]
    fn untracked_absence_requires_exact_authoritative_identity() {
        let good = serde_json::json!({"tabPresenceVersion":1,"targetId":"OLD","tabId":null,"presence":"unknown","listed":false});
        assert!(super::untracked_registry_absence(&good, "OLD"));
        for (field, value) in [
            ("targetId", serde_json::json!("OTHER")),
            ("tabPresenceVersion", serde_json::json!(2)),
            ("tabId", serde_json::json!(9)),
            ("presence", serde_json::json!("present")),
            ("listed", serde_json::json!(true)),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            assert!(!super::untracked_registry_absence(&bad, "OLD"));
            let mut missing = good.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(!super::untracked_registry_absence(&missing, "OLD"));
        }
    }

    #[test]
    fn foreground_conflict_warning_names_the_session_and_tab() {
        let w = foreground_conflict_warning("plugins-77", "Log in - OpenAI");
        assert!(w.contains("'plugins-77'"), "{w}");
        assert!(w.contains("Log in - OpenAI"), "{w}");
        assert!(w.contains("separate window"), "{w}");
        assert!(foreground_conflict_warning("x", "").contains("its tab"));
    }

    /// Activating over another session's front tab is refused by default. The
    /// error has to give the agent the move that actually helps (the click was
    /// delivered; wait and re-read) before the override, and must be
    /// recognisable so `tab adopt` can keep the adopt and report it.
    #[test]
    fn foreground_conflict_refusal_says_wait_and_never_offers_force() {
        let conflict = ForegroundConflict {
            owner: "ab-hn2".to_string(),
            title: "Checkout".to_string(),
        };
        let r = conflict.refusal();
        assert!(r.starts_with("foreground_in_use:"), "{r}");
        assert!(r.contains("'ab-hn2'"), "{r}");
        assert!(r.contains("Checkout"), "{r}");
        assert!(r.contains("reach a background tab"), "{r}");
        // Weak models ran the override the moment the error named it.
        assert!(r.contains("wait --text"), "{r}");
        assert!(!r.contains("--force"), "{r}");
        assert_eq!(
            conflict.warning(),
            foreground_conflict_warning("ab-hn2", "Checkout")
        );
    }

    use super::url_matches_adopt_spec;

    #[test]
    fn adopt_spec_matches_only_urls_that_contain_it() {
        let spec = "https://baijiahao.baidu.com/builder/theme/bjh/login";
        assert!(url_matches_adopt_spec(
            "https://baijiahao.baidu.com/builder/theme/bjh/login?redirect=x",
            spec
        ));
        assert!(url_matches_adopt_spec(
            "HTTPS://BAIJIAHAO.BAIDU.COM/builder/theme/bjh/login",
            spec
        ));
        assert!(!url_matches_adopt_spec(
            "https://www.xiaohongshu.com/",
            spec
        ));
        assert!(!url_matches_adopt_spec(
            "https://baijiahao.baidu.com/builder/rc/home",
            spec
        ));
        assert!(!url_matches_adopt_spec("https://anything/", "   "));
    }

    #[test]
    fn adopt_miss_reports_only_the_eligible_tab_count() {
        let miss =
            |reply| super::BrowserManager::adopt_target_from_reply("missing", &reply).unwrap_err();
        let legacy = json!({
            "targetId": null,
            "candidates": [
                {"url": "https://private.example/", "title": "First"},
                {"url": "https://private.example/", "title": "Second"}
            ],
            "profileEmail": "person@example.org",
            "profileId": "profile-123"
        });
        let current = miss(json!({"targetId": null, "candidateCount": 2}));
        assert!(current.contains("eligible tabs: 2"), "{current}");
        assert!(
            current.contains("attached tab") && current.contains("targetId"),
            "{current}"
        );
        assert!(
            current.contains("chrome-tab:<id>") && current.contains("tab list --all"),
            "{current}"
        );
        assert_eq!(miss(legacy.clone()), current);

        let mut mixed = legacy;
        mixed["candidateCount"] = json!(0);
        assert!(miss(mixed).contains("eligible tabs: 0"));
        let unknown = miss(json!({"targetId": null, "candidateCount": "unknown"}));
        assert!(unknown.contains("no open tab matching"), "{unknown}");
        assert!(!unknown.contains("eligible tabs:"), "{unknown}");
        let invalid = miss(json!({"targetId": "", "url": "https://missing.example/"}));
        assert!(invalid.contains("invalid targetId"), "{invalid}");
    }

    #[test]
    fn adopt_checks_the_offered_tab_without_printing_an_unrelated_url() {
        let reply = json!({"targetId": "T1", "url": "https://private.example/", "title": "Inbox"});
        let parse = |spec| super::BrowserManager::adopt_target_from_reply(spec, &reply);
        let error = parse("missing").unwrap_err();
        assert!(error.contains("does not match"), "{error}");
        assert!(
            !error.contains("private.example") && !error.contains("Inbox"),
            "{error}"
        );
        assert_eq!(parse("T1").unwrap().title, "Inbox");
        assert_eq!(parse(" T1 ").unwrap().target_id, "T1");
        assert_eq!(parse("PRIVATE.example").unwrap().target_id, "T1");
    }

    use super::to_ai_friendly_error;

    #[test]
    fn a_payload_sized_timeout_is_not_reported_as_a_dead_connection() {
        // 150KB into a rich editor ran out the daemon budget. The connection was
        // healthy; the command simply needed longer than we allowed. Telling the
        // caller to reconnect sent them after a stale service worker that was
        // not there (#301).
        let out = to_ai_friendly_error("CDP command timed out after 180s: Input.insertText");
        assert!(
            out.contains("size limit, not a dead connection"),
            "got: {out}"
        );
        assert!(out.contains("do NOT reconnect"), "got: {out}");
        assert!(
            !out.contains("stale relay/service-worker"),
            "must not send the caller after a stale worker: {out}"
        );

        // The command failing is not the page stopping: `withRelayTimeout` races
        // a timer against a `sendCommand` promise that was already dispatched,
        // and losing that race cancels nothing. The renderer was measured still
        // working ~14 minutes after the caller got this error, so a command sent
        // "right after the failure" lands on a busy tab (#315). Say so.
        assert!(
            out.contains("NOT cancelled"),
            "must say the insert keeps running: {out}"
        );

        // The old wording told the caller to split into back-to-back
        // `keyboard inserttext` calls — the exact thing #301 proved corrupts
        // text at every boundary, because a call returns on dispatch and not on
        // commit, and total length survives so a length check passes. If a
        // split is mentioned at all, the content check must be mentioned with
        // it; advising the split alone is the regression this pins.
        if out.contains("pieces") || out.contains("split") {
            assert!(
                out.contains("CONTENT"),
                "a split must be paired with a content comparison, not a length check: {out}"
            );
        }

        // An ordinary deadline alone cannot diagnose a lost connection.
        let other = to_ai_friendly_error("CDP command timed out after 30s: Runtime.evaluate");
        assert!(
            other.contains("does not establish a connection failure"),
            "got: {other}"
        );
        assert!(!other.contains("size limit"), "got: {other}");
    }

    /// A wait that reached its deadline must not be diagnosed either way.
    ///
    /// `poll_until_true` swallows a probe that timed out or errored and keeps
    /// polling, so this message is identical whether every probe answered or
    /// none did. The old generic branch asserted a stale relay and sent the
    /// caller to reconnect; a first version of this branch asserted the
    /// opposite ("the connection is fine"). Both claim more than the code can
    /// support, and the second is the more dangerous when the connection really
    /// has died.
    #[test]
    fn a_wait_whose_condition_never_held_is_not_a_dead_connection() {
        let out = to_ai_friendly_error("Wait timed out after 25000ms");

        // Must not diagnose a dead connection...
        assert!(
            !out.contains("stale relay/service-worker"),
            "must not blame the connection: {out}"
        );
        assert!(
            !out.contains("Reconnect with `connect`"),
            "must not send the caller to reconnect: {out}"
        );
        // ...and must not claim a healthy one either. Every probe may have
        // failed; this message cannot tell the difference.
        assert!(
            !out.contains("connection is fine"),
            "must not vouch for the connection: {out}"
        );
        assert!(
            out.contains("does not establish a connection failure"),
            "{out}"
        );

        // What is actually known, and where to look first.
        assert!(out.contains("not observed within the budget"), "{out}");
        assert!(out.contains("case-sensitive"), "{out}");
        assert!(
            out.contains("do not wait for a second confirmation"),
            "an already-visible answer is the answer: {out}"
        );

        // A genuine CDP/relay timeout keeps its own diagnosis.
        let relay = to_ai_friendly_error("CDP command timed out after 30s: Page.enable");
        assert!(
            relay.contains("tab select <targetId> --activate"),
            "{relay}"
        );
        assert!(!relay.contains("stale relay/service-worker"), "{relay}");
        assert!(!relay.contains("case-sensitive"), "{relay}");
    }

    use super::*;
    use tokio::time::sleep;

    #[tokio::test]
    async fn access_checks_end_only_a_definitively_blocked_wait() {
        let error = "debugger_access_denied: fixture".to_string();
        let result = wait_with_access_checks(
            std::future::pending(),
            || async { Err(error.clone()) },
            Duration::ZERO,
        )
        .await;
        assert_eq!(result, Err(error));
    }

    #[tokio::test]
    async fn lifecycle_completion_does_not_wait_for_an_access_probe() {
        let mut calls = 0;
        let result = wait_with_access_checks(
            async { Ok(()) },
            || {
                calls += 1;
                std::future::pending()
            },
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(calls, 0);
    }

    #[tokio::test]
    async fn successful_or_transient_checks_do_not_complete_the_lifecycle() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut signal = Some(tx);
        let mut calls = 0;
        let result = wait_with_access_checks(
            async {
                rx.await.unwrap();
                Err("original lifecycle error".to_string())
            },
            || {
                calls += 1;
                if calls == 3 {
                    let _ = signal.take().unwrap().send(());
                }
                let check = if calls == 2 {
                    Err("temporary transport failure".to_string())
                } else {
                    Ok(())
                };
                std::future::ready(check)
            },
            Duration::ZERO,
        )
        .await;
        assert_eq!(result, Err("original lifecycle error".to_string()));
        assert_eq!(calls, 3);
    }

    #[test]
    fn a_refused_ref_with_suggestions_gets_no_selector_hint() {
        let refused = "Ref e4 could not be resolved: no element with that role and name is on \
                       the page now.\n  try @e7 [button] \"Save now\"\nOr run `snapshot -i` to \
                       refresh the refs.";
        assert_eq!(to_ai_friendly_error(refused), refused);
    }

    /// #373: the cause hint must not send agents to a `--launch` profile
    /// (they abandoned the user's logged-in Chrome over it).
    #[test]
    fn foreign_frame_hint_does_not_suggest_relaunching() {
        let hint = foreign_frame_hint("");
        assert!(!hint.contains("--launch"), "{hint}");
        assert!(hint.contains("chrome-use attempts"), "{hint}");
    }

    #[test]
    fn foreign_frame_hint_names_the_extensions_the_relay_listed() {
        let ajax = "nhpjggchkhnlbgdfcbgpdpkifemomkpg";
        let other = "bpoadfkcbjbfhfodiogcnhhhpibjhbnh";
        let error = format!(
            "debugger_access_denied: ... Frames of other extensions open in this browser: \
             {ajax} (chrome://extensions/?id={ajax}), {other} (chrome://extensions/?id={other}); ..."
        );
        let names = |id: &str| (id == ajax).then(|| "Ajax Modifier".to_string());
        let hint = foreign_frame_hint_with(&error, names);
        assert!(
            hint.contains(&format!(
                "Possible blocking extensions: Ajax Modifier ({ajax}), {other}."
            )),
            "{hint}"
        );
        assert!(!hint.contains("password manager"), "{hint}");
        assert!(!hint.contains("Cause:"), "{hint}");
        assert!(hint.contains("not attributed to this tab"), "{hint}");

        let one = format!("x (chrome://extensions/?id={ajax}) y chrome://extensions/?id={ajax}");
        let hint = foreign_frame_hint_with(&one, names);
        assert!(
            hint.contains(&format!(
                "Possible blocking extensions: Ajax Modifier ({ajax})."
            )),
            "{hint}"
        );
    }

    fn denial_listing(ids: &[&str]) -> String {
        let listed: Vec<String> = ids
            .iter()
            .map(|id| format!("{id} (chrome://extensions/?id={id})"))
            .collect();
        format!(
            "debugger_access_denied: Chrome blocked debugger access. Frames of other extensions \
             open in this browser: {}; ... Original error: Cannot access a chrome-extension:// URL \
             of different extension",
            listed.join(", ")
        )
    }

    const ONE_PASSWORD: &str = "aeblfdkhhhdcdjpifhhbdiojplfjncoa";
    const BITWARDEN: &str = "nngceckbapebfimnlniiiahkandclblb";

    /// #872: 1Password's frame is named, and nobody is told to press Escape
    /// on a menu that is not there.
    #[test]
    fn a_listed_1password_frame_gets_its_own_fix() {
        let error = denial_listing(&[ONE_PASSWORD]);
        assert_eq!(listed_inline_menu_manager(&error), Some("1Password"));
        let hint = foreign_frame_hint_with(&error, |_| Some("1Password".to_string()));
        assert!(
            hint.contains(&format!("1Password ({ONE_PASSWORD})")),
            "{hint}"
        );
        assert!(hint.contains("Hide on this page"), "{hint}");
        assert!(!hint.contains("Escape to close"), "{hint}");
        assert!(!inline_menu_fix("1Password").contains("closes it with"));
    }

    #[test]
    fn a_listed_bitwarden_menu_keeps_the_escape_advice() {
        let error = denial_listing(&[BITWARDEN]);
        assert_eq!(listed_inline_menu_manager(&error), Some("Bitwarden"));
        let hint = foreign_frame_hint_with(&error, |_| None);
        assert!(hint.contains("Escape"), "{hint}");
        assert!(!hint.contains("1Password"), "{hint}");
    }

    #[test]
    fn several_listed_managers_name_none() {
        let both = denial_listing(&[BITWARDEN, ONE_PASSWORD]);
        assert_eq!(listed_inline_menu_manager(&both), None);
        assert_eq!(
            blocking_inline_menu_manager_with(&both, || vec!["Bitwarden"]),
            None
        );
        let other = denial_listing(&["nhpjggchkhnlbgdfcbgpdpkifemomkpg", ONE_PASSWORD]);
        assert_eq!(listed_inline_menu_manager(&other), Some("1Password"));
        // An unknown extension listed alone: the installed guess does not
        // override what the relay saw.
        let unknown = denial_listing(&["nhpjggchkhnlbgdfcbgpdpkifemomkpg"]);
        assert_eq!(
            blocking_inline_menu_manager_with(&unknown, || vec!["1Password"]),
            None
        );
    }

    #[test]
    fn an_unlisted_denial_falls_back_to_the_only_installed_manager() {
        let bare = "debugger_access_denied: Cannot access a chrome-extension:// URL of different extension";
        assert_eq!(
            blocking_inline_menu_manager_with(bare, || vec!["1Password"]),
            Some("1Password")
        );
        assert_eq!(
            blocking_inline_menu_manager_with(bare, || vec!["1Password", "Bitwarden"]),
            None
        );
        assert_eq!(blocking_inline_menu_manager_with(bare, Vec::new), None);
    }

    #[test]
    fn other_managers_get_a_named_fix_without_escape() {
        let fix = inline_menu_fix("LastPass");
        assert!(fix.contains("LastPass"), "{fix}");
        assert!(!fix.contains("Escape"), "{fix}");
        assert!(!MENU_COVERED_WINDOW.contains("Escape"));
    }

    #[test]
    fn extension_name_uses_numeric_versions() {
        let root = tempfile::tempdir().unwrap();
        for (version, name) in [
            ("9.0.0_0", "Old"),
            ("10.0.0_0", "New"),
            ("10.0.0_1", "Newest"),
        ] {
            let dir = root.path().join(version);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("manifest.json"), json!({"name": name}).to_string()).unwrap();
        }
        assert_eq!(extension_name_in(root.path()).as_deref(), Some("Newest"));
    }

    #[test]
    fn extension_name_resolves_a_localized_manifest_name() {
        let dir = tempfile::tempdir().unwrap();
        let version = dir.path().join("1.2.3_0");
        std::fs::create_dir_all(version.join("_locales/en")).unwrap();
        std::fs::write(
            version.join("manifest.json"),
            r#"{"name":"__MSG_brandName__","default_locale":"en"}"#,
        )
        .unwrap();
        std::fs::write(
            version.join("_locales/en/messages.json"),
            r#"{"brandname":{"message":"Immersive Translate"}}"#,
        )
        .unwrap();
        assert_eq!(
            extension_name_in(dir.path()).as_deref(),
            Some("Immersive Translate")
        );
        assert_eq!(extension_name_in(&dir.path().join("missing")), None);
    }

    #[test]
    fn live_group_ignores_ungrouped_tabs_and_errors() {
        assert_eq!(live_group(&Ok(json!({ "groupId": 7 }))), Some(7));
        assert_eq!(live_group(&Ok(json!({ "groupId": -1 }))), None);
        assert_eq!(live_group(&Err("x".to_string())), None);
    }

    #[test]
    fn group_color_matches_the_extension() {
        // Values from ab-connect's colorForName.
        assert_eq!(group_color("✦ piggo"), "pink");
        assert_eq!(group_color("✦ chrome-use"), "orange");
        assert_eq!(
            group_color("✦ a-really-long-project-name-1234567890"),
            "blue"
        );
        assert_eq!(group_color("✦ 中文项目"), "red");
    }

    #[test]
    fn debugger_restriction_is_not_a_stale_target_retry() {
        let raw = "Cannot access a chrome-extension:// URL of different extension";
        let friendly = to_ai_friendly_error(raw);
        assert!(friendly.starts_with("debugger_access_denied:"));
        assert!(!is_stale_target_error(&friendly));
        assert_eq!(to_ai_friendly_error(&friendly), friendly);
        let unknown = format!("action_outcome_unknown: original {raw}");
        assert_eq!(to_ai_friendly_error(&unknown), unknown);
    }

    #[test]
    fn relay_primary_navigation_reads_final_metadata_but_recovery_does_not() {
        let mut payload = json!({
            "frameId": "",
            "relayFallback": {
                "method": "browser-level chrome.tabs.update",
                "url": "https://example.com/before-redirect",
                "recovered": false
            }
        });
        let primary: PageNavigateResult = serde_json::from_value(payload.clone()).unwrap();
        assert!(primary.recovery_metadata().is_none());

        payload["relayFallback"]["recovered"] = json!(true);
        let recovery: PageNavigateResult = serde_json::from_value(payload.clone()).unwrap();
        assert!(recovery.recovery_metadata().is_some());

        payload["relayFallback"]
            .as_object_mut()
            .unwrap()
            .remove("recovered");
        let legacy: PageNavigateResult = serde_json::from_value(payload).unwrap();
        assert!(legacy.recovery_metadata().is_some());
    }

    #[test]
    fn test_format_tab_id() {
        assert_eq!(format_tab_id(1), "t1");
        assert_eq!(format_tab_id(42), "t42");
    }

    #[test]
    fn owned_tab_cleanup_fits_inside_the_shutdown_grace_period() {
        // The #192 leak was exactly this relationship being inverted: cleanup
        // needed longer than `session stop` was willing to wait, so the daemon
        // was SIGKILLed mid-cleanup and its tabs survived. Whoever tunes either
        // constant next has to keep cleanup strictly the shorter of the two.
        assert!(
            OWNED_TAB_CLEANUP_BUDGET < crate::connection::DAEMON_SHUTDOWN_GRACE,
            "tab cleanup ({:?}) must finish before SIGKILL at {:?}",
            OWNED_TAB_CLEANUP_BUDGET,
            crate::connection::DAEMON_SHUTDOWN_GRACE,
        );
    }

    #[test]
    fn liveness_responded_is_alive_for_both_kinds() {
        assert!(connection_alive_from_probe(LivenessProbe::Responded, true));
        assert!(connection_alive_from_probe(LivenessProbe::Responded, false));
    }

    #[test]
    fn liveness_transport_error_is_dead_for_both_kinds() {
        // A closed/reset WebSocket is a genuine death — reconnect in both cases.
        assert!(!connection_alive_from_probe(
            LivenessProbe::TransportError,
            true
        ));
        assert!(!connection_alive_from_probe(
            LivenessProbe::TransportError,
            false
        ));
    }

    #[test]
    fn liveness_timeout_keeps_external_attach_alive() {
        // Regression guard for the remote-debugging consent storm: a timed-out
        // probe must NOT tear down an externally-attached browser, otherwise the
        // daemon reconnects and re-pops Chrome's "Allow remote debugging?" modal
        // on every command (endless prompts + browser freeze).
        assert!(connection_alive_from_probe(LivenessProbe::TimedOut, true));
    }

    #[test]
    fn liveness_timeout_marks_launched_browser_dead() {
        // A browser we launched that stops responding is a real problem worth a
        // reconnect (and has no consent modal to worry about).
        assert!(!connection_alive_from_probe(LivenessProbe::TimedOut, false));
    }

    #[test]
    fn test_parse_tab_ref_id() {
        assert_eq!(TabRef::parse("t1"), Ok(TabRef::Id(1)));
        assert_eq!(TabRef::parse("t42"), Ok(TabRef::Id(42)));
        assert_eq!(TabRef::parse("T7"), Ok(TabRef::Id(7)));
    }

    #[test]
    fn test_parse_tab_ref_label() {
        assert_eq!(TabRef::parse("docs"), Ok(TabRef::Label("docs".to_string())));
        assert_eq!(
            TabRef::parse("app-2"),
            Ok(TabRef::Label("app-2".to_string()))
        );
        assert_eq!(
            TabRef::parse("my_tab"),
            Ok(TabRef::Label("my_tab".to_string()))
        );
    }

    #[test]
    fn test_parse_tab_ref_rejects_bare_integer() {
        let err = TabRef::parse("2").unwrap_err();
        assert!(
            err.contains("positional integers are not accepted"),
            "error should teach the user to use `t<N>`: {}",
            err
        );
        assert!(err.contains("t2"));
    }

    #[test]
    fn a_bare_zero_suggests_t1_not_t0() {
        let err = TabRef::parse("0").unwrap_err();
        assert!(err.contains("`t1`") && !err.contains("`t0`"), "{err}");
    }

    #[test]
    fn a_position_maps_to_the_stable_id_in_list_order() {
        let page = |tab_id: u32| PageInfo {
            tab_id,
            label: None,
            target_id: format!("target-{tab_id}"),
            session_id: format!("session-{tab_id}"),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        };
        // Ids are not positions: t1 was closed, t2 and t5 remain.
        let pages = vec![page(2), page(5)];
        assert_eq!(tab_id_at_position_in(&pages, "0"), Some(Ok(2)));
        assert_eq!(tab_id_at_position_in(&pages, "1"), Some(Ok(5)));
        let err = tab_id_at_position_in(&pages, "2").unwrap().unwrap_err();
        assert!(err.contains("2 tab(s) (t2, t5)"), "{err}");
        // Not a position: left to the id / label parser.
        assert_eq!(tab_id_at_position_in(&pages, "t1"), None);
        assert_eq!(tab_id_at_position_in(&pages, "docs"), None);
        assert_eq!(tab_id_at_position_in(&pages, ""), None);
        assert!(tab_id_at_position_in(&pages, "99999999999999999999")
            .unwrap()
            .is_err());
    }

    #[test]
    fn test_parse_tab_ref_rejects_empty() {
        assert!(TabRef::parse("").is_err());
        assert!(TabRef::parse("   ").is_err());
    }

    #[test]
    fn test_parse_tab_ref_rejects_zero() {
        let err = TabRef::parse("t0").unwrap_err();
        assert!(err.contains("start at t1"));
    }

    #[test]
    fn test_parse_tab_ref_rejects_invalid_label() {
        assert!(TabRef::parse("2docs").is_err());
        assert!(TabRef::parse("-docs").is_err());
        assert!(TabRef::parse("docs!").is_err());
        assert!(TabRef::parse("docs space").is_err());
    }

    #[test]
    fn test_is_valid_label() {
        assert!(is_valid_label("docs"));
        assert!(is_valid_label("Docs"));
        assert!(is_valid_label("app-2"));
        assert!(is_valid_label("my_tab"));
        assert!(!is_valid_label(""));
        assert!(!is_valid_label("2docs"));
        assert!(!is_valid_label("-docs"));
        assert!(!is_valid_label("docs!"));
    }

    #[test]
    fn test_dedicated_window_enabled() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_DEDICATED_WINDOW"]);

        guard.remove("AGENT_BROWSER_DEDICATED_WINDOW");
        assert!(
            !dedicated_window_enabled(),
            "unset → the user's window is the default"
        );

        for on in ["1", "true", "on", "dedicated", " dedicated "] {
            guard.set("AGENT_BROWSER_DEDICATED_WINDOW", on);
            assert!(dedicated_window_enabled(), "{on:?} should opt in");
        }

        for off in ["", "0", "false", "off", "user", "shared", "current"] {
            guard.set("AGENT_BROWSER_DEDICATED_WINDOW", off);
            assert!(!dedicated_window_enabled(), "{off:?} should stay shared");
        }
    }

    #[test]
    fn test_no_tab_group_enabled() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_NO_TAB_GROUP"]);
        guard.remove("AGENT_BROWSER_NO_TAB_GROUP");
        assert!(!no_tab_group_enabled(), "unset → a group per project");
        for (value, on) in [("1", true), (" true ", true), ("0", false), ("", false)] {
            guard.set("AGENT_BROWSER_NO_TAB_GROUP", value);
            assert_eq!(no_tab_group_enabled(), on, "{value:?}");
        }
    }

    #[test]
    fn test_should_track_popup_target_with_empty_url() {
        let target = TargetInfo {
            target_id: "popup-1".to_string(),
            target_type: "page".to_string(),
            title: String::new(),
            url: String::new(),
            attached: None,
            browser_context_id: None,
            opener_id: None,
        };

        assert!(should_track_target(&target));
    }

    #[test]
    fn test_should_not_track_internal_chrome_target() {
        let target = TargetInfo {
            target_id: "chrome-tab".to_string(),
            target_type: "page".to_string(),
            title: "New Tab".to_string(),
            url: "chrome://newtab/".to_string(),
            attached: None,
            browser_context_id: None,
            opener_id: None,
        };

        assert!(!should_track_target(&target));
    }

    #[test]
    fn test_update_page_target_info_in_pages_updates_existing_page() {
        let mut pages = vec![PageInfo {
            tab_id: 1,
            label: None,
            target_id: "popup-1".to_string(),
            session_id: "session-1".to_string(),
            url: String::new(),
            title: String::new(),
            target_type: "page".to_string(),
        }];
        let target = TargetInfo {
            target_id: "popup-1".to_string(),
            target_type: "page".to_string(),
            title: "Popup".to_string(),
            url: "https://example.com/popup".to_string(),
            attached: None,
            browser_context_id: None,
            opener_id: None,
        };

        assert!(update_page_target_info_in_pages(&mut pages, &target));
        assert_eq!(pages[0].url, "https://example.com/popup");
        assert_eq!(pages[0].title, "Popup");
    }

    #[test]
    fn test_active_page_index_after_removal_shifts_when_earlier_tab_is_removed() {
        assert_eq!(active_page_index_after_removal(2, 0, 3), 1);
    }

    #[test]
    fn test_active_page_index_after_removal_keeps_same_slot_when_later_tab_is_removed() {
        assert_eq!(active_page_index_after_removal(1, 2, 3), 1);
    }

    #[test]
    fn test_active_page_index_after_removal_clamps_when_active_last_tab_is_removed() {
        assert_eq!(active_page_index_after_removal(3, 3, 3), 2);
    }

    #[test]
    fn test_active_page_index_after_removal_resets_when_last_page_disappears() {
        assert_eq!(active_page_index_after_removal(0, 0, 0), 0);
    }

    #[test]
    fn stale_target_error_matches_relay_signatures() {
        // The exact relay error `open` must recover from (issue #35), as wrapped
        // by send_command's `CDP error (Page.navigate): …` prefix.
        assert!(is_stale_target_error(
            "CDP error (Page.navigate): stale sessionId cb-tab-1655244623 for Page.navigate: \
             its tab is gone (closed, navigated across processes, or lost after an extension \
             restart). Re-attach by re-opening your target URL before retrying."
        ));
        assert!(is_stale_target_error(
            "unknown sessionId cb-tab-7 for Page.navigate"
        ));
        assert!(is_stale_target_error("no attached tab for Page.navigate"));
        assert!(is_stale_target_error(BOUND_TAB_GONE));
    }

    #[test]
    fn stale_target_error_ignores_unrelated_failures() {
        // A genuine navigation failure (bad URL, DNS, blocked) must NOT trigger
        // the open-a-fresh-tab recovery — that would mask the real error.
        assert!(!is_stale_target_error(
            "Navigation failed: net::ERR_NAME_NOT_RESOLVED"
        ));
        assert!(!is_stale_target_error(
            "CDP command timed out: Page.navigate"
        ));
    }

    #[test]
    fn command_timeout_matches_navigate_timeout() {
        // The #126 signature: the navigate CDP command ran to its full budget.
        assert!(is_command_timeout_error(
            "CDP command timed out: Page.navigate"
        ));
        assert!(is_command_timeout_error(
            "CDP command timed out: Runtime.evaluate"
        ));
        // A genuine navigation failure is NOT a command timeout.
        assert!(!is_command_timeout_error(
            "Navigation failed: net::ERR_NAME_NOT_RESOLVED"
        ));
    }

    fn tree(loader: &str, url: &str) -> Value {
        json!({ "frameTree": { "frame": { "id": "F", "loaderId": loader, "url": url } } })
    }

    fn progress(rs: &str, url: &str, pending: &[&str]) -> Value {
        json!({ "readyState": rs, "url": url, "pending": pending, "pendingTotal": pending.len() })
    }

    /// Drive the real decision with a mocked wait result and mocked probes.
    async fn decide(
        elapsed_ms: u64,
        wait_error: &str,
        probe: Result<Value, String>,
        frame_tree: Result<Value, String>,
    ) -> Result<NavigationContinued, String> {
        decide_with(elapsed_ms, wait_error, None, probe, frame_tree).await
    }

    async fn decide_with(
        elapsed_ms: u64,
        wait_error: &str,
        commit_event: Option<String>,
        probe: Result<Value, String>,
        frame_tree: Result<Value, String>,
    ) -> Result<NavigationContinued, String> {
        resolve_incomplete_navigation(
            "https://a.example/start",
            WaitUntil::Load,
            25_000,
            elapsed_ms,
            wait_error,
            Some("L-NAV"),
            commit_event,
            async move { probe },
            async move { frame_tree },
        )
        .await
    }

    /// #502 review: a cross-site redirect commits on another host. Commit is
    /// read from this navigation's loader, not from host equality.
    #[tokio::test]
    async fn cross_site_redirect_counts_as_committed_by_loader() {
        let err = decide(
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Ok(progress("loading", "https://b.example/landing", &[])),
            Ok(tree("L-NAV", "https://b.example/landing")),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("This navigation committed; the tab is on https://b.example/landing"),
            "{err}"
        );
        assert_eq!(to_ai_friendly_error(&err), err);
        assert!(!err.contains("Operation timed out"));
    }

    /// #502 review: on the same host the previous document does not prove
    /// the new navigation committed, even when that document is complete:
    /// that must not read as a usable page.
    #[tokio::test]
    async fn same_host_old_document_is_not_committed_and_not_usable() {
        let err = decide(
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Ok(progress("complete", "https://a.example/old", &[])),
            Ok(tree("L-OLD", "https://a.example/old")),
        )
        .await
        .unwrap_err();
        assert!(err.contains("has not committed"), "{err}");
        assert!(err.contains("https://a.example/old"), "{err}");
    }

    /// #502 review: the wait can end at once ("Event stream closed"). The
    /// error reports the real elapsed time and the real error; 25s is only
    /// named as the upper limit.
    #[tokio::test]
    async fn an_immediate_wait_failure_reports_the_real_elapsed_time() {
        let err = decide(
            3,
            "Event stream closed",
            Ok(progress("loading", "https://a.example/start", &[])),
            Ok(tree("L-NAV", "https://a.example/start")),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("after 0.0s (upper limit 25.0s): Event stream closed"),
            "{err}"
        );
        assert!(!err.contains("within 25"), "{err}");
    }

    /// #502 review: a probe that never answers is reported as that, with no
    /// cause invented for it, and commit stays unknown without a frame tree.
    #[tokio::test]
    async fn an_unanswered_probe_leaves_the_cause_unknown() {
        let err = resolve_incomplete_navigation(
            "https://a.example/start",
            WaitUntil::Load,
            25_000,
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Some("L-NAV"),
            None,
            std::future::pending::<Result<Value, String>>(),
            std::future::pending::<Result<Value, String>>(),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("did not answer a readiness check within 5.0s; the cause is unknown"),
            "{err}"
        );
        assert!(
            err.contains("Whether this navigation committed is unknown."),
            "{err}"
        );
        assert!(!err.contains("main thread"), "{err}");
        assert!(!err.contains("renderer is still starting"), "{err}");
    }

    /// #502 review: references with no Resource Timing record are only
    /// candidates (a cleared or full buffer, a finished resource); a slow
    /// async script does not block the parser. Neither mechanism is claimed.
    #[tokio::test]
    async fn missing_timing_records_are_candidates_not_a_mechanism() {
        let err = decide(
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Ok(progress(
                "loading",
                "https://a.example/start",
                &[
                    "script (async) https://cdn.example/slow.js",
                    "image https://a.example/x.png",
                ],
            )),
            Ok(tree("L-NAV", "https://a.example/start")),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("may still be loading, or their record is missing"),
            "{err}"
        );
        assert!(
            err.contains("script (async) https://cdn.example/slow.js"),
            "{err}"
        );
        assert!(!err.contains("blocks the parser"), "{err}");
        assert!(!err.contains("Still loading:"), "{err}");

        let ok = decide(
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Ok(progress(
                "interactive",
                "https://a.example/start",
                &["image https://a.example/x.png"],
            )),
            Ok(tree("L-NAV", "https://a.example/start")),
        )
        .await
        .unwrap();
        assert!(ok.commit_verified, "{ok:?}");
        let ok = ok.warning;
        assert!(
            ok.contains("this navigation committed and its DOM is ready (interactive)"),
            "{ok}"
        );
        assert!(ok.contains("no Resource Timing record"), "{ok}");
    }

    /// A ready DOM whose commit cannot be confirmed (the frame tree failed)
    /// and that shows nothing (no body content reported) is not reported as
    /// a usable page.
    #[tokio::test]
    async fn a_ready_dom_without_commit_evidence_is_not_success() {
        let err = decide(
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Ok(progress("complete", "https://a.example/start", &[])),
            Err("Page.getFrameTree failed".into()),
        )
        .await
        .unwrap_err();
        assert!(err.contains("Whether this navigation committed is unknown; the tab reports https://a.example/start"), "{err}");
    }

    fn frame_navigated(session: &str, loader: &str, url: &str) -> CdpEvent {
        cdp_event(
            "Page.frameNavigated",
            session,
            json!({ "frame": { "id": "F", "loaderId": loader, "url": url } }),
        )
    }

    /// #502 review: only a main-frame commit carrying this navigation's own
    /// loader id is evidence. B's commit (an old page's timer, a reload of
    /// the same URL) is ignored whatever its URL, and the relay's synthetic
    /// loader links nothing.
    #[test]
    fn only_this_navigations_loader_counts_as_its_commit() {
        let (tx, _) = broadcast::channel(16);
        let mut rx = tx.subscribe();
        tx.send(frame_navigated("S", "L-B", "https://a.example/start"))
            .unwrap();
        assert_eq!(main_frame_commit(&mut rx, "S", Some("L-A")), None);

        let mut rx = tx.subscribe();
        tx.send(frame_navigated("S", "L-B", "https://b.example/"))
            .unwrap();
        tx.send(frame_navigated("S", "L-A", "https://a.example/landing"))
            .unwrap();
        assert_eq!(
            main_frame_commit(&mut rx, "S", Some("L-A")).as_deref(),
            Some("https://a.example/landing")
        );

        for loader in [None, Some(SYNTHETIC_LOADER), Some("")] {
            let mut rx = tx.subscribe();
            tx.send(frame_navigated("S", SYNTHETIC_LOADER, "https://a.example/"))
                .unwrap();
            assert_eq!(main_frame_commit(&mut rx, "S", loader), None, "{loader:?}");
        }
    }

    /// #502 review counter-example: A never commits, B commits on its own and
    /// is ready. B's ready page must not be reported as A's success.
    #[tokio::test]
    async fn another_navigations_commit_is_not_this_ones_success() {
        let err = decide_with(
            25_000,
            "Timeout waiting for Page.loadEventFired",
            None, // B's event carries L-B, so main_frame_commit yields nothing
            Ok(progress("complete", "https://b.example/", &[])),
            Ok(tree("L-B", "https://b.example/")),
        )
        .await
        .unwrap_err();
        assert!(!err.contains("This navigation committed"), "{err}");
        assert!(err.contains("has not committed"), "{err}");
        assert!(err.contains("https://b.example/"), "{err}");
    }

    /// Over the relay the loader id is synthetic: there is no evidence either
    /// way, so a ready but empty page is reported as "commit unknown" with
    /// its real URL, not as success and not as "not committed".
    #[tokio::test]
    async fn the_relays_synthetic_loader_leaves_the_commit_unknown() {
        let err = resolve_incomplete_navigation(
            "http://127.0.0.1/slow.html",
            WaitUntil::Load,
            25_000,
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Some(SYNTHETIC_LOADER),
            None,
            async { Ok(progress("interactive", "http://127.0.0.1/slow.html", &[])) },
            async { Ok(tree("L-REAL", "http://127.0.0.1/slow.html")) },
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("Whether this navigation committed is unknown; the tab reports http://127.0.0.1/slow.html"),
            "{err}"
        );
    }

    /// A probe answer with what the document shows.
    fn shown(rs: &str, url: &str, text: u64, visible: u64, pending: &[&str]) -> Value {
        let mut v = progress(rs, url, pending);
        v["hasBody"] = json!(true);
        v["textChars"] = json!(text);
        v["visibleElements"] = json!(visible);
        v
    }

    /// Option C: what counts as "clearly usable". All of: parsed, a real
    /// address, a body showing text or a content-bearing element.
    #[test]
    fn a_page_is_usable_only_when_parsed_real_and_showing_content() {
        let p = |v: Value| LoadProgress::from_value(&v);
        let ok = "https://a.example/x";
        for usable in [
            shown("interactive", ok, 12, 0, &[]),
            shown("complete", ok, 0, 1, &[]),
        ] {
            assert_eq!(p(usable.clone()).unusable_reason(), None, "{usable}");
        }
        let cases = [
            (shown("loading", ok, 500, 9, &[]), "still \"loading\""),
            (shown("", ok, 500, 9, &[]), "still \"unknown\""),
            (shown("complete", "about:blank", 5, 0, &[]), "about:blank"),
            (shown("complete", "about:srcdoc", 5, 0, &[]), "about:srcdoc"),
            (shown("complete", "", 5, 0, &[]), "no address"),
            (
                shown("complete", "chrome-error://chromewebdata/", 80, 1, &[]),
                "chrome-error://chromewebdata/",
            ),
            (progress("complete", ok, &[]), "no body"),
            (
                shown("interactive", ok, 0, 0, &[]),
                "no text and no visible content",
            ),
        ];
        for (v, why) in cases {
            let reason = p(v.clone()).unusable_reason();
            assert!(
                reason.as_deref().is_some_and(|r| r.contains(why)),
                "{v}: {reason:?}"
            );
        }
        let mut error_page = p(shown("complete", ok, 80, 1, &[]));
        error_page.unreachable_url = Some("https://down.example/".into());
        assert!(error_page
            .unusable_reason()
            .is_some_and(|r| r.contains("error page for https://down.example/")));
    }

    async fn decide_relay(
        target: &str,
        probe: Result<Value, String>,
        frame_tree: Result<Value, String>,
    ) -> Result<NavigationContinued, String> {
        resolve_incomplete_navigation(
            target,
            WaitUntil::Load,
            25_000,
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Some(SYNTHETIC_LOADER),
            None,
            async move { probe },
            async move { frame_tree },
        )
        .await
    }

    /// Option C (a): over the relay nothing ties the page to this request,
    /// but it is clearly usable: success, `commit` unverified, and a warning
    /// that says the load event never arrived, that the page could not be
    /// confirmed as this request's, the real URL and readyState, and the
    /// still-loading resources only as candidates.
    #[tokio::test]
    async fn a_usable_page_without_commit_evidence_is_success_unverified() {
        let target = "http://127.0.0.1/slow.html";
        let ok = decide_relay(
            target,
            Ok(shown(
                "interactive",
                target,
                40,
                0,
                &["image http://127.0.0.1/slow.png"],
            )),
            Ok(tree("L-REAL", target)),
        )
        .await
        .unwrap();
        assert!(!ok.commit_verified);
        let w = &ok.warning;
        assert!(w.contains("`load` had not arrived"), "{w}");
        assert!(w.contains("after 25.0s"), "{w}");
        assert!(
            w.contains("could not be confirmed that the page in the tab came from this request"),
            "{w}"
        );
        assert!(w.contains("commit: unverified"), "{w}");
        assert!(w.contains(&format!("The tab is on {target};")), "{w}");
        assert!(w.contains("readyState is \"interactive\""), "{w}");
        assert!(
            w.contains("may still be loading, or their record is missing"),
            "{w}"
        );
        assert!(w.contains("image http://127.0.0.1/slow.png"), "{w}");
        assert!(!w.contains("this navigation committed"), "{w}");

        // The frame tree failing leaves the commit just as unknown.
        let ok = decide_relay(
            target,
            Ok(shown("complete", target, 3, 0, &[])),
            Err("Page.getFrameTree failed".into()),
        )
        .await
        .unwrap();
        assert!(!ok.commit_verified);
    }

    /// Option C (d): navigation B committed while A was pending, and B's page
    /// is usable. It is reported as usable but unverified, with B's real URL
    /// named as not the requested one; never "this navigation committed".
    #[tokio::test]
    async fn another_navigations_usable_page_is_unverified_and_named() {
        let ok = decide_relay(
            "https://a.example/start",
            Ok(shown("complete", "https://b.example/other", 20, 2, &[])),
            Ok(tree("L-B", "https://b.example/other")),
        )
        .await
        .unwrap();
        assert!(!ok.commit_verified);
        let w = &ok.warning;
        assert!(
            w.contains(
                "The tab is on https://b.example/other, not the requested \
                 https://a.example/start"
            ),
            "{w}"
        );
        assert!(!w.contains("this navigation committed"), "{w}");
        assert!(!w.contains("This navigation committed"), "{w}");
    }

    /// Option C (b): with no commit evidence, a page that is not clearly
    /// usable stays a non-retryable `navigation_commit_unknown` error that
    /// names the real URL, readyState and why it is not usable.
    #[tokio::test]
    async fn an_unusable_page_without_commit_evidence_is_still_an_error() {
        let target = "https://a.example/start";
        let cases: Vec<(Value, Value, &str)> = vec![
            (
                shown("loading", target, 0, 0, &[]),
                tree("L", target),
                "readyState \"loading\"",
            ),
            (
                shown("complete", "about:blank", 0, 0, &[]),
                tree("L", "about:blank"),
                "the tab shows about:blank",
            ),
            (
                shown("interactive", target, 0, 0, &[]),
                tree("L", target),
                "no text and no visible content",
            ),
            (
                shown("complete", "chrome-error://chromewebdata/", 90, 1, &[]),
                json!({ "frameTree": { "frame": { "id": "F", "loaderId": "L",
                    "url": target, "unreachableUrl": target } } }),
                "error page for https://a.example/start",
            ),
        ];
        for (probe, frame_tree, why) in cases {
            let err = decide_relay(target, Ok(probe), Ok(frame_tree))
                .await
                .unwrap_err();
            assert!(err.starts_with("navigation_incomplete:"), "{err}");
            assert!(
                err.contains("Whether this navigation committed is unknown"),
                "{err}"
            );
            assert!(err.contains(why), "{why}: {err}");
            let m = crate::error_envelope::classify_error(&err);
            assert_eq!(m.code, "navigation_commit_unknown", "{err}");
            assert!(!m.retryable, "{err}");
        }

        // A probe that fails or never answers is not usable either.
        let err = decide_relay(
            target,
            Err("Runtime.evaluate failed".into()),
            Ok(tree("L", target)),
        )
        .await
        .unwrap_err();
        assert!(err.contains("did not answer a readiness check"), "{err}");
        let err = resolve_incomplete_navigation(
            target,
            WaitUntil::Load,
            25_000,
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Some(SYNTHETIC_LOADER),
            None,
            std::future::pending::<Result<Value, String>>(),
            async { Ok(tree("L", target)) },
        )
        .await
        .unwrap_err();
        assert!(err.contains("did not answer a readiness check"), "{err}");
    }

    /// Option C applies only where the commit is unknown. Over direct CDP the
    /// frame showing another navigation's loader disproves this one's commit:
    /// that usable page is an error, never A's success. A proven commit
    /// keeps #511's behaviour: success once the DOM is ready.
    #[tokio::test]
    async fn proven_and_disproven_commits_keep_their_behaviour() {
        let err = decide(
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Ok(shown("complete", "https://b.example/", 50, 3, &[])),
            Ok(tree("L-B", "https://b.example/")),
        )
        .await
        .unwrap_err();
        assert!(err.contains("has not committed"), "{err}");
        assert_eq!(
            crate::error_envelope::classify_error(&err).code,
            "navigation_incomplete"
        );

        let ok = decide(
            25_000,
            "Timeout waiting for Page.loadEventFired",
            Ok(progress("interactive", "https://a.example/start", &[])),
            Ok(tree("L-NAV", "https://a.example/start")),
        )
        .await
        .unwrap();
        assert!(ok.commit_verified);
        assert!(!ok.warning.contains("unverified"), "{ok:?}");
    }

    /// Any main-frame commit of this session, whatever its loader, means the
    /// previous document may be gone; none means it is still there; a lagged
    /// receiver proves nothing (previous_loader evidence after a
    /// `Page.navigate` timeout).
    #[test]
    fn previous_loader_evidence_needs_no_main_frame_commit_since_the_open() {
        let (tx, _) = broadcast::channel(4);
        let mut rx = tx.subscribe();
        assert_eq!(main_frame_commit_seen(&mut rx, "S"), Some(false));
        let mut child = frame_navigated("S", "L-X", "https://a.example/ad");
        child.params["frame"]["parentId"] = json!("F");
        tx.send(child).unwrap();
        tx.send(frame_navigated("OTHER", "L-Y", "https://b.example/"))
            .unwrap();
        assert_eq!(main_frame_commit_seen(&mut rx, "S"), Some(false));
        tx.send(frame_navigated("S", "L-B", "https://b.example/"))
            .unwrap();
        assert_eq!(main_frame_commit_seen(&mut rx, "S"), Some(true));
        for _ in 0..6 {
            tx.send(frame_navigated("OTHER", "L", "https://c.example/"))
                .unwrap();
        }
        assert_eq!(main_frame_commit_seen(&mut rx, "S"), None);
    }

    /// Direct CDP, `Page.navigate` timed out (no loader of its own): a frame
    /// still holding the loader it had before the open is provably the
    /// previous document, so even a usable page is an error, never option
    /// C. A different loader leaves the commit unknown, and option C applies.
    #[tokio::test]
    async fn a_frame_still_on_the_previous_loader_is_never_option_c() {
        let decide_prev = |frame_loader: &'static str, previous: Option<&'static str>| async move {
            resolve_incomplete_navigation_after(
                "https://a.example/new",
                WaitUntil::Load,
                30_000,
                30_000,
                "CDP command timed out: Page.navigate",
                None,
                previous,
                None,
                async { Ok(shown("complete", "https://a.example/old", 30, 1, &[])) },
                async move { Ok(tree(frame_loader, "https://a.example/old")) },
            )
            .await
        };
        let err = decide_prev("L-OLD", Some("L-OLD")).await.unwrap_err();
        assert!(
            err.contains("the page is still the previous document (https://a.example/old)"),
            "{err}"
        );
        assert!(!err.contains("unverified"), "{err}");
        let m = crate::error_envelope::classify_error(&err);
        assert_eq!(m.code, "navigation_incomplete", "{err}");
        assert!(!m.retryable);

        // Another loader, or no pre-navigation loader (the relay): unknown.
        for (frame, previous) in [("L-NEW", Some("L-OLD")), ("L-OLD", None)] {
            let ok = decide_prev(frame, previous).await.unwrap();
            assert!(!ok.commit_verified, "{frame} {previous:?}");
            assert!(
                ok.warning
                    .contains("not the requested https://a.example/new"),
                "{}",
                ok.warning
            );
        }
    }

    /// The #373 guard: a denial from either probe is returned as itself,
    /// never turned into a usable page or a `navigation_incomplete:` error.
    #[tokio::test]
    async fn a_denied_probe_is_returned_as_the_denial() {
        let denial = "debugger_access_denied: Cannot access a chrome-extension:// URL of \
                      different extension";
        let target = "https://a.example/start";
        let err = decide_relay(target, Err(denial.into()), Ok(tree("L", target)))
            .await
            .unwrap_err();
        assert_eq!(err, denial);
        let err = decide_relay(
            target,
            Ok(shown("complete", target, 9, 0, &[])),
            Err(denial.into()),
        )
        .await
        .unwrap_err();
        assert_eq!(err, denial);
    }

    #[test]
    fn long_pending_urls_keep_their_ends() {
        let long = format!("script https://x.example/{}/end.js", "a".repeat(400));
        let t = truncate_middle(&long, 160);
        assert_eq!(t.chars().count(), 160);
        assert!(t.starts_with("script https://x.example/"));
        assert!(t.ends_with("/end.js"));
    }

    #[test]
    fn a_user_tab_taken_with_adopt_is_not_an_own_tab_for_popup_picking() {
        let mut created_page = page("CREATED");
        created_page.session_id = "cb-tab-11".to_string();
        let mut adopted_page = page("ADOPTED");
        adopted_page.session_id = "cb-tab-22".to_string();
        let created: HashSet<String> = ["CREATED".to_string()].into_iter().collect();
        let own = relay_created_chrome_tabs(&[created_page, adopted_page], &created);
        assert_eq!(own, [11].into_iter().collect::<HashSet<i64>>());
        // So a child the adopted user tab opens is not picked as the session's
        // pop-up: its opener (22) is not ours, and it has no group.
        let tabs = json!([
            { "id": 11, "groupId": -1 },
            { "id": 22, "groupId": -1 },
            { "id": 33, "groupId": -1, "openerTabId": 22, "url": "https://x.example/" }
        ]);
        let before: HashSet<i64> = [11, 22].into_iter().collect();
        let tabs = tabs.as_array().cloned().unwrap();
        assert!(relay_popup_candidate(&tabs, &before, &own).is_none());
        // And a click dispatched to the adopted user tab yields no adoption at
        // all, even when Chrome names our tab as opener and uses our group.
        assert!(clicked_tab_is_created(Some("CREATED"), &created));
        assert!(!clicked_tab_is_created(Some("ADOPTED"), &created));
        assert!(!clicked_tab_is_created(None, &created));
    }

    fn page(target_id: &str) -> PageInfo {
        PageInfo {
            tab_id: 1,
            label: None,
            target_id: target_id.to_string(),
            session_id: format!("session-{target_id}"),
            url: String::new(),
            title: String::new(),
            target_type: "page".to_string(),
        }
    }

    // --- issue #473: tab refs survive a reconnect by target id, not order ---

    fn carried(tab_id: u32, label: Option<&str>, target_id: &str) -> CarriedTabRef {
        CarriedTabRef {
            tab_id,
            label: label.map(str::to_string),
            target_id: target_id.to_string(),
            url: String::new(),
        }
    }

    fn snapshot_ab() -> TabRefSnapshot {
        TabRefSnapshot {
            tabs: vec![carried(1, None, "T-A"), carried(2, Some("docs"), "T-B")],
            next_tab_id: 3,
            active_target_id: Some("T-B".to_string()),
        }
    }

    /// The relay lists the same tabs in the opposite order after a restart.
    /// Each ref still names its own Chrome tab, label included.
    #[test]
    fn tab_refs_follow_the_target_id_when_the_order_changes() {
        let mut pages = vec![page("T-B"), page("T-A")];
        let (next, rebind) = rebind_tab_refs(&mut pages, &snapshot_ab());
        assert_eq!(next, 3);
        assert!(rebind.lost.is_empty());
        assert!(rebind.fresh.is_empty());
        let by_target = |t: &str| pages.iter().find(|p| p.target_id == t).unwrap().clone();
        assert_eq!(by_target("T-A").tab_id, 1);
        assert_eq!(by_target("T-B").tab_id, 2);
        assert_eq!(by_target("T-B").label.as_deref(), Some("docs"));
        // Listed in id order, not enumeration order.
        assert_eq!(pages[0].target_id, "T-A");
        // `tab close t2` resolves to T-B, the tab that was t2 before.
        let t2 = resolve_tab_ref_in(&pages, &rebind.lost, &TabRef::Id(2)).unwrap();
        assert_eq!(
            pages.iter().find(|p| p.tab_id == t2).unwrap().target_id,
            "T-B"
        );
    }

    /// A tab the new connection has that the session did not is numbered
    /// above every id handed out before, so no old ref can land on it.
    #[test]
    fn only_a_web_document_counts_as_committed_in_a_new_tab() {
        let tree = |frame: Value| json!({ "frameTree": { "frame": frame } });
        assert_eq!(
            committed_web_document(&tree(
                json!({"url": "https://a.test/x", "urlFragment": "#top"})
            )),
            Some("https://a.test/x#top".to_string())
        );
        assert_eq!(
            committed_web_document(&tree(json!({"url": "about:blank"}))),
            None
        );
        assert_eq!(
            committed_web_document(&tree(json!({"url": "chrome-error://chromewebdata/",
                "unreachableUrl": "https://a.test/"}))),
            None
        );
        assert_eq!(
            committed_web_document(&tree(json!({"url": "https://a.test/",
                "unreachableUrl": "https://a.test/"}))),
            None
        );
        assert_eq!(committed_web_document(&json!({})), None);
    }

    #[test]
    fn in_page_jump_only_for_another_document_of_the_same_origin() {
        assert!(in_page_jump_eligible(
            "https://a.example/x",
            "https://a.example/y?q=1"
        ));
        assert!(in_page_jump_eligible(
            "http://127.0.0.1:8/a",
            "http://127.0.0.1:8/b"
        ));
        // Another origin, or only another fragment: not this path.
        assert!(!in_page_jump_eligible(
            "https://a.example/x",
            "https://b.example/x"
        ));
        assert!(!in_page_jump_eligible(
            "https://a.example/x",
            "http://a.example/y"
        ));
        assert!(!in_page_jump_eligible(
            "http://127.0.0.1:8/a",
            "http://127.0.0.1:9/a"
        ));
        assert!(!in_page_jump_eligible(
            "https://a.example/x#1",
            "https://a.example/x#2"
        ));
        assert!(!in_page_jump_eligible(
            "https://a.example/x",
            "https://a.example/x"
        ));
        // No page to start it from.
        assert!(!in_page_jump_eligible("about:blank", "https://a.example/x"));
        assert!(!in_page_jump_eligible(
            "chrome-error://chromewebdata/",
            "https://a.example/x"
        ));
        assert!(!in_page_jump_eligible(
            "data:text/html,x",
            "https://a.example/x"
        ));
    }

    #[test]
    fn in_page_jump_reads_only_its_own_main_frame() {
        let ev = |method: &str, params: Value, session: &str| CdpEvent {
            method: method.to_string(),
            params,
            session_id: Some(session.to_string()),
            received_at: std::time::Instant::now(),
        };
        let s = "S";
        let f = "F";
        assert_eq!(
            in_page_jump_event(
                &ev("Page.frameStartedLoading", json!({"frameId": "F"}), s),
                s,
                f
            ),
            Some(JumpEvent::Started)
        );
        assert_eq!(
            in_page_jump_event(
                &ev("Page.frameNavigated", json!({"frame": {"id": "F"}}), s),
                s,
                f
            ),
            Some(JumpEvent::Started)
        );
        assert_eq!(
            in_page_jump_event(
                &ev("Page.navigatedWithinDocument", json!({"frameId": "F"}), s),
                s,
                f
            ),
            Some(JumpEvent::SameDocument)
        );
        // A child frame, another tab's session, an unrelated event.
        assert_eq!(
            in_page_jump_event(
                &ev("Page.frameStartedLoading", json!({"frameId": "C"}), s),
                s,
                f
            ),
            None
        );
        assert_eq!(
            in_page_jump_event(
                &ev("Page.frameStartedLoading", json!({"frameId": "F"}), "T"),
                s,
                f
            ),
            None
        );
        assert_eq!(
            in_page_jump_event(&ev("Page.loadEventFired", json!({}), s), s, f),
            None
        );
    }

    #[test]
    fn a_new_tab_after_a_reconnect_never_reuses_an_old_id() {
        let mut pages = vec![page("T-C"), page("T-A")];
        let (next, rebind) = rebind_tab_refs(&mut pages, &snapshot_ab());
        assert_eq!(rebind.kept, vec![1]);
        assert_eq!(rebind.fresh, vec![3]);
        assert_eq!(rebind.lost, vec![carried(2, Some("docs"), "T-B")]);
        assert_eq!(next, 4);
        let c = pages.iter().find(|p| p.target_id == "T-C").unwrap();
        assert_eq!(c.tab_id, 3);
        assert_eq!(c.label, None);
    }

    /// A ref whose tab was not found is refused with an error that says why,
    /// by id and by label. It is never matched to another tab.
    #[test]
    fn a_ref_whose_tab_was_not_found_is_refused() {
        let mut pages = vec![page("T-C"), page("T-A")];
        let (_, rebind) = rebind_tab_refs(&mut pages, &snapshot_ab());
        let by_id = resolve_tab_ref_in(&pages, &rebind.lost, &TabRef::Id(2)).unwrap_err();
        assert!(by_id.contains("could not be re-identified"), "{by_id}");
        assert!(by_id.contains("T-B"), "{by_id}");
        assert!(by_id.contains("Refusing"), "{by_id}");
        let by_label = resolve_tab_ref_in(&pages, &rebind.lost, &TabRef::Label("docs".to_string()))
            .unwrap_err();
        assert!(by_label.contains("t2 (`docs`)"), "{by_label}");
        // An id never handed out keeps the plain not-found error.
        let unknown = resolve_tab_ref_in(&pages, &rebind.lost, &TabRef::Id(9)).unwrap_err();
        assert!(unknown.contains("not found"), "{unknown}");
        // The refs that were found still resolve.
        assert_eq!(
            resolve_tab_ref_in(&pages, &rebind.lost, &TabRef::Id(1)),
            Ok(1)
        );
    }

    /// A lost ref whose tab shows up again on a later reconnect gets its own
    /// id back (the snapshot keeps lost refs for exactly that).
    #[test]
    fn a_lost_ref_whose_tab_returns_gets_its_id_back() {
        let snapshot = TabRefSnapshot {
            tabs: vec![carried(1, None, "T-A"), carried(2, None, "T-B")],
            next_tab_id: 4,
            active_target_id: None,
        };
        let mut pages = vec![page("T-B"), page("T-A")];
        let (next, rebind) = rebind_tab_refs(&mut pages, &snapshot);
        assert_eq!(next, 4);
        let mut kept = rebind.kept.clone();
        kept.sort_unstable();
        assert_eq!(kept, vec![1, 2]);
    }

    /// A tab that navigated while the connection was down keeps its id (it is
    /// the same Chrome tab) and is reported as navigated, so the refs taken on
    /// the old document can be dropped instead of re-anchored on the new one.
    #[test]
    fn a_tab_that_navigated_during_the_reconnect_is_reported() {
        let mut snapshot = snapshot_ab();
        snapshot.tabs[0].url = "http://x/a1.html".to_string();
        snapshot.tabs[1].url = "http://x/a2.html".to_string();
        let mut a = page("T-A");
        a.url = "http://x/a1.html".to_string();
        let mut b = page("T-B");
        b.url = "http://x/elsewhere.html".to_string();
        let mut pages = vec![b, a];
        let (_, rebind) = rebind_tab_refs(&mut pages, &snapshot);
        let mut kept = rebind.kept.clone();
        kept.sort_unstable();
        assert_eq!(kept, vec![1, 2]);
        assert_eq!(
            rebind.navigated,
            vec![(2, "http://x/elsewhere.html".to_string())]
        );
        assert_eq!(
            pages.iter().find(|p| p.tab_id == 2).unwrap().target_id,
            "T-B"
        );
    }

    /// A lost ref keeps its label: no new tab can take it, and the old tab
    /// coming back gets id and label back, so the label is never on two tabs.
    #[test]
    fn a_lost_refs_label_stays_reserved_until_its_tab_returns() {
        let mut pages = vec![page("T-C"), page("T-A")];
        let (_, rebind) = rebind_tab_refs(&mut pages, &snapshot_ab());
        let mut lost = rebind.lost.clone();
        let err = label_in_use(&pages, &lost, "docs").expect("docs is reserved");
        assert!(err.contains("still belongs to t2"), "{err}");
        assert!(label_in_use(&pages, &lost, "other").is_none());

        let mut back = page("T-B");
        back.tab_id = 7;
        reclaim_lost_ref_in(&mut lost, &mut back);
        assert_eq!(back.tab_id, 2);
        assert_eq!(back.label.as_deref(), Some("docs"));
        assert!(lost.is_empty());
        pages.push(back);
        assert_eq!(
            pages
                .iter()
                .filter(|p| p.label.as_deref() == Some("docs"))
                .count(),
            1
        );
        // A tab that was never lost is left alone.
        let mut other = page("T-D");
        other.tab_id = 8;
        reclaim_lost_ref_in(&mut lost, &mut other);
        assert_eq!((other.tab_id, other.label), (8, None));
    }

    // --- issue #21: --reuse-tab URL matching ignores query/fragment ---

    #[test]
    fn normalize_url_match_strips_query_and_fragment() {
        // Two opens of the "same" SSO page differ only in volatile query/hash —
        // they must normalize equal so --reuse-tab lands on the existing tab.
        let a = normalize_url_for_match(
            "https://login.account.rakuten.com/sso/authorize?client_id=x&state=abc#/sign_in",
        );
        let b = normalize_url_for_match(
            "https://login.account.rakuten.com/sso/authorize?client_id=y&state=zzz#/forgot",
        );
        assert_eq!(a, b);
        assert_eq!(a, "https://login.account.rakuten.com/sso/authorize");
    }

    #[test]
    fn normalize_url_match_distinguishes_different_paths() {
        let cart = normalize_url_for_match("https://cart.step.rakuten.co.jp/cart");
        let order = normalize_url_for_match("https://cart.step.rakuten.co.jp/order");
        assert_ne!(cart, order);
    }

    #[test]
    fn normalize_url_match_passes_through_unparseable() {
        assert_eq!(normalize_url_for_match("not a url"), "not a url");
    }

    // --- issue #14: a pinned target must keep commands on the right tab ---

    #[test]
    fn resolve_active_index_prefers_pin_over_stale_index() {
        // The tab we opened ("A") is at index 0, but `active_page_index` is stale
        // and points at a foreign tab ("B"). With the pin set, resolution sticks
        // to A — the drift that bit issue #14 (eval landing on /notifications).
        let pages = vec![page("A"), page("B")];
        assert_eq!(resolve_active_index(&pages, Some("A"), 1), 0);
    }

    #[test]
    fn resolve_active_index_unpinned_drifts_with_index() {
        // Documents the pre-fix hazard: with no pin, resolution blindly trusts
        // `active_page_index`, so a clamp/reorder from passive tab discovery lands
        // commands on a foreign tab. This is exactly what pinning on `open` avoids.
        let pages = vec![page("A"), page("B")];
        assert_eq!(resolve_active_index(&pages, None, 1), 1);
    }

    #[test]
    fn resolve_active_index_falls_back_when_pin_is_gone() {
        // If the pinned tab was closed (target_id no longer present), fall back to
        // the index rather than panicking or returning a bogus slot.
        let pages = vec![page("A"), page("B")];
        assert_eq!(resolve_active_index(&pages, Some("CLOSED"), 1), 1);
    }

    // --- issue: `open` must not hijack a user's tab on the relay (dogfood) ---

    #[test]
    fn active_not_owned_when_only_user_tabs_discovered() {
        // A fresh relay session passively attached to the user's tabs but created
        // none — so navigate must NOT reuse the active tab (it'd clobber the
        // user's page); it has to open its own first.
        let pages = vec![page("USER_A"), page("USER_B")];
        let created = HashSet::new();
        assert!(!active_index_is_drivable(
            &pages,
            Some("USER_A"),
            0,
            &created
        ));
    }

    #[test]
    fn active_owned_when_session_created_the_tab() {
        let pages = vec![page("USER_A"), page("OURS")];
        let mut created = HashSet::new();
        created.insert("OURS".to_string());
        // Active pinned to the tab we created → safe to navigate it.
        assert!(active_index_is_drivable(&pages, Some("OURS"), 1, &created));
        // But pinned to the user's tab → not owned, even though we own another.
        assert!(!active_index_is_drivable(
            &pages,
            Some("USER_A"),
            0,
            &created
        ));
    }

    #[test]
    fn active_not_owned_when_no_pages() {
        let created = HashSet::new();
        assert!(!active_index_is_drivable(&[], None, 0, &created));
    }

    #[test]
    fn external_tab_close_requires_session_created_target() {
        let created = HashSet::from(["OURS".to_string()]);

        assert!(tab_close_is_allowed(true, "OURS", &created));
        assert!(!tab_close_is_allowed(true, "ADOPTED", &created));
        assert!(!tab_close_is_allowed(true, "FOREIGN", &created));
        assert!(tab_close_is_allowed(false, "FOREIGN", &created));
    }

    #[test]
    fn deletion_rights_require_confirmed_target_close() {
        assert!(target_was_closed(&Ok(CloseTargetResult { success: true })));
        assert!(!target_was_closed(&Ok(CloseTargetResult {
            success: false
        })));
        assert!(!target_was_closed(&Err("relay failed".to_string())));
    }

    #[test]
    fn external_tab_switch_requires_owned_target() {
        let owned = HashSet::from(["CREATED".to_string(), "ADOPTED".to_string()]);

        assert!(tab_switch_is_allowed(true, "CREATED", &owned));
        assert!(tab_switch_is_allowed(true, "ADOPTED", &owned));
        assert!(!tab_switch_is_allowed(true, "FOREIGN", &owned));
        assert!(tab_switch_is_allowed(false, "FOREIGN", &owned));
    }

    /// The refusal must hand back a command that `tab adopt` can actually
    /// resolve. `adopt_existing_target` matches a spec against targetIds and URL
    /// substrings, never the per-session `t<N>` ref, so a hint naming `t1` would
    /// be a dead end.
    #[test]
    fn unowned_tab_refusal_hints_adopt_by_target_id() {
        let msg = refuse_unowned_tab_message(1, "FOREIGN-TARGET-ID", &TabOwner::User);
        assert!(msg.contains("belongs to the user"), "{msg}");
        assert!(msg.contains("--tab FOREIGN-TARGET-ID --force"), "{msg}");

        assert!(msg.contains("did not create or adopt it"), "{msg}");
        assert!(
            msg.contains("chrome-use tab adopt FOREIGN-TARGET-ID"),
            "{msg}"
        );
        assert!(!msg.contains("--adopt"), "{msg}");
        assert!(!msg.contains("adopt t1"), "{msg}");
    }

    #[test]
    fn a_window_with_a_user_tab_is_not_the_agent_window() {
        let owned: HashSet<i64> = [1, 2].into_iter().collect();
        let agent_only = json!([
            { "id": 1, "url": "https://example.com/" },
            { "id": 2, "url": "about:blank" }
        ]);
        assert!(!window_has_unowned_tab(&agent_only, &owned));
        let with_user_tab = json!([
            { "id": 1, "url": "https://example.com/" },
            { "id": 9, "url": "https://mail.example.com/" }
        ]);
        assert!(window_has_unowned_tab(&with_user_tab, &owned));
        // The user's own blank tab is theirs: never exempted by URL.
        let user_blank =
            json!([{ "id": 1, "url": "https://example.com/" }, { "id": 9, "url": "about:blank" }]);
        assert!(window_has_unowned_tab(&user_blank, &owned));
        // Unknown is not empty.
        assert!(window_has_unowned_tab(&Value::Null, &owned));
        assert!(window_has_unowned_tab(
            &json!([{ "url": "https://x.example/" }]),
            &owned
        ));
        assert!(USER_WINDOW_MENU.contains("user's own tabs"));
    }

    #[test]
    fn tab_ownership_distinguishes_created_adopted_and_foreign_targets() {
        let created = HashSet::from(["CREATED".to_string()]);
        let adopted = HashSet::from(["ADOPTED".to_string()]);

        assert_eq!(
            tab_ownership(true, "CREATED", &created, &adopted),
            Some("created")
        );
        assert_eq!(
            tab_ownership(true, "ADOPTED", &created, &adopted),
            Some("adopted")
        );
        assert_eq!(
            tab_ownership(true, "FOREIGN", &created, &adopted),
            Some("foreign")
        );
        assert_eq!(tab_ownership(false, "FOREIGN", &created, &adopted), None);
    }

    #[test]
    fn scoped_but_unpersisted_target_never_gets_deletion_rights() {
        let created = HashSet::from(["PERSISTED".to_string()]);
        let mut adopted = HashSet::new();
        // UNKNOWN appeared in the group after this daemon connected.
        let scoped_live = ["PERSISTED".to_string(), "UNKNOWN".to_string()];

        register_scoped_target_ownership(&scoped_live, &created, &mut adopted, &HashSet::new());

        assert_eq!(
            tab_ownership(true, "PERSISTED", &created, &adopted),
            Some("created")
        );
        assert_eq!(
            tab_ownership(true, "UNKNOWN", &created, &adopted),
            Some("adopted")
        );
        assert!(tab_close_is_allowed(true, "PERSISTED", &created));
        assert!(!tab_close_is_allowed(true, "UNKNOWN", &created));

        let owned = created.union(&adopted).cloned().collect();
        assert!(tab_switch_is_allowed(true, "PERSISTED", &owned));
        assert!(tab_switch_is_allowed(true, "UNKNOWN", &owned));

        let pages = vec![page("PERSISTED"), page("UNKNOWN")];
        assert_eq!(
            strict_session_index(&pages, Some("PERSISTED"), 1, true, &owned).unwrap(),
            0
        );
        assert_eq!(
            strict_session_index(&pages, Some("UNKNOWN"), 0, true, &owned).unwrap(),
            1
        );
    }

    #[test]
    fn test_sanitize_title() {
        // The exact pollution from #33: ZWJ / word-joiner / invisible-times / BOM
        // prepended to "GitHub".
        let dirty = "\u{200d}\u{2061}\u{200d}\u{2063}\u{200b}\u{2062}\u{feff}GitHub";
        assert_eq!(sanitize_title(dirty), "GitHub");
        // Clean titles (incl. CJK + normal punctuation) pass through untouched.
        assert_eq!(
            sanitize_title("購入手続きへ - メルカリ"),
            "購入手続きへ - メルカリ"
        );
        assert_eq!(sanitize_title("  Hello World  "), "Hello World");
        // Emoji and real content survive; only the invisibles are dropped.
        assert_eq!(sanitize_title("✓ Done\u{200b}"), "✓ Done");
    }

    #[test]
    fn test_mime_for_path() {
        assert_eq!(mime_for_path("a.png"), "image/png");
        assert_eq!(mime_for_path("PHOTO.JPG"), "image/jpeg");
        assert_eq!(mime_for_path("clip.webp"), "image/webp");
        assert_eq!(mime_for_path("doc.pdf"), "application/pdf");
        assert_eq!(mime_for_path("noext"), "application/octet-stream");
        assert_eq!(mime_for_path("weird.xyz"), "application/octet-stream");
    }

    #[test]
    fn prune_protects_pinned_target_on_transient_snapshot() {
        // The relay returned a getTargets snapshot missing the pinned tab "A"
        // (it hopped to another window). "B" is also absent. Without protection
        // both would be pruned and the next command would drift; with the pin
        // protected, only the genuinely-unpinned "B" is dropped (issue #31).
        let pages = vec![page("A"), page("B")];
        let live: HashSet<String> = HashSet::new(); // snapshot returned neither
        let gone = prunable_target_ids(&pages, &live, Some("A"));
        assert_eq!(gone, vec!["B".to_string()]);
        // With no pin, both are prunable (unchanged behavior).
        let gone_unpinned = prunable_target_ids(&pages, &live, None);
        assert_eq!(gone_unpinned.len(), 2);
        // A pinned target that IS in the live set is simply not prunable anyway.
        let mut live2 = HashSet::new();
        live2.insert("A".to_string());
        assert_eq!(
            prunable_target_ids(&pages, &live2, Some("A")),
            vec!["B".to_string()]
        );
    }

    #[test]
    fn debounced_prune_requires_elapsed_time_not_rapid_calls() {
        let pages = vec![page("A"), page("B")];
        let mut misses = HashMap::new();
        let empty = HashSet::new();
        let now = std::time::Instant::now();
        for _ in 0..100 {
            assert!(debounced_prune_ids(&pages, &empty, Some("A"), &mut misses, now).is_empty());
        }
        assert!(debounced_prune_ids(
            &pages,
            &empty,
            Some("A"),
            &mut misses,
            now + RELAY_PRUNE_GRACE - std::time::Duration::from_millis(1)
        )
        .is_empty());
        assert_eq!(
            debounced_prune_ids(
                &pages,
                &empty,
                Some("A"),
                &mut misses,
                now + RELAY_PRUNE_GRACE
            ),
            vec!["B".to_string()]
        );
    }

    #[test]
    fn debounced_prune_resets_on_reappearance_and_protects_pin() {
        let pages = vec![page("A"), page("B")];
        let mut misses = HashMap::new();
        let empty = HashSet::new();
        let live_b = HashSet::from(["B".to_string()]);
        let now = std::time::Instant::now();
        debounced_prune_ids(&pages, &empty, Some("A"), &mut misses, now);
        debounced_prune_ids(&pages, &empty, Some("A"), &mut misses, now);
        assert!(debounced_prune_ids(
            &pages,
            &live_b,
            Some("A"),
            &mut misses,
            now + RELAY_PRUNE_GRACE
        )
        .is_empty());
        assert!(debounced_prune_ids(
            &pages,
            &empty,
            Some("A"),
            &mut misses,
            now + RELAY_PRUNE_GRACE
        )
        .is_empty());
        // Pinning B forgets its previous absence; unpinning starts a new grace.
        debounced_prune_ids(
            &pages,
            &empty,
            Some("B"),
            &mut misses,
            now + RELAY_PRUNE_GRACE,
        );
        assert!(!misses.contains_key("B"));
        for _ in 0..5 {
            let gone = debounced_prune_ids(
                &pages,
                &empty,
                Some("A"),
                &mut misses,
                now + RELAY_PRUNE_GRACE,
            );
            assert!(gone.is_empty());
        }
    }

    #[test]
    fn resolve_active_index_pin_survives_passive_background_tab() {
        // A foreign tab ("Z") gets appended by passive discovery after we pinned
        // "A". The append doesn't shift A's position, and the pin keeps us on A
        // regardless of what `active_page_index` happens to be.
        let pages = vec![page("A"), page("B"), page("Z")];
        assert_eq!(resolve_active_index(&pages, Some("A"), 2), 0);
    }

    // issue #52: read/click resolution on a guarded external browser must NOT
    // silently fall back to active_page_index when the pin can't be resolved —
    // that's how a command drifts onto a foreign tab. The relay keeps a stable
    // target_id across navs, so a present pin resolves normally; only a
    // genuinely-gone tab errors.
    #[test]
    fn strict_session_index_external_pin_found_resolves() {
        let pages = vec![page("A"), page("B")];
        let owned = HashSet::from(["A".to_string()]);
        assert_eq!(
            strict_session_index(&pages, Some("A"), 1, true, &owned).unwrap(),
            0
        );
    }

    #[test]
    fn strict_session_index_external_dangling_pin_errors() {
        let pages = vec![page("A"), page("Z")];
        let owned = HashSet::from(["A".to_string()]);
        // active_page_index points at the foreign "Z"; lenient would drift there.
        assert!(strict_session_index(&pages, Some("gone"), 1, true, &owned).is_err());
    }

    #[test]
    fn strict_session_index_external_no_pin_resolves_drivable_else_refuses() {
        // No pin on an external browser: resolve only if the active tab is
        // drivable; never drift
        // onto a foreign/foreground tab (issue #52).
        let pages = vec![page("A"), page("B")];
        let owns_b = HashSet::from(["B".to_string()]);
        assert_eq!(
            strict_session_index(&pages, None, 1, true, &owns_b).unwrap(),
            1
        );
        // active index 1 ("B") is NOT ours -> refuse rather than drift.
        let owns_a = HashSet::from(["A".to_string()]);
        assert!(strict_session_index(&pages, None, 1, true, &owns_a).is_err());
    }

    #[test]
    fn strict_session_index_launched_browser_dangling_pin_stays_lenient() {
        // A launched browser has no foreign tabs, so behavior stays lenient.
        let pages = vec![page("A"), page("B")];
        let owned = HashSet::new();
        assert_eq!(
            strict_session_index(&pages, Some("gone"), 1, false, &owned).unwrap(),
            1
        );
    }

    // Models `remove_page_by_target_id`'s index + pin update steps purely
    // (BrowserManager needs a live CDP client, so the method itself cannot be
    // unit-constructed).
    fn simulate_remove(
        target_ids: &[&str],
        active_index: usize,
        pinned: &str,
        remove_id: &str,
        on_relay: bool,
    ) -> (Vec<String>, usize, Option<String>) {
        let pos = target_ids.iter().position(|t| *t == remove_id).unwrap();
        let mut pages: Vec<PageInfo> = target_ids.iter().map(|s| page(s)).collect();
        pages.remove(pos);
        let new_active = active_page_index_after_removal(active_index, pos, pages.len());
        let new_pin =
            active_target_after_removal(&pages, new_active, Some(pinned), remove_id, on_relay);
        (
            pages.into_iter().map(|page| page.target_id).collect(),
            new_active,
            new_pin,
        )
    }

    fn resolve_active<'a>(
        pages: &'a [String],
        active_index: usize,
        pin: &Option<String>,
    ) -> &'a str {
        if let Some(tid) = pin {
            if let Some(p) = pages.iter().find(|p| *p == tid) {
                return p;
            }
        }
        pages.get(active_index).map(|s| s.as_str()).unwrap_or("")
    }

    #[test]
    fn test_removing_unpinned_blank_keeps_pin_on_real_page() {
        // pages = [creepjs(pinned, active), about:blank]; a passive blank closes.
        let (pages, active, pin) =
            simulate_remove(&["creepjs", "blank"], 0, "creepjs", "blank", true);
        assert_eq!(resolve_active(&pages, active, &pin), "creepjs");
    }

    #[test]
    fn relay_removing_pinned_page_keeps_tombstone_and_refuses_blank_fallback() {
        // pages = [blank, spa(pinned, active)]; a relay detach/destroy removes the
        // SPA target. Keep its stable target id as a tombstone rather than
        // silently retargeting the session to the scratch page (issue #149).
        let (pages, active, pin) = simulate_remove(&["blank", "spa"], 1, "spa", "spa", true);
        assert_eq!(pin.as_deref(), Some("spa"));
        assert_eq!(
            target_id_for_reattach(pin.as_deref()).unwrap(),
            "spa",
            "relay recovery must retry the removed target, not the blank fallback"
        );
        let owned = HashSet::from(["blank".to_string(), "spa".to_string()]);
        let error = strict_session_index(&[page("blank")], pin.as_deref(), active, true, &owned)
            .unwrap_err();
        assert_eq!(error, BOUND_TAB_GONE);
        assert_eq!(resolve_active(&pages, active, &pin), "blank");
    }

    #[test]
    fn launched_browser_removing_pinned_page_keeps_survivor_fallback() {
        // A launched browser has no foreign tabs, so historical fallback remains.
        let (pages, active, pin) = simulate_remove(&["blank", "spa"], 1, "spa", "spa", false);
        assert_eq!(pin.as_deref(), Some("blank"));
        assert_eq!(resolve_active(&pages, active, &pin), "blank");
    }

    #[test]
    fn test_resolve_falls_back_cleanly_when_pin_dangles() {
        // A stale pin (target already gone) must resolve to a real surviving page,
        // never panic or return the missing id.
        let pages = vec!["creepjs".to_string(), "blank".to_string()];
        let pin = Some("gone".to_string());
        assert_eq!(resolve_active(&pages, 0, &pin), "creepjs");
    }

    #[test]
    fn test_validate_launch_options_extensions_and_cdp() {
        let ext = vec!["/path/to/ext".to_string()];
        assert!(validate_launch_options(Some(&ext), true, None, None, false, None,).is_err());
    }

    #[test]
    fn test_validate_launch_options_profile_and_cdp() {
        assert!(validate_launch_options(None, true, Some("/path"), None, false, None,).is_err());
    }

    #[test]
    fn test_validate_launch_options_storage_state_and_profile() {
        assert!(validate_launch_options(
            None,
            false,
            Some("/profile"),
            Some("/state.json"),
            false,
            None,
        )
        .is_err());
    }

    #[test]
    fn test_validate_launch_options_storage_state_and_extensions() {
        let ext = vec!["/ext".to_string()];
        assert!(
            validate_launch_options(Some(&ext), false, None, Some("/state.json"), false, None,)
                .is_err()
        );
    }

    #[test]
    fn test_validate_launch_options_allow_file_access_firefox() {
        assert!(
            validate_launch_options(None, false, None, None, true, Some("/usr/bin/firefox"),)
                .is_err()
        );
    }

    #[test]
    fn test_validate_launch_options_valid() {
        assert!(validate_launch_options(None, false, None, None, false, None,).is_ok());
    }

    #[test]
    fn test_to_ai_friendly_error_strict_mode() {
        assert_eq!(
            to_ai_friendly_error("Strict mode violation: multiple elements"),
            "Element matched multiple results. Use a more specific selector."
        );
    }

    #[test]
    fn test_to_ai_friendly_error_not_visible() {
        assert_eq!(
            to_ai_friendly_error("element is not visible"),
            "Element exists but is not visible. Wait for it to become visible or scroll it into view."
        );
    }

    #[test]
    fn test_to_ai_friendly_error_intercept() {
        assert_eq!(
            to_ai_friendly_error("element intercepted by another element"),
            "Another element is covering the target element. Try scrolling or closing overlays."
        );
    }

    #[test]
    fn test_to_ai_friendly_error_timeout() {
        assert_eq!(
            to_ai_friendly_error("Timeout waiting for element"),
            "Operation timed out. The page may still be loading or the element may not exist."
        );
    }

    #[test]
    fn test_to_ai_friendly_error_not_found() {
        let m = to_ai_friendly_error("Element not found: #save");
        assert!(
            m.starts_with("Element not found: #save"),
            "selector kept: {m}"
        );
        // directs to snapshot -i (which pierces closed shadow / cross-origin iframes)
        assert!(m.contains("snapshot -i") && m.contains("shadow root"));
    }

    #[test]
    fn test_to_ai_friendly_error_not_found_keeps_a_specific_diagnosis() {
        // A resolver that already explained the miss must not have its
        // explanation replaced by the generic shadow-root/iframe guess (#202).
        let specific = "Element not found: //*[contains(text(),'x')]\nHint: XPath `text()` matches only the FIRST direct text node";
        assert_eq!(to_ai_friendly_error(specific), specific);
    }

    #[test]
    fn test_to_ai_friendly_error_unknown() {
        let msg = "Some custom error message";
        assert_eq!(to_ai_friendly_error(msg), msg);
    }

    #[test]
    fn test_to_ai_friendly_error_top_level_await_hint() {
        let m = to_ai_friendly_error("Evaluation error: ReferenceError: await is not defined");
        assert!(
            m.contains("async () =>"),
            "should suggest the async wrapper"
        );
        assert!(
            m.contains("await is not defined"),
            "keeps the original error"
        );
    }

    #[test]
    fn unconfirmed_action_preserves_no_replay_guidance() {
        let error = "action_outcome_unknown: Runtime.evaluate was not replayed. Original error: stale sessionId cb-tab-1; its tab is gone";
        assert!(!is_stale_target_error(error));
        assert_eq!(to_ai_friendly_error(error), error);
    }

    #[test]
    fn test_to_ai_friendly_error_stale_target_is_actionable() {
        // The cryptic relay/CDP stale-target text (issue #58) becomes recovery
        // guidance: re-open/navigate/adopt, and an explicit note that we did NOT
        // silently retarget (preserving the #8.1 safety contract).
        let raw = "CDP error (Page.captureScreenshot): stale sessionId cb-tab-123 for \
                   Page.captureScreenshot — its tab is gone (closed, navigated across processes)";
        let m = to_ai_friendly_error(raw);
        assert!(m.contains("navigated across processes"));
        assert!(m.contains("open <url>") && m.contains("adopt"));
        assert!(m.contains("did NOT") || m.contains("not silently"));
        assert_ne!(m, raw, "should rewrite the cryptic CDP text");
    }

    #[test]
    fn missing_tab_errors_name_the_recovery() {
        // #929: `url` and `tab select` on a tab that was closed or replaced
        // surfaced the raw CDP text with no next step.
        for raw in [
            "CDP error (ABExt.inspectTab): inspectTab: Chrome tab 1143386422 no longer exists",
            "CDP error (Target.attachToTarget): No such target 7F3A",
        ] {
            let m = to_ai_friendly_error(raw);
            assert!(m.contains("`tab list`") && m.contains("tab select"), "{m}");
            assert!(m.contains("tab adopt") && m.contains("open <url>"), "{m}");
            assert!(
                m.contains("did") && m.contains("NOT silently retarget"),
                "{m}"
            );
            assert!(m.ends_with(raw), "keeps the original error: {m}");
            // Not a stale session: the reattach-and-retry loop stays as it was.
            assert!(!is_stale_target_error(raw));
        }
        for other in [
            "inspectTab: no tab matches the requested session or target",
            "CDP error (Runtime.evaluate): No such target",
            "CDP error (ABExt.inspectTab): inspectTab: Chrome tab 5 no longer exists; Chrome \
             still lists the target",
        ] {
            assert!(
                !to_ai_friendly_error(other).contains("no longer available"),
                "{other}"
            );
        }
    }

    #[test]
    fn stale_target_for_a_replacement_the_relay_had_not_seen_asks_for_a_retry() {
        // Chrome records a replacement asynchronously; one recorded after the
        // relay's recovery looked for the tab was never tried, so it is neither
        // unattachable nor gone, and the command can simply be sent again.
        let raw = "CDP error (Runtime.evaluate): stale sessionId cb-tab-7 for Runtime.evaluate: \
                   its tab 7 was replaced by tab 42, which is still open; Chrome recorded the \
                   replacement after this command's recovery looked for it, so nothing was sent \
                   to it. Retry the command.";
        assert!(
            is_stale_target_error(raw),
            "still a stale target for recovery paths"
        );
        assert_eq!(still_open_unattachable_reason(raw), None);
        let m = to_ai_friendly_error(raw);
        assert!(m.contains("still open"), "{m}");
        assert!(m.contains("Run the command again"), "{m}");
        assert!(!m.contains("is gone"), "{m}");
        assert!(!m.contains("could not re-attach"), "{m}");
        assert!(!m.contains("`tab new <url>`"), "{m}");
        // The envelope agrees with the text: a client that reads `retryable`
        // sends the command again, as the message tells a person to.
        let envelope = crate::error_envelope::error_value(&m);
        assert_eq!(envelope["code"], "stale_target", "{envelope}");
        assert_eq!(envelope["retryable"], true, "{envelope}");
        // Only an error that starts with the message is classified by it. A note
        // the daemon appends keeps it a retryable stale target; the same text
        // quoted in another error, such as a selector that matched nothing, does not.
        let noted = crate::error_envelope::classify_error(&format!(
            "{m}\nYou already ran `tab select t2` 3s ago and its liveness probe did not confirm it."
        ));
        assert_eq!((noted.code, noted.retryable), ("stale_target", true));
        let quoted = crate::error_envelope::classify_error(&format!(
            "No element matches selector: [data-x=\"{m}\"]"
        ));
        assert_eq!(
            (quoted.code, quoted.retryable),
            ("element_not_found", false)
        );
    }

    #[test]
    fn stale_target_for_an_open_tab_says_it_is_open_and_names_one_recovery() {
        // #847: a tab the relay could not re-attach while it is still open is
        // not "gone"; the agent was sent hunting for a closed tab.
        let raw = "CDP error (Runtime.evaluate): stale sessionId cb-tab-7 for Runtime.evaluate: \
                   its tab 7 is still open, but the debugger could not re-attach to it (it \
                   shows a chrome: page, which extensions may not debug). Nothing was sent to \
                   another tab.";
        assert!(
            is_stale_target_error(raw),
            "still a stale target for recovery paths"
        );
        let m = to_ai_friendly_error(raw);
        assert!(m.contains("still open"), "{m}");
        assert!(m.contains("it shows a chrome: page"), "{m}");
        assert!(m.contains("`tab new <url>`"), "{m}");
        assert!(!m.contains("is gone"), "{m}");
        // The closed-tab wording keeps the existing guidance.
        let gone = to_ai_friendly_error(
            "stale sessionId cb-tab-7 for Runtime.evaluate: its tab is gone (closed, navigated \
             across processes, or lost after an extension restart).",
        );
        assert!(
            gone.contains("tab list") && gone.contains("open <url>"),
            "{gone}"
        );
        assert_eq!(
            still_open_unattachable_reason(
                "is still open, but the debugger could not re-attach to it (x)"
            ),
            None,
            "only a relay stale-session error carries the reason"
        );
    }

    #[test]
    fn property_names_reads_get_properties_replies() {
        let reply = json!({ "result": [
            { "name": "document", "value": { "type": "object" } },
            { "name": "_pxAppId", "value": { "type": "string" } },
            { "value": { "type": "undefined" } },
        ] });
        assert_eq!(property_names(&reply), ["document", "_pxAppId"]);
        assert!(property_names(&json!({})).is_empty());
    }

    #[test]
    fn focus_emulation_is_skipped_only_for_a_visible_tab() {
        let visible = json!({ "result": { "type": "string", "value": "visible" } });
        let hidden = json!({ "result": { "type": "string", "value": "hidden" } });
        assert!(!needs_focus_emulation(Some(&visible)));
        assert!(needs_focus_emulation(Some(&hidden)));
        assert!(needs_focus_emulation(Some(&json!({}))));
        assert!(needs_focus_emulation(None));
    }

    #[test]
    fn relay_timeout_of_a_script_says_it_keeps_running() {
        let raw = "CDP error (Runtime.evaluate): relay timeout after 8000ms: \
                   chrome.debugger.sendCommand(Runtime.evaluate). [diag in-flight=1]";
        let out = diagnose_relay_timeout(
            raw,
            &TabProbe::Alive {
                status: Some("complete".into()),
                discarded: false,
                frozen: false,
            },
        );
        assert!(out.contains("one evaluation may take 8 s"), "{out}");
        assert!(out.contains("keeps running in the page"), "{out}");
        let shot = diagnose_relay_timeout(
            "relay timeout after 25000ms: chrome.debugger.sendCommand(Page.captureScreenshot)",
            &TabProbe::Alive {
                status: None,
                discarded: false,
                frozen: false,
            },
        );
        assert!(!shot.contains("one evaluation may take"), "{shot}");
    }

    #[test]
    fn relay_timeouts_are_diagnosed_by_what_answers_for_the_tab() {
        let raw = "CDP error (Runtime.evaluate): relay timeout after 8000ms: \
                   chrome.debugger.sendCommand(Runtime.evaluate). The Chrome debugger stopped \
                   responding; restart the session and retry. [diag in-flight=1 \
                   oldest-in-flight=8011ms worker-age=12871ms]";
        assert!(is_relay_timeout(raw));
        assert!(!is_relay_timeout(
            "relay timeout after 9000ms: x. That budget already scaled with the payload size"
        ));
        assert!(!is_relay_timeout(
            "CDP command timed out after 30s: Page.enable"
        ));
        let busy = diagnose_relay_timeout(
            raw,
            &TabProbe::Alive {
                status: Some("complete".into()),
                discarded: false,
                frozen: false,
            },
        );
        assert!(!busy.contains("restart the session and retry"), "{busy}");
        assert!(busy.contains("does not establish the cause"), "{busy}");
        assert!(busy.contains("do not restart"), "{busy}");
        assert!(busy.contains("in-flight=1"), "diagnostics kept: {busy}");
        let loading = diagnose_relay_timeout(
            raw,
            &TabProbe::Alive {
                status: Some("loading".into()),
                discarded: false,
                frozen: false,
            },
        );
        assert!(loading.contains("status: loading"), "{loading}");
        let dead = diagnose_relay_timeout(
            raw,
            &TabProbe::Unreachable("inspectTab: Chrome tab 7 no longer exists".into()),
        );
        assert!(dead.contains("Chrome tab 7 no longer exists"), "{dead}");
        assert!(dead.contains("state are unconfirmed"), "{dead}");
        assert!(dead.contains("fresh tab"), "{dead}");
        // The generic hint is not stacked on a diagnosed timeout.
        assert_eq!(to_ai_friendly_error(&busy), busy);
        assert_eq!(to_ai_friendly_error(&dead), dead);
    }

    #[test]
    fn capture_timeout_metadata_does_not_invent_a_cause_or_replay() {
        let raw =
            "CDP error (Page.captureScreenshot): relay timeout after 8000ms [diag in-flight=1]";
        for status in [None, Some("complete"), Some("loading")] {
            for (discarded, frozen) in [(false, false), (true, false), (false, true)] {
                let message = diagnose_relay_timeout(
                    raw,
                    &TabProbe::Alive {
                        status: status.map(str::to_owned),
                        discarded,
                        frozen,
                    },
                );
                assert!(message.starts_with(raw));
                assert!(message.contains(&format!("discarded: {discarded}, frozen: {frozen}")));
                assert!(message.contains("avoid overlapping capture retries"));
                assert!(!message.contains("JavaScript is blocking"));
                assert!(!message.contains("connection is fine"));
                assert!(!message.contains("network is held open"));
            }
        }
    }

    #[test]
    fn test_to_ai_friendly_error_relay_timeout_preserves_hung_tab() {
        let m = to_ai_friendly_error(
            "relay timeout after 8000ms: chrome.debugger.sendCommand(Runtime.evaluate)",
        );
        assert!(m.contains("tab inspect <ref>"));
        assert!(m.contains("main thread"));
        assert!(
            !m.contains("reopen it"),
            "a renderer timeout must not imply that the tab disappeared"
        );
    }

    /// Errors containing "not found" but NOT "element" should pass through unchanged.
    /// The relay now appends per-command context to its timeout message
    /// (in-flight count, oldest in-flight, worker age — issue #193). The
    /// friendly rewrite must keep that context visible: it is the only place the
    /// driver ever sees why the command timed out, and the prefix match that
    /// selects this branch must not be thrown off by the suffix.
    #[test]
    fn test_to_ai_friendly_error_relay_timeout_keeps_diagnostics() {
        let m = to_ai_friendly_error(
            "relay timeout after 8000ms: chrome.debugger.sendCommand(Page.navigate). \
             [diag in-flight=4 oldest-in-flight=21000ms worker-age=93000ms]",
        );
        assert!(m.contains("in-flight=4"));
        assert!(m.contains("worker-age=93000ms"));
        assert!(
            m.contains("tab inspect <ref>"),
            "still the relay-timeout hint"
        );
    }

    #[test]
    fn test_to_ai_friendly_error_ignores_non_element_not_found() {
        let err = "Chrome not found. Install Chrome or use --executable-path.";
        assert_eq!(to_ai_friendly_error(err), err);
        let origin = "upload_origin_unverified: invalid [intercept= selector";
        assert_eq!(to_ai_friendly_error(origin), origin);
    }

    #[test]
    fn test_to_ai_friendly_error_catches_no_element() {
        // The original text (which names the selector) is kept and the
        // guidance is appended, instead of replacing the whole message (#202).
        let m = to_ai_friendly_error("No element found for css 'x'");
        assert!(m.starts_with("No element found for css 'x'"), "{m}");
        assert!(m.contains("snapshot -i"));
    }

    #[test]
    fn test_remaining_until_returns_none_for_past_deadline() {
        let deadline = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("past instant should be representable");
        assert!(remaining_until(deadline).is_none());
    }

    #[tokio::test]
    async fn test_run_with_lightpanda_deadline_enforces_timeout() {
        let deadline = Instant::now() + Duration::from_millis(25);
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            run_with_lightpanda_deadline(
                deadline,
                async {
                    sleep(Duration::from_millis(100)).await;
                    Ok::<(), String>(())
                },
                "Target domain initialization attempt exceeded the remaining startup deadline",
            ),
        )
        .await
        .expect("outer timeout should not fire")
        .unwrap_err();

        assert!(err.contains(
            "Timed out after 10000ms waiting for Lightpanda Target domain to initialize"
        ));
        assert!(err.contains("remaining startup deadline"));
    }

    #[tokio::test]
    async fn test_run_with_lightpanda_deadline_returns_operation_error() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let err = run_with_lightpanda_deadline(
            deadline,
            async { Err::<(), String>("Target.getTargets failed".to_string()) },
            "unused timeout context",
        )
        .await
        .unwrap_err();

        assert_eq!(err, "Target.getTargets failed");
    }

    #[test]
    fn test_lightpanda_target_init_timeout_includes_last_error() {
        let err = lightpanda_target_init_timeout(Some("Target.setDiscoverTargets failed"));
        assert!(err.contains(
            "Timed out after 10000ms waiting for Lightpanda Target domain to initialize"
        ));
        assert!(err.contains("Target.setDiscoverTargets failed"));
    }

    /// #213: navigating the relay's session tab to a `chrome-extension://` URL
    /// made it unrecoverable — not an error, just a dead tab that `tab select`
    /// could not revive. The predicate that names those pages already existed;
    /// it was only used to skip them during auto-connect, never as a guard on
    /// the navigation itself.
    #[test]
    fn privileged_chrome_pages_are_the_ones_navigate_must_refuse() {
        for url in [
            "chrome://settings/",
            "chrome-extension://abc123/popup.html",
            "devtools://devtools/bundled/inspector.html",
        ] {
            assert!(
                is_internal_chrome_target(url),
                "{url} must be recognised as privileged so navigate() refuses it"
            );
        }
        // Ordinary destinations must stay navigable — including about:blank,
        // which `tab new` relies on.
        for url in [
            "https://example.com",
            "http://localhost:3000",
            "about:blank",
        ] {
            assert!(!is_internal_chrome_target(url), "{url} must stay navigable");
        }
    }

    #[test]
    fn test_is_internal_chrome_target() {
        assert!(is_internal_chrome_target("chrome://newtab/"));
        assert!(is_internal_chrome_target(
            "chrome://omnibox-popup.top-chrome/"
        ));
        assert!(is_internal_chrome_target(
            "chrome-extension://abc123/popup.html"
        ));
        assert!(is_internal_chrome_target(
            "devtools://devtools/bundled/inspector.html"
        ));
        assert!(!is_internal_chrome_target("https://example.com"));
        assert!(!is_internal_chrome_target("http://localhost:3000"));
        assert!(!is_internal_chrome_target("about:blank"));
    }

    // -----------------------------------------------------------------------
    // poll_network_idle tests
    // -----------------------------------------------------------------------

    fn cdp_event(method: &str, session_id: &str, params: Value) -> CdpEvent {
        CdpEvent {
            method: method.to_string(),
            params,
            session_id: Some(session_id.to_string()),
            received_at: std::time::Instant::now(),
        }
    }

    /// Regression test for #846: when no network events arrive at all (e.g.
    /// page fully served from cache), poll_network_idle must NOT return
    /// instantly.  It should observe at least 500 ms of idle before resolving.
    #[tokio::test]
    async fn test_network_idle_no_events_does_not_return_instantly() {
        let (tx, mut rx) = broadcast::channel::<CdpEvent>(16);
        let session = "s1";

        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            poll_network_idle(session, &mut rx, Duration::from_secs(5)),
        )
        .await
        .expect("outer timeout should not fire");

        assert!(result.is_ok());
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(500),
            "network idle returned in {:?}, expected >= 500ms",
            elapsed
        );

        drop(tx);
    }

    /// Normal flow: requests start and finish, idle is detected after the last
    /// request completes and 500 ms of silence passes.
    #[tokio::test]
    async fn test_network_idle_after_requests_complete() {
        let (tx, mut rx) = broadcast::channel::<CdpEvent>(16);
        let session = "s1";

        let _keep_alive = tx.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(50)).await;
            let _ = tx.send(cdp_event(
                "Network.requestWillBeSent",
                session,
                json!({ "requestId": "r1" }),
            ));
            sleep(Duration::from_millis(100)).await;
            let _ = tx.send(cdp_event(
                "Network.loadingFinished",
                session,
                json!({ "requestId": "r1" }),
            ));
        });

        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            poll_network_idle(session, &mut rx, Duration::from_secs(5)),
        )
        .await
        .expect("outer timeout should not fire");

        assert!(result.is_ok());
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(500),
            "should wait >= 500ms after last request finishes, got {:?}",
            elapsed
        );
    }

    /// A new request arriving during the idle window resets the timer.
    #[tokio::test]
    async fn test_network_idle_resets_on_new_request() {
        let (tx, mut rx) = broadcast::channel::<CdpEvent>(16);
        let session = "s1";

        let _keep_alive = tx.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(50)).await;
            let _ = tx.send(cdp_event(
                "Network.requestWillBeSent",
                session,
                json!({ "requestId": "r1" }),
            ));
            sleep(Duration::from_millis(50)).await;
            let _ = tx.send(cdp_event(
                "Network.loadingFinished",
                session,
                json!({ "requestId": "r1" }),
            ));
            // Wait 200ms (< 500ms idle window), then fire another request
            sleep(Duration::from_millis(200)).await;
            let _ = tx.send(cdp_event(
                "Network.requestWillBeSent",
                session,
                json!({ "requestId": "r2" }),
            ));
            sleep(Duration::from_millis(100)).await;
            let _ = tx.send(cdp_event(
                "Network.loadingFinished",
                session,
                json!({ "requestId": "r2" }),
            ));
        });

        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            poll_network_idle(session, &mut rx, Duration::from_secs(5)),
        )
        .await
        .expect("outer timeout should not fire");

        assert!(result.is_ok());
        let elapsed = start.elapsed();
        // r2 finishes at ~400ms; idle should be detected at ~900ms
        assert!(
            elapsed >= Duration::from_millis(800),
            "should wait for idle after second request, got {:?}",
            elapsed
        );
    }

    /// When the overall timeout expires before idle is reached, the function
    /// returns an error.
    #[tokio::test]
    async fn test_network_idle_overall_timeout() {
        let (tx, mut rx) = broadcast::channel::<CdpEvent>(16);
        let session = "s1";

        // Keep sending requests so idle is never reached
        tokio::spawn(async move {
            for i in 0u64.. {
                let _ = tx.send(cdp_event(
                    "Network.requestWillBeSent",
                    session,
                    json!({ "requestId": format!("r{}", i) }),
                ));
                sleep(Duration::from_millis(100)).await;
            }
        });

        let result = poll_network_idle(session, &mut rx, Duration::from_millis(800)).await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("Timeout waiting for networkidle"));
    }
}

/// Whether an `eval` script may evaluate to a promise, which must be awaited
/// and so cannot run under `replMode`. An `async` function returns a promise
/// even when it never awaits, so `async` counts on its own.
///
/// `async` and `Promise` match as whole words only, so an identifier such as
/// `asyncData` or `myPromise` keeps replMode and can still be redeclared.
fn script_may_return_promise(script: &str) -> bool {
    if ["await", ".then(", "fetch("]
        .iter()
        .any(|needle| script.contains(needle))
    {
        return true;
    }
    static WORDS: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    WORDS
        .get_or_init(|| regex_lite::Regex::new(r"\b(async|Promise)\b").unwrap())
        .is_match(script)
}

#[cfg(test)]
mod eval_mode_tests {
    use super::script_may_return_promise;

    #[test]
    fn async_function_without_await_is_awaited() {
        assert!(script_may_return_promise(
            "(async () => { const x = {a: 1}; return x; })()"
        ));
        assert!(script_may_return_promise(
            "(async function () { let y = 1; return y; })()"
        ));
        assert!(!script_may_return_promise(
            "(() => { const x = {a: 1}; return x; })()"
        ));
        assert!(!script_may_return_promise("let asyncData = 1; asyncData"));
        assert!(!script_may_return_promise("const myPromise = 2; myPromise"));
        assert!(script_may_return_promise("new Promise(r => r(1))"));
    }
}

/// #486: a first tab whose record cannot be saved is held by the daemon before
/// any await, so dropping the connect future during its cleanup loses nothing.
#[cfg(test)]
mod first_tab_custody_tests {
    use super::*;
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    #[derive(Default)]
    struct Chrome {
        targets: Vec<String>,
        methods: Vec<String>,
        created: u32,
        hang_close: bool,
        /// Relay mode: `ABExt.tabPresence` never answers for a target whose
        /// close went through.
        hang_read_back: bool,
        closed: Vec<String>,
        /// Tab ids that differ from the default `10 + n`.
        moved: HashMap<String, i64>,
        /// Relay mode: on its close, T1 is not closed but moves to tab 22,
        /// and tab 11 now holds another target, T9.
        t1_moves_on_close: bool,
        /// Relay mode: answer this many read-backs of T1 after its close,
        /// then never answer again.
        t1_read_backs_answered: Option<u32>,
    }
    type Shared = Arc<(std::sync::Mutex<Chrome>, tokio::sync::Notify)>;

    fn reply(chrome: &Shared, req: &Value) -> Option<Value> {
        let mut c = chrome.0.lock().unwrap();
        c.methods
            .push(req["method"].as_str().unwrap_or("").to_string());
        let params = &req["params"];
        Some(match req["method"].as_str().unwrap_or("") {
            "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"main"}}}),
            "Page.createIsolatedWorld" => json!({"executionContextId":42}),
            "Target.getTargets" => json!({"targetInfos": c.targets.iter().map(|t| json!({
                "targetId": t, "type": "page", "title": t, "url": "about:blank",
                "attached": true, "browserContextId": "C1"})).collect::<Vec<_>>()}),
            "Target.createTarget" => {
                c.created += 1;
                let id = format!("T{}", c.created);
                c.targets.push(id.clone());
                json!({"targetId": id})
            }
            "Target.attachToTarget" => {
                json!({"sessionId": format!("S-{}", params["targetId"].as_str().unwrap_or(""))})
            }
            // The relay side (ab-connect 0.5.33): target `T<n>` is Chrome tab
            // `10 + n`. Listed is present; unlisted is absent only for the
            // exact tab id asked about.
            "ABExt.call" => json!({"result": [{"id": 1, "type": "normal"}]}),
            "ABExt.tabPresence" => {
                let target = params["targetId"].as_str().unwrap_or("").to_string();
                if c.hang_read_back && c.closed.contains(&target) {
                    chrome.1.notify_one();
                    return None;
                }
                if target == "T1" && c.closed.contains(&target) {
                    if let Some(left) = c.t1_read_backs_answered {
                        if left == 0 {
                            chrome.1.notify_one();
                            return None;
                        }
                        c.t1_read_backs_answered = Some(left - 1);
                    }
                }
                let moved = c.moved.clone();
                let tab_of = |t: &str| {
                    moved.get(t).copied().or_else(|| {
                        t.strip_prefix('T')
                            .and_then(|n| n.parse::<i64>().ok())
                            .map(|n| 10 + n)
                    })
                };
                let listed = c.targets.contains(&target);
                let (presence, tab) = match (listed, params["tabId"].as_i64()) {
                    (true, _) => ("present", tab_of(&target)),
                    (false, Some(tab)) if !c.targets.iter().any(|t| tab_of(t) == Some(tab)) => {
                        ("absent", Some(tab))
                    }
                    (false, tab) => ("unknown", tab),
                };
                json!({"tabPresenceVersion": 1, "targetId": target, "tabId": tab,
                       "presence": presence})
            }
            "Target.closeTarget" if c.hang_close => {
                chrome.1.notify_one();
                return None;
            }
            "Target.closeTarget" if c.t1_moves_on_close && params["targetId"] == "T1" => {
                c.closed.push("T1".to_string());
                c.moved.insert("T1".to_string(), 22);
                c.moved.insert("T9".to_string(), 11);
                c.targets.push("T9".to_string());
                json!({"success": false})
            }
            "Target.closeTarget" => {
                let id = params["targetId"].as_str().unwrap_or("").to_string();
                let had = c.targets.contains(&id);
                c.targets.retain(|t| *t != id);
                if had {
                    c.closed.push(id);
                }
                json!({"success": had})
            }
            _ => json!({}),
        })
    }

    async fn start() -> (Shared, String) {
        let chrome: Shared = Arc::new(Default::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let shared = chrome.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let chrome = shared.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(text) = msg else { continue };
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let Some(result) = reply(&chrome, &req) else {
                            continue;
                        };
                        let mut out = json!({"id": req["id"], "result": result});
                        if let Some(sid) = req.get("sessionId") {
                            out["sessionId"] = sid.clone();
                        }
                        if ws.send(Message::Text(out.to_string())).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (chrome, url)
    }

    /// A fresh relay session whose group already lists a tab it has no record
    /// of (the project's shared group can hold the user's own tab) must not
    /// probe, enable or drive it: page commands are refused, nothing runs in
    /// that tab. Before the fix the probe adopted it and `eval` ran there.
    #[tokio::test]
    async fn fresh_relay_session_never_drives_an_unrecorded_group_tab() {
        let (chrome, url) = start().await;
        chrome.0.lock().unwrap().targets = vec!["USER".to_string()];
        relay_for_test(true);
        let connected = BrowserManager::connect_cdp(&url).await;
        relay_for_test(false);
        let mgr = connected.unwrap();
        let error = mgr.active_session_id().unwrap_err();
        assert_eq!(error, NO_OWNED_TAB, "{error}");
        assert!(!mgr.owned_targets().contains("USER"));
        let state = chrome.0.lock().unwrap();
        assert!(
            !state
                .methods
                .iter()
                .any(|m| m == "Runtime.evaluate" || m == "Page.enable" || m == "Runtime.enable"),
            "the user's tab was probed or enabled: {:?}",
            state.methods
        );
    }

    /// `tab new`, `open --new-tab` and `click --new-tab` all end here.
    #[tokio::test]
    async fn a_relay_session_opens_no_privileged_page() {
        let (chrome, url) = start().await;
        for (relay, refused) in [(true, true), (false, false)] {
            relay_for_test(relay);
            let mut mgr = BrowserManager::connect_cdp(&url).await.unwrap();
            chrome.0.lock().unwrap().methods.clear();
            let mut errors = Vec::new();
            for page in [
                "chrome-extension://ciiljdlhdpfckdcfkphgmfalanpdejep/options.html",
                " Chrome://settings",
            ] {
                errors.push(mgr.tab_new(Some(page), None).await.err());
            }
            relay_for_test(false);
            let created = chrome
                .0
                .lock()
                .unwrap()
                .methods
                .iter()
                .any(|m| m == "Target.createTarget");
            assert_eq!(created, !refused, "relay {relay}");
            for error in errors {
                let error = error.unwrap_or_default();
                assert_eq!(error.contains("privileged Chrome page"), refused, "{error}");
            }
        }
    }

    /// A tab the session adopted is driven again by its next daemon (same
    /// session, same browser), and by no other session.
    #[tokio::test]
    async fn an_adopted_tab_survives_a_daemon_restart_of_its_own_session() {
        let guard =
            crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().expect("tempdir");
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            dir.path().to_str().expect("utf-8"),
        );
        guard.remove("XDG_RUNTIME_DIR");
        let (chrome, url) = start().await;
        chrome.0.lock().unwrap().targets = vec!["USER".to_string()];
        adoption_session_for_test(Some("adopter"));

        // First daemon: nothing recorded, so the tab is listed, not driven;
        // `tab adopt` takes it and the record keeps it.
        relay_for_test(true);
        let mut first = BrowserManager::connect_cdp(&url).await.unwrap();
        relay_for_test(false);
        assert_eq!(first.active_session_id().unwrap_err(), NO_OWNED_TAB);
        first.adopted_targets.insert("USER".to_string());
        first.sync_persisted_adopted_targets();
        drop(first);

        // The daemon restarted: the same session drives the tab again.
        relay_for_test(true);
        let second = BrowserManager::connect_cdp(&url).await;
        relay_for_test(false);
        let second = second.unwrap();
        let owned = second.owned_targets();
        let active = second.active_session_id().map(str::to_string);

        // Another session on the same browser does not inherit it.
        adoption_session_for_test(Some("someone-else"));
        relay_for_test(true);
        let other = BrowserManager::connect_cdp(&url).await;
        relay_for_test(false);
        adoption_session_for_test(None);
        let other = other.unwrap();

        assert!(owned.contains("USER"), "{owned:?}");
        assert_eq!(active.as_deref(), Ok("S-USER"));
        assert_eq!(other.active_session_id().unwrap_err(), NO_OWNED_TAB);
        assert!(!other.owned_targets().contains("USER"));
    }

    /// The same session's own recorded tab is still driven.
    #[test]
    fn group_tabs_present_at_connect_without_a_record_stay_foreign() {
        let created = HashSet::from(["MINE".to_string()]);
        let mut adopted = HashSet::new();
        let scoped = ["MINE".to_string(), "USER".to_string()];
        let foreign = unclaimed_scoped_targets(&scoped, &created, &adopted);
        assert_eq!(foreign, HashSet::from(["USER".to_string()]));
        // A later resync adopts a tab that appeared since (a pop-up), never
        // one that was already there.
        let live = ["MINE".to_string(), "USER".to_string(), "POPUP".to_string()];
        register_scoped_target_ownership(&live, &created, &mut adopted, &foreign);
        assert_eq!(adopted, HashSet::from(["POPUP".to_string()]));
        assert_eq!(
            tab_ownership(true, "USER", &created, &adopted),
            Some("foreign")
        );
    }

    #[tokio::test]
    async fn fresh_inventory_connection_never_creates_or_attaches_a_page() {
        for targets in [vec![], vec!["T1".to_string(), "T2".to_string()]] {
            let (chrome, url) = start().await;
            chrome.0.lock().unwrap().targets = targets.clone();
            let manager = BrowserManager::connect_cdp_for_inventory(&url)
                .await
                .unwrap();
            assert_eq!(manager.page_count(), 0);
            let inventory = manager
                .list_all_tabs(200, &TabListFilter::default(), None)
                .await
                .unwrap();
            assert_eq!(inventory["total"], targets.len());
            let state = chrome.0.lock().unwrap();
            assert_eq!(state.created, 0);
            assert!(
                state.methods.iter().all(|method| {
                    matches!(
                        method.as_str(),
                        "Target.getTargets" | "Browser.getWindowForTarget"
                    )
                }),
                "unexpected inventory commands: {:?}",
                state.methods
            );
        }
    }

    /// The record cannot be written, the cleanup close hangs, and the connect
    /// future is dropped mid-cleanup. The daemon still holds the right: the
    /// next connection to that browser takes the tab back as created, opens
    /// nothing new, and its verified close removes it.
    #[tokio::test]
    async fn a_connect_dropped_during_cleanup_keeps_the_held_right() {
        let (chrome, url) = start().await;
        chrome.0.lock().unwrap().hang_close = true;
        first_tab_save_fails_for_test(true);
        {
            let connect = BrowserManager::connect_cdp(&url);
            tokio::select! {
                r = connect => panic!("the cleanup close never answers: {:?}", r.err()),
                _ = chrome.1.notified() => {}
            }
            // Leaving the block drops the connect future mid-cleanup.
        }
        first_tab_save_fails_for_test(false);
        assert_eq!(
            first_tab::unsaved_for(&url),
            HashSet::from(["T1".to_string()]),
            "the right was lost with the dropped future"
        );
        assert_eq!(chrome.0.lock().unwrap().targets, vec!["T1".to_string()]);

        chrome.0.lock().unwrap().hang_close = false;
        let mut mgr = BrowserManager::connect_cdp(&url).await.unwrap();
        assert_eq!(chrome.0.lock().unwrap().created, 1, "opened another tab");
        assert!(mgr.created_target_ids().contains("T1"));
        assert!(
            first_tab::unsaved_for(&url).is_empty(),
            "saved again, so released"
        );
        let report = mgr.close_verified().await.unwrap();
        assert!(report.is_complete(), "{:?}", report.to_json());
        assert!(chrome.0.lock().unwrap().targets.is_empty());
    }

    /// Relay mode. The record cannot be written; the verifier's lookup learns
    /// T1 → Chrome tab 11; the close takes effect; the read-back never
    /// answers, and the connect future is dropped there (a dropped future, not
    /// a socket disconnect). The daemon still holds T1 and tab 11, and the
    /// verifier `close` uses proves T1 gone with that id, which it cannot
    /// without it. Nothing creates a tab after the first.
    #[tokio::test]
    async fn a_dropped_relay_cleanup_keeps_the_tab_id_it_learned() {
        let (chrome, url) = start().await;
        chrome.0.lock().unwrap().hang_read_back = true;
        relay_for_test(true);
        first_tab_save_fails_for_test(true);
        {
            let connect = BrowserManager::connect_cdp(&url);
            tokio::select! {
                r = connect => panic!("the read-back never answers: {:?}", r.err()),
                _ = chrome.1.notified() => {}
            }
            // Leaving the block drops the connect future during the read-back.
        }
        first_tab_save_fails_for_test(false);
        relay_for_test(false);
        assert!(
            chrome.0.lock().unwrap().targets.is_empty(),
            "the close took effect"
        );
        assert_eq!(
            first_tab::unsaved_for(&url),
            HashSet::from(["T1".to_string()])
        );
        assert_eq!(first_tab::tab_ids_for(&url).get("T1"), Some(&11));

        chrome.0.lock().unwrap().hang_read_back = false;
        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let held = HashSet::from(["T1".to_string()]);
        // Without the kept tab id the relay cannot tell.
        let blind =
            close_and_verify_targets(&client, &held, HashMap::new(), true, Duration::from_secs(5))
                .await;
        assert_ne!(blind.get("T1"), Some(&TabPresence::Absent), "{blind:?}");
        // With it, the same verifier proves the tab gone.
        let known = first_tab::tab_ids_for(&url);
        let verdicts =
            close_and_verify_targets(&client, &held, known, true, Duration::from_secs(5)).await;
        assert_eq!(
            verdicts.get("T1"),
            Some(&TabPresence::Absent),
            "{verdicts:?}"
        );
        assert_eq!(chrome.0.lock().unwrap().created, 1, "a tab was opened");
        first_tab::release_unsaved(&url, &held);
        first_tab::forget_tab_ids(&url, &held);
    }

    /// Protocol counter-example, relay mode (not a claim about real Chrome):
    /// the lookup learns T1 → tab 11; the close is not confirmed; a read-back
    /// returns Present(T1, 22) while tab 11 now holds another target (T9);
    /// the next read-back never answers and the connect future is dropped
    /// there (a dropped future, not a socket disconnect). The kept id must be
    /// 22: once T1 disappears, only (T1, 22) can prove it gone, while
    /// (T1, 11) stays unknown because tab 11 still exists.
    #[tokio::test]
    async fn a_dropped_relay_cleanup_keeps_the_tab_id_a_read_back_moved_it_to() {
        let (chrome, url) = start().await;
        {
            let mut c = chrome.0.lock().unwrap();
            c.t1_moves_on_close = true;
            c.t1_read_backs_answered = Some(1);
        }
        relay_for_test(true);
        first_tab_save_fails_for_test(true);
        {
            let connect = BrowserManager::connect_cdp(&url);
            tokio::select! {
                r = connect => panic!("the second read-back never answers: {:?}", r.err()),
                _ = chrome.1.notified() => {}
            }
            // Leaving the block drops the connect future in the second read-back.
        }
        first_tab_save_fails_for_test(false);
        relay_for_test(false);
        assert_eq!(
            first_tab::unsaved_for(&url),
            HashSet::from(["T1".to_string()])
        );
        assert_eq!(
            first_tab::tab_ids_for(&url).get("T1"),
            Some(&22),
            "the read-back's Present(T1, 22) was not kept"
        );

        // Later T1 (tab 22) disappears; T9 keeps tab 11.
        {
            let mut c = chrome.0.lock().unwrap();
            c.targets.retain(|t| t != "T1");
            c.t1_read_backs_answered = None;
            c.t1_moves_on_close = false;
        }
        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let held = HashSet::from(["T1".to_string()]);
        let stale = HashMap::from([("T1".to_string(), 11)]);
        let stale =
            close_and_verify_targets(&client, &held, stale, true, Duration::from_secs(5)).await;
        assert_ne!(stale.get("T1"), Some(&TabPresence::Absent), "{stale:?}");
        let kept = first_tab::tab_ids_for(&url);
        let verdicts =
            close_and_verify_targets(&client, &held, kept, true, Duration::from_secs(5)).await;
        assert_eq!(
            verdicts.get("T1"),
            Some(&TabPresence::Absent),
            "{verdicts:?}"
        );
        assert_eq!(chrome.0.lock().unwrap().created, 1, "a tab was opened");
        first_tab::release_unsaved(&url, &held);
        first_tab::forget_tab_ids(&url, &held);
    }
}

#[cfg(test)]
mod all_tabs_tests {
    use super::{
        bound_all_tabs, chrome_tab_handle, classify_relay_owner, finish_all_tabs_row,
        forced_owner_warning, parse_chrome_tab_handle, relay_all_tabs_row, HeldTab, RelayHoldings,
        TabListFilter, TabOwner, ALL_TABS_MAX_LIMIT,
    };
    use serde_json::{json, Value};
    use std::collections::HashMap;

    fn user() -> TabOwner {
        TabOwner::User
    }

    fn session(name: &str, live: bool) -> TabOwner {
        TabOwner::Session {
            name: Some(name.to_string()),
            live: Some(live),
        }
    }

    fn chrome_tab(id: i64, window: i64, index: i64) -> Value {
        json!({ "id": id, "windowId": window, "index": index, "active": index == 0,
                "title": format!("tab {id}"), "url": format!("https://x.example/{id}?token=s3cret"),
                "pinned": false, "incognito": false, "discarded": false, "groupId": -1 })
    }

    #[test]
    fn chrome_tab_handles_round_trip_and_reject_anything_else() {
        assert_eq!(parse_chrome_tab_handle("chrome-tab:12"), Some(12));
        assert_eq!(parse_chrome_tab_handle(" chrome-tab:0 "), Some(0));
        assert_eq!(chrome_tab_handle(12), "chrome-tab:12");
        for bad in [
            "chrome-tab:",
            "chrome-tab:-1",
            "chrome-tab:x",
            "t2",
            "12",
            "ABCDEF",
        ] {
            assert_eq!(parse_chrome_tab_handle(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_user_tab_row_says_whose_it_is_and_how_to_act_on_it() {
        let mut tab = chrome_tab(5, 1, 2);
        tab["pinned"] = json!(true);
        let row = relay_all_tabs_row(&tab, None, None, user()).unwrap();
        assert_eq!(row["handle"], "chrome-tab:5");
        assert_eq!(row["chromeTabId"], 5);
        assert_eq!(row["windowId"], 1);
        assert_eq!(row["active"], false);
        assert_eq!(row["pinned"], true);
        assert_eq!(row["incognito"], false);
        assert!(row.get("groupId").is_none(), "{row}");
        assert!(row.get("targetId").is_none(), "{row}");
        assert!(row.get("tabId").is_none(), "{row}");
        // The url is as Chrome reports it, token included.
        assert_eq!(row["url"], "https://x.example/5?token=s3cret");
        assert_eq!(row["ownership"], "foreign");
        assert_eq!(row["owner"], json!({ "kind": "user" }));
        assert_eq!(row["ownerLabel"], "the user");
        assert_eq!(row["needsForce"], true);
        assert_eq!(row["actOn"], "--tab chrome-tab:5 --force");
    }

    #[test]
    fn the_sessions_own_tab_needs_no_force() {
        let held = HeldTab {
            tab_ref: Some("t2".to_string()),
            target_id: "T2".to_string(),
            ownership: "created",
            forced: false,
        };
        let row =
            relay_all_tabs_row(&chrome_tab(7, 3, 0), Some(&held), Some("T2"), user()).unwrap();
        assert_eq!(row["tabId"], "t2");
        assert_eq!(row["targetId"], "T2");
        assert_eq!(row["ownership"], "created");
        assert_eq!(row["owner"], json!({ "kind": "self" }));
        assert_eq!(row["ownerLabel"], "this session");
        assert!(row.get("needsForce").is_none(), "{row}");
        let forced = HeldTab {
            ownership: "adopted",
            forced: true,
            ..held
        };
        let row = relay_all_tabs_row(&chrome_tab(7, 3, 0), Some(&forced), None, user()).unwrap();
        assert_eq!(row["forced"], true);
        assert_eq!(row["owner"]["kind"], "self");
    }

    #[test]
    fn long_titles_and_urls_are_cut_and_flagged() {
        let mut row = json!({ "handle": "T" });
        let title = "é".repeat(1000);
        let url = format!("https://a.example/{}", "q".repeat(5000));
        finish_all_tabs_row(&mut row, &title, &url, None, user());
        assert_eq!(row["title"].as_str().unwrap().chars().count(), 300);
        assert_eq!(row["url"].as_str().unwrap().chars().count(), 2048);
        assert_eq!(row["titleCut"], true);
        assert_eq!(row["urlCut"], true);
    }

    #[test]
    fn filters_validate_their_shape_and_require_all() {
        let filter = TabListFilter::from_command(&json!({
            "all": true,
            "match": ["Mail"],
            "host": ["Example.COM"],
            "owner": ["user"],
        }))
        .unwrap();
        assert_eq!(filter.match_terms, vec!["mail"]);
        assert_eq!(filter.hosts, vec!["example.com"]);
        assert_eq!(filter.owners, vec!["user"]);
        assert_eq!(
            filter.to_json(),
            json!({
                "match":["mail"], "host":["example.com"], "owner":["user"]
            })
        );
        for bad in [
            json!({"match": ["mail"]}),
            json!({"all": true, "match": "mail"}),
            json!({"all": true, "match": [""]}),
            json!({"all": true, "match": ["  "]}),
            json!({"all": true, "match": []}),
            json!({"all": true, "owner": []}),
            json!({"all": true, "host": null}),
            json!({"all": true, "host": ["https://example.com/x"]}),
            json!({"all": true, "host": ["*.example.com"]}),
            json!({"all": true, "host": ["example.com/"]}),
            json!({"all": true, "host": ["example.com."]}),
            json!({"all": true, "host": ["."]}),
            json!({"all": true, "host": ["example.com:443"]}),
            json!({"all": true, "owner": ["everyone"]}),
        ] {
            assert!(TabListFilter::from_command(&bad).is_err(), "{bad}");
        }
        assert!(TabListFilter::from_command(&json!({"all": true}))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn tab_list_rejects_unknown_fields_even_alongside_valid_filters() {
        for (key, cmd) in [
            ("hosts", json!({"all":true, "hosts":["docs.example"]})),
            ("hots", json!({"all":true, "hots":null})),
            (
                "domain",
                json!({"all":true, "match":["report"], "domain":["docs.example"]}),
            ),
        ] {
            let error = TabListFilter::from_command(&cmd).unwrap_err();
            assert!(error.contains(key), "{error}");
        }
    }

    #[test]
    fn host_filter_matches_unicode_and_ascii_labels_at_dot_boundaries() {
        let filter = TabListFilter::from_command(&json!({
            "all": true,
            "host": ["bücher.example"],
        }))
        .unwrap();
        assert_eq!(filter.hosts, vec!["xn--bcher-kva.example"]);
        assert!(filter.matches_text("", "https://www.xn--bcher-kva.example/a"));
        assert!(filter.matches_text("", "https://bücher.example/a"));
        assert!(!filter.matches_text("", "https://notbücher.example/a"));
        assert!(!filter.matches_text("", "https://other.example/?next=bücher.example"));
    }

    #[test]
    fn host_filter_normalizes_case_and_rejects_urls_paths_and_trailing_dots() {
        let filter = TabListFilter::from_command(&json!({
            "all": true,
            "host": ["WWW.Example.COM"],
        }))
        .unwrap();
        assert_eq!(filter.hosts, vec!["www.example.com"]);
        for bad in [
            "example.com/",
            "example.com.",
            ".",
            "/",
            "example.com:443",
            "example.com:80",
            "example.com:",
            "@example.com",
            ".example.com",
            "ex..com",
            "%2a.example.com",
            "http://example.com",
            "example.com?q=1",
            "example.com#x",
            "example.com\\",
        ] {
            assert!(
                TabListFilter::from_command(&json!({"all": true, "host": [bad]})).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn host_filter_takes_ip_addresses_and_underscores() {
        let hosts = |host: &str| {
            TabListFilter::from_command(&json!({"all": true, "host": [host]})).unwrap()
        };
        for host in ["::1", "[::1]", "[0:0:0:0:0:0:0:1]"] {
            let filter = hosts(host);
            assert_eq!(filter.hosts, vec!["[::1]"], "{host}");
            assert!(filter.matches_text("", "http://[::1]:3000/a"));
            assert!(!filter.matches_text("", "http://[::2]/"));
            assert!(!filter.matches_text("", "http://localhost/"));
        }
        let v4 = hosts("127.0.0.1");
        assert!(v4.matches_text("", "http://127.0.0.1:8080/"));
        assert!(!v4.matches_text("", "http://127.0.0.11/"));
        let internal = hosts("My_App.internal");
        assert!(internal.matches_text("", "http://my_app.internal/"));
        assert!(internal.matches_text("", "http://a.my_app.internal/"));
        assert!(!internal.matches_text("", "http://notmy_app.internal/"));
        for bad in ["[::1", "::1]", "[::1]:3000", "[example.com]"] {
            assert!(
                TabListFilter::from_command(&json!({"all": true, "host": [bad]})).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn match_is_literal_case_insensitive_title_or_url_text() {
        let filter = TabListFilter {
            match_terms: vec!["quarterly report".to_string()],
            ..Default::default()
        };
        assert!(filter.matches_text("Quarterly Report", "https://x.example/"));
        assert!(!filter.matches_text("notes", "https://x.example/"));
        assert!(!filter.matches_text("quarterly", "https://x.example/report"));
        assert!(!filter.matches_text("", "https://x.example/quarterly%20report"));

        let url_filter = TabListFilter {
            match_terms: vec!["report".to_string()],
            ..Default::default()
        };
        assert!(url_filter.matches_text("notes", "https://x.example/report"));
        assert!(!url_filter.matches_text("notes", "https://x.example/other"));

        let long_title = format!("{}needle", "x".repeat(400));
        let long_url = format!("https://example.com/{}needle", "q".repeat(3000));
        let filter = TabListFilter {
            match_terms: vec!["needle".to_string()],
            ..Default::default()
        };
        assert!(filter.matches_text(&long_title, ""));
        assert!(filter.matches_text("", &long_url));
    }

    #[test]
    fn substring_matches_do_not_depend_on_the_position_of_greek_sigma() {
        for term in ["Σ", "σ", "ς"] {
            let filter = TabListFilter::from_command(&json!({"all":true, "match":[term]})).unwrap();
            assert!(filter.matches_text("ΟΣ", ""));
            assert!(filter.matches_text("ος", ""));
            assert!(filter.matches_text("", "https://example.com/ΟΣ"));
            assert!(!filter.matches_text("Ο", ""));
            assert_eq!(filter.to_json()["match"], json!(["σ"]));
        }
    }

    #[test]
    fn host_filter_matches_exact_host_and_dot_boundary_subdomains_only() {
        let filter = TabListFilter {
            hosts: vec!["example.com".to_string()],
            ..Default::default()
        };
        for url in [
            "https://example.com/",
            "https://www.example.com/path",
            "https://deep.a.example.com/path",
            "https://EXAMPLE.COM:8443/path",
            "https://example.com./path",
        ] {
            assert!(filter.matches_text("", url), "{url}");
        }
        for url in [
            "https://badexample.com/",
            "https://example.com.evil/",
            "https://notexample.com/",
            "about:blank",
            "file:///tmp/page.html",
        ] {
            assert!(!filter.matches_text("", url), "{url}");
        }
        let docs = TabListFilter {
            hosts: vec!["docs.example".to_string()],
            ..Default::default()
        };
        assert!(docs.matches_text("", "https://www.docs.example/"));
        assert!(!docs.matches_text("", "https://baddocs.example/"));
    }

    #[test]
    fn owner_filter_and_the_three_filters_combine_with_and() {
        let combined = TabListFilter {
            match_terms: vec!["report".to_string()],
            hosts: vec!["docs.example".to_string()],
            owners: vec!["user".into()],
        };
        assert!(combined.matches_text("Title", "https://docs.example/report"));
        assert!(!combined.matches_text("Title", "https://other.example/report"));
        assert!(!combined.matches_text("Title", "https://docs.example/other"));
        assert!(combined.matches_owner(&TabOwner::User));
        assert!(!combined.matches_owner(&TabOwner::This));
        assert!(!combined.matches_owner(&session("alpha", true)));

        let self_only = TabListFilter {
            owners: vec!["self".into()],
            ..Default::default()
        };
        assert!(self_only.matches_owner(&TabOwner::This));
        assert!(!self_only.matches_owner(&session("alpha", true)));
        let session_only = TabListFilter {
            owners: vec!["session".into()],
            ..Default::default()
        };
        assert!(session_only.matches_owner(&session("alpha", false)));
        assert!(!session_only.matches_owner(&TabOwner::User));

        let repeated = TabListFilter {
            match_terms: vec!["report".to_string(), "invoice".to_string()],
            hosts: vec!["docs.example".to_string(), "files.example".to_string()],
            owners: vec!["self".into(), "user".into()],
        };
        assert!(repeated.matches_text("Quarterly report", "https://docs.example/"));
        assert!(repeated.matches_text("", "https://files.example/invoice"));
        assert!(!repeated.matches_text("Other", "https://docs.example/other"));
        assert!(!repeated.matches_text("Report", "https://other.example/report"));
        assert!(repeated.matches_owner(&TabOwner::This));
        assert!(repeated.matches_owner(&TabOwner::User));
        assert!(!repeated.matches_owner(&session("alpha", true)));
    }

    #[test]
    fn direct_cdp_counts_matches_beyond_the_window_lookup_budget() {
        let rows = (0..ALL_TABS_MAX_LIMIT)
            .map(|index| json!({"windowId": 1, "index": index}))
            .collect();
        let out = bound_all_tabs(rows, 2, "cdp:Target.getTargets", 5);
        assert_eq!(out["total"], 1005);
        assert_eq!(out["shown"], 2);
        assert_eq!(out["omitted"], 1003);
        assert_eq!(out["windows"], 1);
        assert_eq!(out["windowsPartial"], true);
        assert!(out["leftOut"]
            .as_str()
            .unwrap()
            .contains("1003 tab(s) not listed"));
    }

    #[test]
    fn owners_come_from_records_then_groups_then_extension_ownership() {
        let state = json!({
            "ownedTabs": [10, 11, 12],
            "groups": [{ "name": "builder", "id": 900 }],
            "attachedTargets": [
                { "targetId": "TA", "tabId": 10, "attached": true },
                { "targetId": "TU", "tabId": 20, "attached": true },
            ],
        });
        let holdings = RelayHoldings::from_state(Some(&state));
        let records: HashMap<String, String> = [("TA".to_string(), "alpha".to_string())]
            .into_iter()
            .collect();
        let live = |s: &str| s == "alpha";
        assert_eq!(
            holdings.owner_of(10, None, &records, live),
            session("alpha", true)
        );
        assert_eq!(
            holdings.owner_of(11, Some(900), &records, live),
            TabOwner::Session {
                name: Some("builder".to_string()),
                live: None
            }
        );
        assert_eq!(
            holdings.owner_of(12, None, &records, live),
            TabOwner::Session {
                name: None,
                live: None
            }
        );
        // Attached but nobody's record and not an agent tab: the user's.
        assert_eq!(holdings.owner_of(20, None, &records, live), user());
        assert_eq!(holdings.owner_of(30, Some(5), &records, live), user());
        // No state at all: everyone is the user, nothing is invented.
        let none = RelayHoldings::from_state(None);
        assert_eq!(none.owner_of(10, Some(900), &records, live), user());
        assert_eq!(
            classify_relay_owner(false, Some("beta"), None, |_| false),
            session("beta", false)
        );
    }

    #[test]
    fn owner_labels_and_json_are_the_same_three_kinds() {
        assert_eq!(TabOwner::This.to_json(), json!({ "kind": "self" }));
        assert_eq!(
            session("alpha", true).to_json(),
            json!({ "kind": "session", "session": "alpha", "live": true })
        );
        assert_eq!(session("alpha", true).label(), "session alpha (live)");
        assert_eq!(
            session("alpha", false).label(),
            "session alpha (not running)"
        );
        assert_eq!(user().to_json(), json!({ "kind": "user" }));
        assert!(forced_owner_warning(&session("alpha", true))
            .unwrap()
            .contains("running now"));
        assert!(forced_owner_warning(&session("alpha", false)).is_some());
        assert_eq!(forced_owner_warning(&user()), None);
        assert_eq!(forced_owner_warning(&TabOwner::This), None);
    }

    #[test]
    fn rows_are_ordered_self_then_sessions_by_name_then_user_by_window_and_index() {
        let row = |id: i64, window: i64, index: i64, owner: TabOwner| {
            relay_all_tabs_row(&chrome_tab(id, window, index), None, None, owner).unwrap()
        };
        let held = HeldTab {
            tab_ref: Some("t1".to_string()),
            target_id: "M".to_string(),
            ownership: "created",
            forced: false,
        };
        let mine = relay_all_tabs_row(&chrome_tab(1, 9, 4), Some(&held), None, user()).unwrap();
        let rows = vec![
            row(2, 2, 1, user()),
            row(3, 1, 3, session("zeta", true)),
            row(4, 1, 0, user()),
            row(
                5,
                1,
                0,
                TabOwner::Session {
                    name: None,
                    live: None,
                },
            ),
            row(6, 2, 0, session("alpha", false)),
            mine,
            row(7, 1, 1, session("alpha", false)),
            row(8, 2, 0, user()),
        ];
        let out = bound_all_tabs(rows, 100, "test", 0);
        let order: Vec<i64> = out["browserTabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["chromeTabId"].as_i64().unwrap())
            .collect();
        assert_eq!(order, vec![1, 7, 6, 3, 5, 4, 8, 2]);
        assert_eq!(out["total"], 8);
        assert_eq!(out["omitted"], 0);
        assert_eq!(out["windows"], 3);
        assert_eq!(out["readOnly"], true);
        assert!(out["forceHint"].as_str().unwrap().contains("--force"));
        assert!(out.get("leftOut").is_none());
    }

    #[test]
    fn the_listing_is_bounded_and_says_what_it_left_out() {
        let rows: Vec<Value> = (0..250)
            .map(|i| relay_all_tabs_row(&chrome_tab(i, 1, i), None, None, user()).unwrap())
            .collect();
        let out = bound_all_tabs(rows, 200, "test", 0);
        assert_eq!(out["shown"], 200);
        assert_eq!(out["omitted"], 50);
        assert_eq!(out["browserTabs"].as_array().unwrap().len(), 200);
        let left = out["leftOut"].as_str().unwrap();
        assert!(left.contains("50 tab(s) not listed"), "{left}");
        assert!(left.contains(&ALL_TABS_MAX_LIMIT.to_string()), "{left}");
    }
}

/// #506: a file streamed over a fake relay that behaves like the page and the
/// extension's transport — every command it receives must fit a native
/// messaging message, every reply stays small, the bytes arrive exactly, and
/// two sessions' streams to one browser never interleave.
#[cfg(test)]
mod relay_upload_tests {
    use super::*;
    use crate::native::upload;
    use base64::Engine;
    use futures_util::{SinkExt, StreamExt};
    use sha2::Digest;
    use tokio_tungstenite::tungstenite::Message;

    /// The cap on one native-messaging message from the host to the
    /// extension; every relayed command crosses it.
    const NATIVE_MESSAGE_CAP: usize = 1024 * 1024;

    #[derive(Default)]
    struct Page {
        /// Upload buffers: object id -> files of (name, size, bytes).
        buffers: HashMap<String, Vec<(String, u64, Vec<u8>)>>,
        /// Object group -> the buffer created in it.
        groups: HashMap<String, String>,
        /// What was attached: (name, type-less sha256, size).
        attached: Vec<(String, String, u64)>,
        largest_command: usize,
        largest_reply: usize,
        chunks: usize,
        /// Set when a chunk arrived for one upload while another was open.
        interleaved: bool,
        /// Drop every buffer after this many chunks (a navigation).
        navigate_after_chunks: Option<usize>,
        chunk_delay: Duration,
        invalid_input: bool,
        native_error: Option<String>,
        native_calls: usize,
        /// Parameters of the last `DOM.setFileInputFiles`.
        native_params: Value,
        consumed_input: bool,
    }
    type Shared = Arc<std::sync::Mutex<Page>>;

    /// What the fake page answers for a `Runtime.callFunctionOn`: upload
    /// buffers are remote objects, keyed here by their (fake) object id.
    fn call_reply(page: &Shared, params: &Value) -> Result<Value, String> {
        let mut p = page.lock().unwrap();
        let function = params["functionDeclaration"].as_str().unwrap_or("");
        let target = params["objectId"].as_str().unwrap_or("").to_string();
        let gone = || "Could not find object with given id".to_string();
        if function.contains("if (!el || el.tagName !== 'INPUT' || el.type !== 'file') return -1") {
            let count = if p.invalid_input {
                -1
            } else if p.consumed_input {
                0
            } else {
                p.attached.len() as i64
            };
            return Ok(json!({"result":{"type":"number","value":count}}));
        }
        if function == upload::BEGIN_FUNCTION {
            let key = format!("buf-{}", p.groups.len() + 1);
            let group = params["objectGroup"].as_str().unwrap_or("").to_string();
            p.groups.insert(group, key.clone());
            p.buffers.insert(key.clone(), Vec::new());
            return Ok(json!({"result": {"type": "object", "objectId": key}}));
        }
        if function.contains("this.files.push(") {
            let name_at = function.find("name: ").unwrap() + "name: ".len();
            let name: String = serde_json::Deserializer::from_str(&function[name_at..])
                .into_iter::<String>()
                .next()
                .unwrap()
                .unwrap();
            let size_at = function.find("size: ").unwrap() + "size: ".len();
            let size: u64 = function[size_at..]
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let files = p.buffers.get_mut(&target).ok_or_else(gone)?;
            files.push((name, size, Vec::new()));
            let n = files.len();
            return Ok(json!({"result": {"type": "number", "value": n}}));
        }
        if let Some(at) = function.find("const b = '") {
            p.chunks += 1;
            if p.navigate_after_chunks == Some(p.chunks) {
                p.buffers.clear();
            }
            if p.buffers.len() > 1 {
                p.interleaved = true;
            }
            let b64 = &function[at + "const b = '".len()..];
            let b64 = &b64[..b64.find('\'').unwrap()];
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap();
            let file = p
                .buffers
                .get_mut(&target)
                .and_then(|f| f.last_mut())
                .ok_or_else(gone)?;
            file.2.extend_from_slice(&bytes);
            let got = file.2.len();
            return Ok(json!({"result": {"type": "number", "value": got}}));
        }
        // The attach, on the target element, with the buffer as argument.
        let key = params["arguments"][0]["objectId"].as_str().unwrap_or("");
        let files = p.buffers.remove(key).ok_or_else(gone)?;
        let n = files.len();
        for (name, size, bytes) in files {
            assert_eq!(bytes.len() as u64, size, "assembled size of {name}");
            let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
            p.attached.push((name, sha, size));
        }
        Ok(json!({"result": {"type": "string", "value": format!("input:{n}")}}))
    }

    fn release_reply(page: &Shared, params: &Value) -> Value {
        let mut p = page.lock().unwrap();
        let group = params["objectGroup"].as_str().unwrap_or("");
        if let Some(key) = p.groups.get(group).cloned() {
            p.buffers.remove(&key);
        }
        json!({})
    }

    async fn start(page: Shared) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let page = page.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(text) = msg else { continue };
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let delay = {
                            let mut p = page.lock().unwrap();
                            p.largest_command = p.largest_command.max(text.len());
                            p.chunk_delay
                        };
                        let mut out = if text.len() > NATIVE_MESSAGE_CAP {
                            json!({"id": req["id"], "error": {"code": -32000,
                                "message": "message exceeds the native messaging cap"}})
                        } else {
                            let result = match req["method"].as_str().unwrap_or("") {
                                "Runtime.callFunctionOn" => {
                                    let function =
                                        req["params"]["functionDeclaration"].as_str().unwrap_or("");
                                    if function.contains("const b = '") && !delay.is_zero() {
                                        tokio::time::sleep(delay).await;
                                    }
                                    call_reply(&page, &req["params"])
                                }
                                "DOM.describeNode" => Ok(json!({"node":{"backendNodeId":42}})),
                                "DOM.setFileInputFiles" => {
                                    let mut p = page.lock().unwrap();
                                    p.native_calls += 1;
                                    p.native_params = req["params"].clone();
                                    Err(p
                                        .native_error
                                        .clone()
                                        .unwrap_or_else(|| "Not allowed".into()))
                                }
                                "Runtime.releaseObjectGroup" => {
                                    Ok(release_reply(&page, &req["params"]))
                                }
                                _ => Ok(json!({})),
                            };
                            match result {
                                Ok(result) => json!({"id": req["id"], "result": result}),
                                Err(message) => json!({"id": req["id"],
                                    "error": {"code": -32000, "message": message}}),
                            }
                        };
                        if let Some(sid) = req.get("sessionId") {
                            out["sessionId"] = sid.clone();
                        }
                        let reply = out.to_string();
                        {
                            let mut p = page.lock().unwrap();
                            p.largest_reply = p.largest_reply.max(reply.len());
                        }
                        if ws.send(Message::Text(reply.into())).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        url
    }

    async fn manager(url: &str) -> BrowserManager {
        BrowserManager {
            client: Arc::new(CdpClient::connect(url).await.unwrap()),
            setup_pending: true,
            connect_scratch: None,
            browser_process: None,
            ws_url: url.to_string(),
            pages: Vec::new(),
            active_page_index: 0,
            default_timeout_ms: 25_000,
            download_path: None,
            ignore_https_errors: false,
            visited_origins: HashSet::new(),
            created_targets: HashSet::new(),
            adopted_targets: HashSet::new(),
            foreign_at_connect: HashSet::new(),
            requested_page_targets: HashSet::new(),
            forced_targets: HashMap::new(),
            kept_targets: HashSet::new(),
            dropped_chrome_tabs: HashMap::new(),
            persisted_chrome_tabs: Default::default(),
            persisted_adopted: Default::default(),
            named_adoptions: HashSet::new(),
            dropped_tabs: HashMap::new(),
            close_sent: HashSet::new(),
            active_target_id: None,
            relay_target_misses: HashMap::new(),
            listing_aliases: HashMap::new(),
            relay_scoped: false,
            next_tab_id: 1,
            lost_tab_refs: Vec::new(),
            capture_console: false,
        }
    }

    fn file_of(dir: &std::path::Path, name: &str, len: usize) -> (String, String) {
        let path = dir.join(name);
        // Varied bytes, so a dropped, repeated or reordered chunk changes the hash.
        let bytes: Vec<u8> = (0..len)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[(i % 4) as usize])
            .collect();
        std::fs::write(&path, &bytes).unwrap();
        (
            path.display().to_string(),
            format!("{:x}", sha2::Sha256::digest(&bytes)),
        )
    }

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cu-relay-upload-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn resolved_file_targets_share_the_relay_fallback_and_keep_verification_warnings() {
        for (consumed, message) in [
            (false, "Not allowed"),
            (true, "Not allowed"),
            (false, r#"{"code":-32000,"message":"Not allowed"}"#),
        ] {
            let page = Arc::new(std::sync::Mutex::new(Page {
                consumed_input: consumed,
                native_error: Some(message.into()),
                ..Default::default()
            }));
            let url = start(page.clone()).await;
            let mgr = manager(&url).await;
            let dir = scratch();
            let (path, sha) = file_of(&dir, "cover.png", 8193);
            let result = mgr
                .upload_files_to_input_object("OBJ", &[path], "S1")
                .await
                .unwrap();
            let p = page.lock().unwrap();
            assert_eq!(p.native_calls, 1);
            assert_eq!(p.attached, vec![("cover.png".into(), sha, 8193)]);
            assert_eq!(result.attached_count, Some(if consumed { 0 } else { 1 }));
            assert_eq!(result.warning.is_some(), consumed);
            assert_eq!(result.delivery.as_ref().unwrap()["via"], "relay-stream");
            assert!(p.buffers.is_empty());
            drop(p);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A node number can be used again by the next page's renderer; the checked
    /// object cannot.
    #[tokio::test]
    async fn a_pinned_delivery_names_the_checked_object_and_no_node_number() {
        for pinned in [true, false] {
            let page = Arc::new(std::sync::Mutex::new(Page::default()));
            let url = start(page.clone()).await;
            let mgr = manager(&url).await;
            let dir = scratch();
            let (path, _) = file_of(&dir, "cover.png", 16);
            mgr.deliver_files("OBJ", &[path.clone()], "S1", pinned)
                .await
                .unwrap();
            let expected = if pinned {
                json!({ "files": [path], "objectId": "OBJ" })
            } else {
                json!({ "files": [path], "backendNodeId": 42 })
            };
            assert_eq!(page.lock().unwrap().native_params, expected);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_nonfile_target_is_refused_before_delivery() {
        let page = Arc::new(std::sync::Mutex::new(Page {
            invalid_input: true,
            ..Default::default()
        }));
        let url = start(page.clone()).await;
        let mgr = manager(&url).await;
        let result = mgr
            .upload_files_to_input_object("OBJ", &["unused.png".into()], "S1")
            .await;
        assert!(result.unwrap_err().contains("not a file input"));
        let p = page.lock().unwrap();
        assert_eq!(p.native_calls, 0);
        assert_eq!(p.chunks, 0);
        assert!(p.attached.is_empty());
    }

    #[tokio::test]
    async fn an_unexpected_native_error_does_not_replay_an_unconfirmed_upload() {
        for message in [
            "Could not find node with given id",
            "Could not read file Not allowed.png",
        ] {
            let page = Arc::new(std::sync::Mutex::new(Page {
                native_error: Some(message.into()),
                ..Default::default()
            }));
            let url = start(page.clone()).await;
            let mgr = manager(&url).await;
            let result = mgr
                .upload_files_to_input_object("OBJ", &["unused.png".into()], "S1")
                .await;
            let error = result.unwrap_err();
            assert!(error.starts_with("action_outcome_unknown:"));
            assert!(!crate::error_envelope::classify_error(&error).retryable);
            let p = page.lock().unwrap();
            assert_eq!(p.native_calls, 1);
            assert_eq!(p.chunks, 0);
            assert!(p.attached.is_empty());
        }
    }

    #[tokio::test]
    async fn a_large_file_arrives_byte_exact_in_small_messages() {
        let page: Shared = Default::default();
        let url = start(page.clone()).await;
        let mgr = manager(&url).await;
        let dir = scratch();
        // 12 MiB plus a ragged tail: 33 chunks, the last one short.
        let len = 12 * 1024 * 1024 + 12_345;
        let (path, sha) = file_of(&dir, "clip.mp4", len);
        let delivery = mgr
            .upload_files_via_page("OBJ".into(), std::slice::from_ref(&path), "S1", false)
            .await
            .unwrap();
        let p = page.lock().unwrap();
        assert_eq!(p.attached, vec![("clip.mp4".to_string(), sha, len as u64)]);
        assert_eq!(p.chunks, len.div_ceil(upload::CHUNK_BYTES));
        assert!(p.buffers.is_empty(), "the page buffer was not released");
        assert!(
            p.largest_command < NATIVE_MESSAGE_CAP - 64 * 1024,
            "a command of {} bytes leaves too little room under the cap",
            p.largest_command
        );
        // The regression: each reply used to echo everything sent so far.
        assert!(
            p.largest_reply < 512,
            "largest reply {} bytes",
            p.largest_reply
        );
        assert_eq!(delivery["via"], "relay-stream");
        assert_eq!(delivery["bytes"], len as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn several_files_and_an_empty_one_arrive_in_order() {
        let page: Shared = Default::default();
        let url = start(page.clone()).await;
        let mgr = manager(&url).await;
        let dir = scratch();
        let (a, sha_a) = file_of(&dir, "a.png", upload::CHUNK_BYTES);
        let (b, sha_b) = file_of(&dir, "b.txt", 0);
        let (c, sha_c) = file_of(&dir, "c.pdf", upload::CHUNK_BYTES + 1);
        mgr.upload_files_via_page("OBJ".into(), &[a, b, c], "S1", false)
            .await
            .unwrap();
        let p = page.lock().unwrap();
        assert_eq!(
            p.attached,
            vec![
                ("a.png".to_string(), sha_a, upload::CHUNK_BYTES as u64),
                ("b.txt".to_string(), sha_b, 0),
                ("c.pdf".to_string(), sha_c, upload::CHUNK_BYTES as u64 + 1),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_page_that_navigates_mid_upload_fails_the_upload() {
        let page: Shared = Default::default();
        page.lock().unwrap().navigate_after_chunks = Some(3);
        let url = start(page.clone()).await;
        let mgr = manager(&url).await;
        let dir = scratch();
        let (path, _) = file_of(&dir, "clip.mp4", 6 * upload::CHUNK_BYTES);
        let err = mgr
            .upload_files_via_page("OBJ".into(), &[path], "S1", false)
            .await
            .unwrap_err();
        assert!(err.contains("relay upload (chunk) failed after"), "{err}");
        assert!(err.contains("navigate"), "{err}");
        let p = page.lock().unwrap();
        assert!(p.attached.is_empty());
        assert_eq!(
            p.chunks, 3,
            "kept streaming into a page that lost the buffer"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_file_fails_before_anything_is_sent() {
        let page: Shared = Default::default();
        let url = start(page.clone()).await;
        let mgr = manager(&url).await;
        let err = mgr
            .upload_files_via_page(
                "OBJ".into(),
                &["/nonexistent/cu-506/clip.mp4".to_string()],
                "S1",
                false,
            )
            .await
            .unwrap_err();
        assert!(
            err.starts_with("cannot read /nonexistent/cu-506/clip.mp4"),
            "{err}"
        );
        assert_eq!(page.lock().unwrap().largest_command, 0);
    }

    /// Three sessions upload to one browser at once: each waits its turn, all
    /// arrive intact, and no two streams ever run together.
    #[tokio::test]
    async fn concurrent_uploads_to_one_browser_take_turns() {
        let page: Shared = Default::default();
        page.lock().unwrap().chunk_delay = Duration::from_millis(5);
        let url = start(page.clone()).await;
        let dir = scratch();
        let mut tasks = Vec::new();
        let mut want = Vec::new();
        for (i, chunks) in [6usize, 3, 9].into_iter().enumerate() {
            let name = format!("clip{i}.mp4");
            let len = chunks * upload::CHUNK_BYTES - 7;
            let (path, sha) = file_of(&dir, &name, len);
            want.push((name, sha, len as u64));
            let url = url.clone();
            tasks.push(tokio::spawn(async move {
                // A separate connection per session, as separate daemons have.
                let mgr = manager(&url).await;
                mgr.upload_files_via_page("OBJ".into(), &[path], "S1", false)
                    .await
            }));
        }
        let mut queued = 0;
        for t in tasks {
            let delivery = t.await.unwrap().unwrap();
            if delivery["queuedMs"].as_u64().unwrap() > 0 {
                queued += 1;
            }
        }
        assert!(queued >= 2, "uploads did not wait for each other");
        let p = page.lock().unwrap();
        assert!(!p.interleaved, "two uploads streamed at once");
        let mut got = p.attached.clone();
        got.sort();
        want.sort();
        assert_eq!(got, want);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A CDP endpoint for unit tests: answers every command with `{}` and logs
/// each method it was sent, so a test can assert on the traffic a change adds.
#[cfg(test)]
pub(crate) mod fake_cdp {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;

    pub(crate) type Log = Arc<Mutex<Vec<String>>>;

    /// The endpoint's ws url, and its log of received methods.
    pub(crate) async fn start() -> (String, Log) {
        start_with(|_| json!({})).await
    }

    pub(crate) async fn start_with(
        reply: impl Fn(&Value) -> Value + Send + Sync + 'static,
    ) -> (String, Log) {
        start_with_result(move |request| Ok(reply(request))).await
    }

    /// What a handler of [`start_with_result`] returns for a request the
    /// endpoint leaves unanswered, as a relay that has stalled.
    pub(super) const NO_REPLY: &str = "(no reply)";

    pub(crate) async fn start_with_events(
        reply: impl Fn(&Value) -> (Result<Value, &'static str>, Vec<Value>) + Send + Sync + 'static,
    ) -> (String, Log) {
        let reply = Arc::new(reply);
        let log: Log = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen.clone();
                let reply = reply.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(text) = msg else { continue };
                        let req: Value = serde_json::from_str(&text).unwrap();
                        seen.lock()
                            .unwrap()
                            .push(req["method"].as_str().unwrap_or("").to_string());
                        let (res, events) = reply(&req);
                        let mut out = match res {
                            Err(NO_REPLY) => continue,
                            Ok(result) => json!({"id": req["id"], "result": result}),
                            Err(msg) => {
                                json!({"id": req["id"], "error": {"code": -32000, "message": msg}})
                            }
                        };
                        if let Some(sid) = req.get("sessionId") {
                            out["sessionId"] = sid.clone();
                        }
                        if ws
                            .send(Message::Text(out.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        for ev in events {
                            if ws.send(Message::Text(ev.to_string().into())).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (url, log)
    }

    pub(super) async fn start_with_result(
        reply: impl Fn(&Value) -> Result<Value, &'static str> + Send + Sync + 'static,
    ) -> (String, Log) {
        start_with_events(move |req| (reply(req), Vec::new())).await
    }
}

#[cfg(test)]
mod acting_target_tests {
    use super::*;

    fn page(tab_id: u32, session_id: &str, title: &str) -> PageInfo {
        PageInfo {
            tab_id,
            label: None,
            target_id: format!("T{tab_id}"),
            session_id: session_id.to_string(),
            url: format!("https://example.test/{tab_id}"),
            title: title.to_string(),
            target_type: "page".to_string(),
        }
    }

    #[tokio::test]
    async fn unloaded_tab_uses_passive_get_without_waking_the_page() {
        let (url, log) = fake_cdp::start_with(|req| match req["params"]["method"].as_str() {
            Some("query") => json!({"result":[{"id":7,"status":"unloaded","discarded":false}]}),
            Some("get") => json!({"result":{"id":7,"discarded":true}}),
            _ => json!({}),
        })
        .await;
        let mgr = BrowserManager::for_test(&url, vec![]).await;
        let result = mgr
            .list_all_tabs_relay(
                5,
                &HashMap::new(),
                &HashMap::new(),
                &TabListFilter::default(),
                &HashMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(result["browserTabs"][0]["discarded"], true);
        assert_eq!(log.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn passive_replacement_preserves_ref_before_first_command() {
        relay_for_test(true);
        let (url, _) = fake_cdp::start_with(move |req| {
            assert_eq!(req["method"], "ABExt.inspectTab");
            assert_eq!(req["params"]["listing"], true);
            json!({"sessionId":"cb-tab-7","targetId":"T4","chromeTabId":42,
                   "replacedTargetId":"T3","discarded":true})
        })
        .await;
        let mut mgr = BrowserManager::for_test(&url, vec![page(3, "cb-tab-7", "old")]).await;
        mgr.created_targets.insert("T3".into());
        mgr.reconcile_relay_aliases(&HashSet::new()).await.unwrap();
        let rows = mgr.tab_list();
        assert_eq!(rows[0]["tabId"], "t3");
        assert_eq!(rows[0]["targetId"], "T4");
        assert_eq!(rows[0]["discarded"], true);
        assert!(mgr.created_targets.contains("T3"));
        assert!(!mgr.created_targets.contains("T4"));
        relay_for_test(false);
    }

    #[tokio::test]
    async fn relay_replacement_keeps_the_ref_and_only_accepts_matching_ids() {
        for (reported, expected) in [(42, 1), (999, 2)] {
            relay_for_test(true);
            let (url, _) = fake_cdp::start_with(move |_| {
                json!({
                    "sessionId":"cb-tab-7","targetId":"T4","chromeTabId":reported
                })
            })
            .await;
            let mut old = page(3, "cb-tab-7", "old");
            old.label = Some("notes".into());
            let mut mgr =
                BrowserManager::for_test(&url, vec![old, page(4, "cb-tab-42", "new")]).await;
            mgr.created_targets.insert("T3".into());
            mgr.adopted_targets.insert("T4".into());
            mgr.reconcile_relay_aliases(&HashSet::from(["T4".into()]))
                .await
                .unwrap();
            assert_eq!(mgr.pages.len(), expected);
            if expected == 1 {
                assert_eq!(mgr.active_tab_id(), Some(3));
                assert_eq!(mgr.active_target_id().unwrap(), "T4");
                assert_eq!(mgr.pages[0].label.as_deref(), Some("notes"));
                assert!(mgr.created_targets.contains("T4"));
                assert!(!mgr.created_targets.contains("T3"));
            } else {
                assert!(mgr.adopted_targets.contains("T4"));
                assert!(!mgr.created_targets.contains("T4"));
            }
            relay_for_test(false);
        }
    }

    /// A page whose Chrome tab Chrome replaced (a discard gives the tab a new
    /// id and a new target): session `cb-tab-7`, target `DISCARD-OLD`.
    fn discarded_page() -> PageInfo {
        let mut page = page(3, "cb-tab-7", "Doc");
        page.target_id = "DISCARD-OLD".into();
        page
    }

    /// What the fake extension behind [`discard_fake`] was asked.
    #[derive(Default)]
    struct DiscardChrome {
        followed: bool,
        /// Every `Target.closeTarget`.
        closed: Vec<String>,
        /// The sessions sent `Page.getFrameTree`.
        asked: Vec<String>,
        /// How many `ABExt.tabPresence` reads were answered.
        presence_reads: usize,
        /// A `Target.setDiscoverTargets` was left unanswered.
        stalled: bool,
    }

    /// The relay of a session whose tab `t3` Chrome replaced with tab 42,
    /// target `DISCARD-NEW`; with `second`, the session also has tab `t4`
    /// (Chrome tab 43, target `T4`), which was never replaced. `answer` is
    /// what the extension does with a command on the old session: `followed`
    /// (it follows its record of the replacement), `gone` (no replacement:
    /// the tab was closed), `still open` (it names a tab it cannot attach) or
    /// an error that proves nothing. After `followed`, `ABExt.inspectTab` can
    /// fail (`followed, inspect fails`) or name the old target (`followed,
    /// inspect names the old tab`, as the extension does for a tab it does
    /// not have attached), and the relay can leave the resync unanswered
    /// (`followed, resync stalls`). With `unreadable`, the first presence
    /// read cannot tell, as when Chrome's target registry cannot be read.
    /// With `restored`, Chrome restored the tab under a new id after its
    /// window was closed: only the extension knows that tab, and a command
    /// gets no answer before it has loaded.
    async fn discard_fake(
        answer: &'static str,
        second: bool,
    ) -> (String, Arc<std::sync::Mutex<DiscardChrome>>) {
        const GONE: &str = "stale sessionId cb-tab-7 for Page.getFrameTree: its tab is gone \
                            (closed, navigated across processes, or lost after an extension restart)";
        const STILL_OPEN: &str = "stale sessionId cb-tab-7 for Page.getFrameTree: its tab 42 is \
                                  still open, but the debugger could not re-attach to it (another \
                                  debugger is attached). Nothing was sent to another tab.";
        let chrome = Arc::new(std::sync::Mutex::new(DiscardChrome::default()));
        let state = chrome.clone();
        let (url, _) = fake_cdp::start_with_result(move |req| {
            let mut c = state.lock().unwrap();
            let target = req["params"]["targetId"].as_str().unwrap_or("").to_string();
            let closed = c.closed.contains(&"DISCARD-NEW".to_string());
            let new_tab = c.followed && !closed;
            let restored = answer == "restored" && !closed;
            let other_tab = second && !c.closed.contains(&"T4".to_string());
            let mut targets = Vec::new();
            let mut attached = Vec::new();
            let mut tabs = Vec::new();
            for (open, id, tab) in [(new_tab, "DISCARD-NEW", 42), (other_tab, "T4", 43)] {
                if open {
                    targets.push(json!({ "targetId": id, "type": "page", "title": "Doc",
                                         "url": format!("https://example.test/{tab}"), "attached": true }));
                    attached.push(json!({ "targetId": id, "tabId": tab }));
                    tabs.push(json!({ "id": tab }));
                }
            }
            Ok(match req["method"].as_str().unwrap() {
                "ABExt.tabPresence" => {
                    c.presence_reads += 1;
                    if answer == "unreadable" && c.presence_reads == 1 {
                        return Ok(json!({
                            "tabPresenceVersion": 1, "targetId": target, "tabId": req["params"]["tabId"],
                            "presence": "unknown", "error": "chrome.debugger.getTargets failed"
                        }));
                    }
                    let present = (target == "DISCARD-NEW" && (new_tab || restored))
                        || (target == "T4" && other_tab);
                    json!({
                        "tabPresenceVersion": 1, "targetId": target, "tabId": req["params"]["tabId"],
                        "presence": if present { "present" } else { "absent" }
                    })
                }
                "ABExt.restoredTab" if restored && req["params"]["tabId"] == 7 => {
                    json!({ "targetId": "DISCARD-NEW", "chromeTabId": 42 })
                }
                // As an extension without this method answers.
                "ABExt.restoredTab" if answer == "gone" => {
                    return Err("no attached tab (ABExt.restoredTab)");
                }
                "Page.getFrameTree" => {
                    c.asked.push(req["sessionId"].as_str().unwrap_or("").to_string());
                    match answer {
                        followed if followed.starts_with("followed") => {
                            c.followed = true;
                            json!({ "frameTree": {} })
                        }
                        "gone" => return Err(GONE),
                        "still open" => return Err(STILL_OPEN),
                        _ => return Err("relay timeout"),
                    }
                }
                "Target.setDiscoverTargets" if answer == "followed, resync stalls" => {
                    c.stalled = true;
                    return Err(fake_cdp::NO_REPLY);
                }
                "Target.getTargets" => json!({ "targetInfos": targets }),
                "ABExt.attachedTargets" => json!({ "targets": attached }),
                "ABExt.call" => json!({ "result": tabs }),
                "Target.attachToTarget" => json!({ "sessionId": "cb-tab-42" }),
                "ABExt.inspectTab" if answer == "followed, inspect fails" => {
                    return Err("inspectTab: Chrome tab 42 no longer exists");
                }
                "ABExt.inspectTab" if answer == "followed, inspect names the old tab" => {
                    json!({ "sessionId": req["params"]["sessionId"], "targetId": "DISCARD-OLD", "chromeTabId": 42 })
                }
                "ABExt.inspectTab" => {
                    let session = &req["params"]["sessionId"];
                    let (id, tab) = if session == "cb-tab-43" { ("T4", 43) } else { ("DISCARD-NEW", 42) };
                    json!({ "sessionId": session, "targetId": id, "chromeTabId": tab })
                }
                "Target.closeTarget" => {
                    c.closed.push(target.clone());
                    json!({ "success": target == "DISCARD-NEW" || target == "T4" })
                }
                _ => json!({}),
            })
        })
        .await;
        (url, chrome)
    }

    /// The session of [`discard_fake`], over the relay.
    async fn discard_session(url: &str, second: bool) -> BrowserManager {
        let mut pages = vec![discarded_page()];
        if second {
            pages.push(page(4, "cb-tab-43", "Other"));
        }
        let mut mgr = BrowserManager::for_test(url, pages).await;
        mgr.relay_scoped = true;
        mgr.created_targets.insert("DISCARD-OLD".into());
        if second {
            mgr.created_targets.insert("T4".into());
        }
        mgr
    }

    /// `close` of the session of [`discard_fake`]. Returns the report, the
    /// targets Chrome was asked to close, the sessions a command was sent to,
    /// and the manager.
    async fn close_after_discard(
        answer: &'static str,
        second: bool,
    ) -> (CloseReport, Vec<String>, Vec<String>, BrowserManager) {
        relay_for_test(true);
        let (url, chrome) = discard_fake(answer, second).await;
        let mut mgr = discard_session(&url, second).await;
        let report = mgr.close_verified().await.unwrap();
        relay_for_test(false);
        let c = chrome.lock().unwrap();
        (report, c.closed.clone(), c.asked.clone(), mgr)
    }

    /// `close` after Chrome replaced a tab the session created, as its only
    /// tab or beside one never replaced. The recorded tab and target are gone,
    /// so reading them back proved nothing while the replacement stayed open.
    /// A command on the old session makes the extension follow its record of
    /// the replacement: `close` closes that tab under the session's ref, and
    /// sends nothing to the tab never replaced. A tab closed by hand stays
    /// closed.
    #[tokio::test]
    async fn close_follows_a_discarded_tab_to_its_replacement() {
        for second in [false, true] {
            let (report, closed, asked, _) = close_after_discard("followed", second).await;
            assert!(report.is_complete(), "{}", report.to_json());
            let reported: Vec<(&str, &str)> = report
                .tabs_closed
                .iter()
                .map(|t| {
                    (
                        t["tabId"].as_str().unwrap_or_default(),
                        t["targetId"].as_str().unwrap_or_default(),
                    )
                })
                .collect();
            assert!(reported.contains(&("t3", "DISCARD-NEW")), "{reported:?}");
            assert!(closed.contains(&"DISCARD-NEW".to_string()), "{closed:?}");
            if second {
                assert!(reported.contains(&("t4", "T4")), "{reported:?}");
                assert!(closed.contains(&"T4".to_string()), "{closed:?}");
            }
            assert_eq!(asked, vec!["cb-tab-7"], "second {second}");
        }

        let (report, _, _, _) = close_after_discard("gone", false).await;
        assert!(report.is_complete(), "{}", report.to_json());
        assert_eq!(report.tabs_closed[0]["targetId"], "DISCARD-OLD");
    }

    /// `close` after Chrome restored a tab of the session closes that tab,
    /// whether the connection is a new one, which has only the record of the
    /// old tab, or outlived it (Chrome ran on without a window) and still has
    /// its page. Nothing is sent to the restored tab.
    #[tokio::test]
    async fn close_takes_the_tab_chrome_restored_as_it_stands() {
        for has_page in [false, true] {
            relay_for_test(true);
            let (url, chrome) = discard_fake("restored", true).await;
            let mut mgr = discard_session(&url, true).await;
            if !has_page {
                mgr.pages.remove(0);
                mgr.dropped_chrome_tabs.insert("DISCARD-OLD".into(), 7);
            }
            let created = mgr.created_targets.clone();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let unsure = mgr.follow_replaced_targets(&created, deadline).await;
            assert!(unsure.is_empty(), "{has_page}: {unsure:?}");
            let tabs = HashMap::from([("DISCARD-NEW".to_string(), 42), ("T4".into(), 43)]);
            assert_eq!(mgr.known_chrome_tabs(), tabs, "{has_page}");
            assert!(!mgr.dropped_chrome_tabs.contains_key("DISCARD-OLD"));
            let report = mgr.close_verified().await.unwrap();
            relay_for_test(false);
            assert!(report.is_complete(), "{has_page}: {}", report.to_json());
            assert_eq!(report.tabs_closed.len(), 2, "{}", report.to_json());
            let c = chrome.lock().unwrap();
            assert!(c.closed.contains(&"DISCARD-NEW".to_string()), "{has_page}");
            assert!(c.asked.is_empty(), "{has_page}: {:?}", c.asked);
        }
    }

    /// When the extension gives no answer that proves the tab gone, or names
    /// a tab still open that it cannot attach, a replacement may still be
    /// open: `close` keeps the tab and says it could not confirm it, instead
    /// of reporting it closed.
    #[tokio::test]
    async fn close_does_not_report_an_unfollowed_replacement_closed() {
        for answer in ["no answer", "still open"] {
            let (report, _, _, mgr) = close_after_discard(answer, false).await;
            assert!(!report.is_complete(), "{answer}: {}", report.to_json());
            assert_eq!(report.unverified[0]["targetId"], "DISCARD-OLD", "{answer}");
            assert!(mgr.created_targets.contains("DISCARD-OLD"), "{answer}");
        }
    }

    /// When the first presence read cannot tell whether the old tab is still
    /// there, nothing shows whether Chrome replaced it: a later read that
    /// finds the old tab and target absent proves nothing either, so `close`
    /// keeps the tab instead of reporting it closed.
    #[tokio::test]
    async fn close_keeps_a_tab_whose_first_presence_read_is_inconclusive() {
        let (report, _, _, mgr) = close_after_discard("unreadable", false).await;
        assert!(!report.is_complete(), "{}", report.to_json());
        assert_eq!(report.unverified[0]["targetId"], "DISCARD-OLD");
        assert!(mgr.created_targets.contains("DISCARD-OLD"));
    }

    /// Once the command on the old session has gone through, a tab stands in
    /// for the old one. When `ABExt.inspectTab` then fails, or names no other
    /// tab, that tab is open but unnamed: `close` keeps the old tab instead of
    /// reporting it closed.
    #[tokio::test]
    async fn close_keeps_a_followed_tab_that_inspect_tab_does_not_name() {
        let mut outcomes = Vec::new();
        for answer in [
            "followed, inspect fails",
            "followed, inspect names the old tab",
        ] {
            let (report, _, _, mgr) = close_after_discard(answer, false).await;
            let kept = mgr.created_targets.contains("DISCARD-OLD");
            outcomes.push((answer, report.is_complete(), kept));
        }
        assert_eq!(
            outcomes,
            [
                ("followed, inspect fails", false, true),
                ("followed, inspect names the old tab", false, true),
            ]
        );
    }

    /// The relay stops answering while the session takes in a replacement
    /// the extension followed: the follow still ends by its deadline, which
    /// leaves the rest of the close's budget to the close, and the old tab
    /// counts as one whose replacement may still be open.
    #[tokio::test]
    async fn the_follow_ends_by_its_deadline_when_the_resync_stalls() {
        relay_for_test(true);
        let (url, chrome) = discard_fake("followed, resync stalls", false).await;
        let mut mgr = discard_session(&url, false).await;
        let created = mgr.created_targets.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let follow = mgr.follow_replaced_targets(&created, deadline);
        let unsure = tokio::time::timeout(Duration::from_secs(6), follow).await;
        relay_for_test(false);
        let unsure = unsure.expect("the follow ran past its deadline");
        assert!(chrome.lock().unwrap().stalled);
        assert_eq!(unsure, HashSet::from(["DISCARD-OLD".to_string()]));
        assert!(mgr.created_targets.contains("DISCARD-OLD"));
    }

    /// `tab close` of a tab Chrome replaced or restored, next to one it did
    /// not: that tab is closed under the old one's ref, the other tab is left
    /// alone, and the session goes on in it.
    #[tokio::test]
    async fn tab_close_follows_a_discarded_tab_to_its_replacement() {
        for (answer, asked) in [("followed", vec!["cb-tab-7"]), ("restored", vec![])] {
            relay_for_test(true);
            let (url, chrome) = discard_fake(answer, true).await;
            let mut mgr = discard_session(&url, true).await;
            mgr.pin_active_target();
            assert_eq!(mgr.active_target_id.as_deref(), Some("DISCARD-OLD"));
            let closed = mgr.tab_close(Some(3)).await;
            relay_for_test(false);
            let closed = closed.unwrap();
            assert_eq!(closed["tabId"], "t3", "{closed}");
            assert_eq!(closed["verifiedAbsent"], true, "{closed}");
            let c = chrome.lock().unwrap();
            assert_eq!(c.closed, vec!["DISCARD-NEW"], "{answer}");
            assert_eq!(c.asked, asked, "{answer}");
            let left: Vec<&str> = mgr.pages.iter().map(|p| p.target_id.as_str()).collect();
            assert_eq!(left, vec!["T4"]);
            assert_eq!(mgr.active_target_id.as_deref(), Some("T4"), "{answer}");
        }
    }

    /// `tab close` of a tab Chrome replaced, next to a tab the relay has not
    /// listed for a while: the resync that takes the replacement in prunes
    /// the other tab, which leaves the one being closed the session's last.
    /// `tab close` refuses it then, as it refuses any last tab, and closes
    /// nothing.
    #[tokio::test]
    async fn tab_close_refuses_once_the_follow_leaves_its_tab_the_last() {
        relay_for_test(true);
        let (url, chrome) = discard_fake("followed", false).await;
        let mut mgr = discard_session(&url, true).await;
        // Missed by enough relay reads, for long enough, that the next
        // resync prunes it.
        let since = std::time::Instant::now() - RELAY_PRUNE_GRACE;
        mgr.relay_target_misses
            .insert("T4".into(), (RELAY_PRUNE_MISSES - 1, since));
        let closed = mgr.tab_close(Some(3)).await;
        relay_for_test(false);
        let error = closed.unwrap_err();
        assert!(error.contains("last tab"), "{error}");
        assert!(chrome.lock().unwrap().closed.is_empty());
        let left: Vec<&str> = mgr.pages.iter().map(|p| p.target_id.as_str()).collect();
        assert_eq!(left, vec!["DISCARD-NEW"]);
    }

    /// `tab list --all` once the extension has followed a replacement: the
    /// tab is the session's, under its ref, not another session's needing
    /// `--force`, as the session's only tab or beside another. Only a page
    /// whose Chrome tab is gone is asked about.
    #[tokio::test]
    async fn all_tabs_name_a_followed_replacement_as_the_sessions_tab() {
        for second in [false, true] {
            relay_for_test(true);
            let (url, log) = fake_cdp::start_with_result(move |req| {
                let mut tabs = vec![json!({ "id": 42, "windowId": 1, "index": 0, "groupId": 5,
                    "status": "complete", "discarded": false, "url": "https://example.test/3",
                    "title": "Doc" })];
                let mut attached = vec![json!({ "tabId": 42, "targetId": "DISCARD-NEW" })];
                if second {
                    tabs.push(json!({ "id": 43, "windowId": 1, "index": 1, "groupId": 5,
                        "status": "complete", "discarded": false, "url": "https://example.test/4",
                        "title": "Other" }));
                    attached.push(json!({ "tabId": 43, "targetId": "T4" }));
                }
                Ok(match req["method"].as_str().unwrap() {
                    "ABExt.call" => json!({ "result": tabs }),
                    "ABExt.state" => json!({
                        "ownedTabs": tabs.iter().map(|t| t["id"].clone()).collect::<Vec<_>>(),
                        "groups": [{ "id": 5, "name": "✦ s1" }],
                        "attachedTargets": attached
                    }),
                    "ABExt.inspectTab" => {
                        assert_eq!(req["params"]["targetId"], "DISCARD-OLD");
                        json!({ "sessionId": req["params"]["sessionId"], "targetId": "DISCARD-NEW",
                                "chromeTabId": 42 })
                    }
                    other => panic!("unexpected {other}"),
                })
            })
            .await;
            let mut pages = vec![discarded_page()];
            if second {
                pages.push(page(4, "cb-tab-43", "Other"));
            }
            let mut mgr = BrowserManager::for_test(&url, pages).await;
            mgr.created_targets.insert("DISCARD-OLD".into());
            if second {
                mgr.created_targets.insert("T4".into());
            }
            let result = mgr
                .list_all_tabs_relay(
                    5,
                    &HashMap::new(),
                    &HashMap::new(),
                    &TabListFilter::default(),
                    &HashMap::new(),
                )
                .await
                .unwrap();
            relay_for_test(false);
            let row = |id: i64| {
                result["browserTabs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["chromeTabId"] == id)
                    .unwrap()
                    .clone()
            };
            let replaced = row(42);
            assert_eq!(replaced["tabId"], "t3", "{replaced}");
            assert_eq!(replaced["ownership"], "created");
            assert_eq!(replaced["ownerLabel"], "this session");
            assert!(replaced.get("needsForce").is_none(), "{replaced}");
            assert_eq!(replaced["targetId"], "DISCARD-NEW");
            if second {
                assert_eq!(row(43)["tabId"], "t4");
            }
            assert_eq!(
                log.lock()
                    .unwrap()
                    .iter()
                    .filter(|m| *m == "ABExt.inspectTab")
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn relay_open_skips_discarded_copies_and_keeps_foreign_tabs_untouched() {
        relay_for_test(true);
        let dest = "https://example.test/doc";
        let (url, log) = fake_cdp::start_with(move |req| {
            let target = req["params"]["targetId"].as_str().unwrap_or("");
            let id = target.strip_prefix('T').and_then(|n| n.parse::<u32>().ok());
            json!({
                "discarded": target == "T1", "status": if target == "T2" {"unloaded"} else {"complete"},
                "committedUrl": if target == "T4" {"https://elsewhere.test"} else {dest},
                "pendingUrl": if target == "T6" {"https://elsewhere.test/next"} else {""},
                "targetId": target, "chromeTabId": if target == "T5" {Some(999)} else {id}
            })
        }).await;
        let mut pages: Vec<_> = (1..=6)
            .map(|id| page(id, &format!("cb-tab-{id}"), "Doc"))
            .collect();
        for tab in &mut pages {
            tab.url = dest.to_string();
        }
        let mut mgr = BrowserManager::for_test(&url, pages).await;
        // Chrome can list a foreign tab. An open never adopts it by URL.
        assert_eq!(
            mgr.relay_tab_for_open(dest, false).await.unwrap(),
            RelayOpenTab::Navigate
        );
        assert!(log.lock().unwrap().is_empty());

        mgr.adopted_targets
            .extend(["T1", "T2", "T4", "T5", "T6"].map(String::from));
        assert_eq!(
            mgr.relay_tab_for_open(dest, false).await.unwrap(),
            RelayOpenTab::Fresh
        );
        // The live copy is preferred on subsequent opens, even while two
        // discarded copies of the page remain in the group's inventory.
        mgr.created_targets.insert("T3".to_string());
        assert_eq!(
            mgr.relay_tab_for_open(dest, false).await.unwrap(),
            RelayOpenTab::Switch(3)
        );
        mgr.set_active_for_test("T3");
        assert_eq!(
            mgr.relay_tab_for_open(dest, false).await.unwrap(),
            RelayOpenTab::Navigate
        );
        assert!(log.lock().unwrap().iter().all(|m| m == "ABExt.inspectTab"));
        // Broader reuse (same origin and path, different query) observes the
        // same discard check. Resync may read the inventory, never mutate it.
        mgr.pages.retain(|p| p.tab_id == 2);
        assert_eq!(
            mgr.relay_tab_for_open(&format!("{dest}?query=1"), true)
                .await
                .unwrap(),
            RelayOpenTab::Fresh
        );
        relay_for_test(false);
    }

    #[tokio::test]
    async fn relay_open_skips_only_confirmed_missing_tabs() {
        const GONE: &str = "inspectTab: Chrome tab 1 no longer exists";
        let dest = "https://example.test/doc";
        relay_for_test(true);
        for (inspect_error, presence, tab_id, outcome) in [
            (GONE, "absent", 1, None),
            (GONE, "absent", 2, Some("exact tab id")),
            (GONE, "unknown", 1, Some("permission denied")),
            (GONE, "present", 1, Some("still lists the target")),
            ("permission denied", "absent", 1, Some("permission denied")),
            ("relay timeout", "absent", 1, Some("relay timeout")),
        ] {
            let (url, log) = fake_cdp::start_with_result(move |req| {
                let target = &req["params"]["targetId"];
                match req["method"].as_str().unwrap() {
                    "ABExt.inspectTab" if target == "T1" => Err(inspect_error),
                    "ABExt.inspectTab" => Ok(json!({
                        "targetId": target, "chromeTabId": 2, "committedUrl": dest, "status": "complete"
                    })),
                    "ABExt.tabPresence" => {
                        assert_eq!(req["params"], json!({"targetId":"T1","tabId":1}));
                        Ok(json!({"tabPresenceVersion": 1, "targetId": target, "tabId": tab_id,
                            "presence": presence, "error": "permission denied"}))
                    }
                    other => panic!("unexpected {other}"),
                }
            }).await;
            let mut stale = page(1, "cb-tab-1", "Doc");
            stale.url = dest.into();
            let mut mgr = BrowserManager::for_test(&url, vec![stale]).await;
            mgr.created_targets.insert("T1".into());
            let result = mgr.relay_tab_for_open(dest, false).await;
            if let Some(reason) = outcome {
                assert!(result.unwrap_err().contains(reason));
            } else {
                assert_eq!(result.unwrap(), RelayOpenTab::Fresh);
                let mut live = page(2, "cb-tab-2", "Doc");
                live.url = dest.into();
                mgr.pages.push(live);
                mgr.created_targets.insert("T2".into());
                // An unrelated active page puts both candidates in their cached order.
                mgr.pages.push(page(3, "cb-tab-3", "Other"));
                mgr.set_active_for_test("T3");
                assert_eq!(
                    mgr.relay_tab_for_open(dest, false).await.unwrap(),
                    RelayOpenTab::Switch(2)
                );
                assert_eq!(
                    log.lock()
                        .unwrap()
                        .iter()
                        .filter(|m| *m == "ABExt.tabPresence")
                        .count(),
                    2
                );
            }
            if inspect_error != GONE {
                assert_eq!(*log.lock().unwrap(), vec!["ABExt.inspectTab"]);
            }
        }
        relay_for_test(false);
    }

    #[tokio::test]
    async fn a_relay_session_names_its_chrome_tab() {
        let (url, log) = fake_cdp::start().await;
        let mgr = BrowserManager::for_test(
            &url,
            vec![
                page(1, "cb-tab-1655536344", "Shop"),
                page(2, "cb-tab-7", ""),
            ],
        )
        .await;
        assert_eq!(
            mgr.acting_target(),
            Some(ActingTarget {
                chrome_tab_id: Some(1655536344),
                tab_ref: "t1".into(),
                target_id: "T1".into(),
                url: "https://example.test/1".into(),
                title: Some("Shop".into()),
                provenance: "daemonState",
            })
        );
        let other = mgr.tab_target("t2").unwrap();
        assert_eq!(other.chrome_tab_id, Some(7));
        assert_eq!(other.title, None, "an empty title is unknown, not \"\"");
        assert!(mgr.tab_target("t9").is_none());
        assert!(
            log.lock().unwrap().is_empty(),
            "reading the target sent CDP"
        );
    }

    #[tokio::test]
    async fn a_launched_browser_has_no_chrome_tab_id() {
        let (url, _) = fake_cdp::start().await;
        let mgr = BrowserManager::for_test(&url, vec![page(1, "8F3A2C", "x")]).await;
        let target = mgr.acting_target().unwrap();
        assert_eq!(target.chrome_tab_id, None);
        assert_eq!(
            serde_json::to_value(&target).unwrap()["chromeTabId"],
            Value::Null
        );
        let empty = BrowserManager::for_test(&url, Vec::new()).await;
        assert!(empty.acting_target().is_none());
    }
}

#[cfg(test)]
mod foreign_popup_tests {
    use super::*;

    #[test]
    fn the_note_names_the_url_to_adopt_and_the_way_out() {
        let n = foreign_popup_note(42, "about:blank", "https://creator.douyin.com/upload");
        assert!(
            n.contains("Chrome tab 42, https://creator.douyin.com/upload"),
            "{n}"
        );
        assert!(n.contains("--follow did not switch"), "{n}");
        assert!(n.contains("tab adopt <url-substring>"), "{n}");
        let n = foreign_popup_note(7, "", "");
        assert!(n.contains("Chrome tab 7, about:blank"), "{n}");
    }

    /// The clicked (user's) tab as opener or group anchor identifies its pop-up.
    #[test]
    fn a_popup_of_the_clicked_tab_is_found() {
        let tabs = vec![
            json!({ "id": 1, "groupId": -1 }),
            json!({ "id": 9, "groupId": -1, "openerTabId": 1, "url": "https://x.test/" }),
        ];
        let before = HashSet::from([1]);
        let ours = HashSet::from([1]);
        let hit = relay_popup_candidate(&tabs, &before, &ours).unwrap();
        assert_eq!(hit["id"], 9);
        let unrelated = vec![
            json!({ "id": 1, "groupId": -1 }),
            json!({ "id": 9, "groupId": -1, "openerTabId": 5 }),
        ];
        assert!(relay_popup_candidate(&unrelated, &before, &ours).is_none());
    }
}

/// How long a shown tab gets for a password manager's menu that waited for
/// it (see `BrowserManager::wake_pinned_tab`): measured 10-80 ms.
const PENDING_MENU_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

// Legacy workers forward this unknown extension method to Chrome. Match only
// its unsupported-method reply; permissions, missing tabs and timeouts remain errors.
fn inspect_tab_method_unsupported(error: &str) -> bool {
    extension_method_unsupported(error, "ABExt.inspectTab")
}

pub(super) fn extension_method_unsupported(error: &str, method: &str) -> bool {
    let prefix = format!("CDP error ({method}): ");
    let detail = error.strip_prefix(prefix.as_str()).unwrap_or(error);
    let parsed = serde_json::from_str::<Value>(detail).ok();
    let message = match parsed.as_ref() {
        Some(value) if value["code"] == -32601 => value["message"].as_str().unwrap_or(""),
        Some(_) => return false,
        None => detail,
    };
    message == format!("'{method}' wasn't found")
        || message == format!("Unknown method: {method}")
        || message == format!("Method not found: {method}")
}

// A lost preparation reply may follow an issued native window update. Keep
// explicit restoration out of the generic retryable transport-error contract.
fn screenshot_window_preparation_error(error: String, allow_restore: bool) -> String {
    if allow_restore && crate::error_envelope::classify_error(&error).retryable {
        format!("action_outcome_unknown: authorized window preparation has no verified outcome; inspect the target window before retrying. {error}")
    } else {
        error
    }
}

fn validate_screenshot_window_preparation(
    value: Value,
    allow_restore: bool,
) -> Result<Value, String> {
    let invalid = || {
        "screenshot_window_unverified: extension window preparation was not verified".to_string()
    };
    let restored = value["restored"].as_bool().ok_or_else(invalid)?;
    let platform = value["platform"].as_str().ok_or_else(invalid)?;
    if platform != "win" {
        if allow_restore || restored || value["applicable"] != false {
            return Err(invalid());
        }
        return Ok(value);
    }
    let state = value["state"].as_str().ok_or_else(invalid)?;
    let before = value["before"].as_str().ok_or_else(invalid)?;
    if value["applicable"] != true
        || value["windowId"].as_i64().filter(|id| *id >= 0).is_none()
        || !matches!(
            state,
            "normal" | "maximized" | "fullscreen" | "locked-fullscreen"
        )
        || (restored && (!allow_restore || before != "minimized" || state != "normal"))
        || (!restored && before != state)
    {
        return Err(invalid());
    }
    Ok(value)
}

#[cfg(test)]
mod protected_url_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    struct RelayGuard;
    impl Drop for RelayGuard {
        fn drop(&mut self) {
            relay_for_test(false);
        }
    }
    #[derive(Clone, Copy)]
    enum Query {
        Url,
        RendererUrl,
        Auth,
        Accessible,
        MalformedAccessible,
        Blocked,
        Snapshot { requested: bool, adopted: bool },
    }

    fn committed(url: Option<&str>) -> (Value, Value) {
        (
            json!({"url":"https://pending.invalid/next", "committedUrl":url.unwrap_or_default(), "pendingUrl":"https://pending.invalid/next"}),
            json!({}),
        )
    }

    async fn query(
        relay: bool,
        error: &str,
        records: (Value, Value),
        query: Query,
    ) -> (Result<String, String>, Vec<Value>) {
        relay_for_test(relay);
        let _guard = RelayGuard;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = log.clone();
        let error = error.to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let r: Value = serde_json::from_str(&text).unwrap();
                seen.lock().unwrap().push(r.clone());
                let method = r["method"].as_str().unwrap();
                let result = match method {
                    "Page.getFrameTree" if matches!(query, Query::MalformedAccessible) => json!({}),
                    "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"frame"}}}),
                    "Page.createIsolatedWorld" => json!({"executionContextId":42}),
                    "Runtime.evaluate" => {
                        json!({"result":{"type":"string","value":"https://renderer.invalid/current"}})
                    }
                    "ABExt.inspectTab" => {
                        assert_eq!(r["params"]["targetId"], "target-7");
                        records.0.clone()
                    }
                    "ABExt.clearExtensionFrames" => records.1.clone(),
                    "ABExt.call" if matches!(query, Query::Snapshot { .. }) => {
                        json!({"result":null})
                    }
                    "ABExt.call" => {
                        assert_eq!(r["params"]["namespace"], "tabs");
                        assert_eq!(r["params"]["method"], "get");
                        assert_eq!(r["params"]["args"], json!([7]));
                        json!({"result":records.1})
                    }
                    _ => json!({}),
                };
                let inspect_error = records.0.get("inspectError").and_then(Value::as_str);
                let cleanup_error = (method == "ABExt.clearExtensionFrames")
                    .then(|| records.1["error"].as_str())
                    .flatten();
                let failed = cleanup_error.is_some()
                    || (matches!(query, Query::Snapshot { .. }) && method == "DOM.enable")
                    || (method == "ABExt.inspectTab" && inspect_error.is_some())
                    || (method == "Runtime.evaluate" && !error.is_empty())
                    || (!matches!(query, Query::Url)
                        && !error.is_empty()
                        && method == "Page.getFrameTree");
                let mut reply = if failed {
                    let message = if method == "ABExt.inspectTab" {
                        inspect_error.unwrap_or(&error)
                    } else {
                        cleanup_error.unwrap_or(&error)
                    };
                    json!({"id":r["id"],"error":{"code":-32000,"message":message}})
                } else {
                    json!({"id":r["id"],"result":result})
                };
                if let Some(sid) = r.get("sessionId") {
                    reply["sessionId"] = sid.clone();
                }
                if ws.send(Message::Text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        });
        let mut browser = BrowserManager::for_test(
            &endpoint,
            vec![PageInfo {
                tab_id: 7,
                label: None,
                target_id: "target-7".into(),
                session_id: "cb-tab-7".into(),
                url: "https://stale.invalid/".into(),
                title: "Fixture".into(),
                target_type: "page".into(),
            }],
        )
        .await;
        if matches!(query, Query::Snapshot { adopted: true, .. }) {
            browser.adopted_targets.insert("target-7".into());
        } else {
            browser.reown_target("target-7").unwrap();
        }
        let result = match query {
            Query::Url => browser.get_address_bar_url().await,
            Query::RendererUrl => browser.get_url().await,
            Query::Snapshot { requested, .. } => {
                let mut state = crate::native::actions::DaemonState::new();
                state.browser = Some(browser);
                let cmd = json!({"id":"snapshot","action":"snapshot","interactive":true,"compact":true,"_clearExtensionFrames":requested});
                let response = Box::pin(crate::native::actions::execute_command_recovering(
                    &cmd, &mut state,
                ))
                .await;
                Ok(response.to_string())
            }
            Query::Auth => {
                let mut state = crate::native::actions::DaemonState::new();
                state.browser = Some(browser);
                let cmd = json!({"id":"origin-check", "action":"auth_login_bwu", "origin":"https://fixture.invalid", "username":"fixture-user", "password":"fixture-password"});
                let response =
                    Box::pin(crate::native::actions::execute_command(&cmd, &mut state)).await;
                Ok(response.to_string())
            }
            Query::Accessible | Query::MalformedAccessible => {
                Ok(browser.pinned_tab_accessible().await.to_string())
            }
            Query::Blocked => Ok(browser.pinned_tab_blocked().await.to_string()),
        };
        server.abort();
        let requests = log.lock().unwrap().clone();
        (result, requests)
    }

    #[tokio::test]
    async fn blocked_snapshot_reports_frame_cleanup_and_what_is_left() {
        let denied = "debugger_access_denied: Chrome denied access; Frames of other extensions open in this browser: aeblfdkhhhdcdjpifhhbdiojplfjncoa (chrome://extensions/?id=aeblfdkhhhdcdjpifhhbdiojplfjncoa)";
        for (requested, adopted, reply, status, calls) in [
            (false, false, json!({}), "not_requested", 0),
            (true, true, json!({}), "not_applicable", 0),
            (true, false, json!({"removed":[]}), "none_removed", 1),
            // The extension may not script the page (#924): the error names
            // the grant and an isolated browser.
            (
                true,
                false,
                json!({"error":"clearExtensionFrames: no site access (Cannot access contents of the page. Extension manifest must request permission to access the respective host.); the user grants it once: right-click the chrome-use icon in Chrome's toolbar → Options → Site access → \"Allow chrome-use on all sites\""}),
                "not_applicable",
                1,
            ),
            (true, false, json!({}), "unconfirmed", 1),
            (
                true,
                false,
                json!({"removed":[{"host":"fixture"}]}),
                "still_blocked",
                1,
            ),
        ] {
            let (out, seen) = query(
                true,
                denied,
                (
                    json!({"chromeTabId":7,"url":"https://fixture.invalid/form"}),
                    reply,
                ),
                Query::Snapshot { requested, adopted },
            )
            .await;
            let out: Value = serde_json::from_str(&out.unwrap()).unwrap();
            assert_eq!(out["success"], false, "{out}");
            assert_eq!(out["code"], "debugger_access_denied", "{out}");
            assert_eq!(
                out["data"]["extensionFrameCleanup"]["status"], status,
                "{out}"
            );
            let error = out["error"].as_str().unwrap();
            assert!(
                error.contains("DOM.enable") && error.contains("same session"),
                "{error}"
            );
            // The opt-in is named only when it was not requested (#934); an
            // isolated browser only once cleanup was tried and could not help
            // (#924), never in place of this tab.
            let recommends_cleanup =
                error.contains("run the next command with `--clear-extension-frames`");
            assert_eq!(recommends_cleanup, !requested, "{error}");
            let no_site_access = out["data"]["extensionFrameCleanup"]["detail"]
                .as_str()
                .is_some_and(|d| d.contains(CLEANUP_NO_SITE_ACCESS));
            assert_eq!(no_site_access, calls == 1 && status == "not_applicable");
            assert_eq!(
                error.contains("Allow chrome-use on all sites"),
                no_site_access,
                "{error}"
            );
            let offers_launch = error.contains("--launch open <url>");
            assert_eq!(
                offers_launch,
                no_site_access || matches!(status, "none_removed" | "still_blocked"),
                "{error}"
            );
            assert_eq!(
                seen.iter()
                    .filter(|r| r["method"] == "ABExt.clearExtensionFrames")
                    .count(),
                calls
            );
            assert!(!seen.iter().any(|r| r["method"] == "Page.reload"
                || r["method"] == "Page.navigate"
                || r["method"] == "Target.closeTarget"));
            let wire: crate::connection::Response = serde_json::from_value(out).unwrap();
            assert_eq!(
                wire.data.unwrap()["extensionFrameCleanup"]["status"],
                status
            );
        }
    }

    #[tokio::test]
    async fn old_relay_url_falls_back_only_for_an_unsupported_inspect_method() {
        for inspect_error in [
            "'ABExt.inspectTab' wasn't found",
            "Unknown method: ABExt.inspectTab",
            "Method not found: ABExt.inspectTab",
            r#"{"code":-32601,"message":"'ABExt.inspectTab' wasn't found"}"#,
        ] {
            let (result, requests) = query(
                true,
                "",
                (json!({"inspectError":inspect_error}), json!({})),
                Query::Url,
            )
            .await;
            assert_eq!(result.unwrap(), "https://renderer.invalid/current");
            assert!(requests.iter().any(|r| r["method"] == "Runtime.evaluate"));
        }
        for inspect_error in [
            "debugger_access_denied: protected extension",
            "inspectTab: Chrome tab 7 no longer exists",
            "relay timeout",
            "permission denied",
            "permission denied: 'ABExt.inspectTab' wasn't found",
            r#"{"code":-32000,"message":"'ABExt.inspectTab' wasn't found"}"#,
        ] {
            let (result, requests) = query(
                true,
                "",
                (json!({"inspectError":inspect_error}), json!({})),
                Query::Url,
            )
            .await;
            assert!(result.unwrap_err().contains(inspect_error));
            assert!(!requests.iter().any(|r| r["method"] == "Runtime.evaluate"));
        }
        let (result, _) = query(
            true,
            "debugger_access_denied: protected frame",
            (
                json!({"inspectError":"'ABExt.inspectTab' wasn't found"}),
                json!({}),
            ),
            Query::Url,
        )
        .await;
        assert!(result.unwrap_err().contains("debugger_access_denied"));
    }

    #[tokio::test]
    async fn protected_url_uses_only_the_committed_pinned_tab_record() {
        let (url, requests) = query(
            true,
            "no isolated world on this target",
            committed(Some("https://fixture.invalid/current")),
            Query::Url,
        )
        .await;
        assert_eq!(url.unwrap(), "https://fixture.invalid/current");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["method"], "ABExt.inspectTab");
        let (url, requests) = query(
            true,
            "debugger_access_denied: protected frame",
            committed(None),
            Query::Url,
        )
        .await;
        assert!(url
            .unwrap_err()
            .contains("could not read the committed URL"));
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn protected_url_legacy_metadata_never_uses_pending_or_cached_url() {
        for raw in [
            json!({"url":"https://fixture.invalid/current", "pendingUrl":"https://pending.invalid/next"}),
            json!({"pendingUrl":"https://pending.invalid/next"}),
        ] {
            let expected = raw.get("url").and_then(Value::as_str).map(str::to_owned);
            let records = (
                json!({"chromeTabId":7, "url":"https://pending.invalid/next"}),
                raw,
            );
            let (result, requests) = query(
                true,
                "debugger_access_denied: protected frame",
                records,
                Query::Url,
            )
            .await;
            match expected {
                Some(url) => assert_eq!(result.unwrap(), url),
                None => assert!(result.is_err()),
            }
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1]["method"], "ABExt.call");
        }
        let (url, requests) = query(
            false,
            "ordinary renderer error",
            committed(Some("https://fixture.invalid/current")),
            Query::Url,
        )
        .await;
        assert!(url.unwrap_err().contains("ordinary renderer error"));
        assert!(!requests.iter().any(|r| r["method"] == "ABExt.inspectTab"));
    }

    #[tokio::test]
    async fn internal_renderer_origin_checks_cannot_be_satisfied_by_browser_metadata() {
        let (result, requests) = query(
            true,
            "renderer origin unavailable",
            committed(Some("https://fixture.invalid/current")),
            Query::RendererUrl,
        )
        .await;
        assert!(
            result.is_err(),
            "an address-bar record is not a renderer-origin observation"
        );
        assert!(!requests.iter().any(|r| r["method"] == "ABExt.inspectTab"));
        let (result, requests) = query(
            true,
            "",
            committed(Some("https://fixture.invalid/current")),
            Query::RendererUrl,
        )
        .await;
        assert_eq!(result.unwrap(), "https://renderer.invalid/current");
        assert!(!requests.iter().any(|r| r["method"] == "ABExt.inspectTab"));
    }

    #[tokio::test]
    async fn protected_auth_never_fills_or_claims_a_tab_move_without_renderer_origin() {
        for error in ["renderer origin unavailable", ""] {
            let (result, requests) = query(
                true,
                error,
                committed(Some("https://fixture.invalid/current")),
                Query::Auth,
            )
            .await;
            let response: Value = serde_json::from_str(&result.unwrap()).unwrap();
            assert_eq!(response["success"], false, "{response}");
            let message = response["error"].as_str().unwrap();
            assert!(
                message.contains(if error.is_empty() {
                    "current document reports origin"
                } else {
                    "could not verify the current document's origin"
                }),
                "{message}"
            );
            assert!(!message.contains("the tab moved"), "{message}");
            assert!(!requests.iter().any(|r| r["method"]
                .as_str()
                .is_some_and(|m| m.starts_with("Input."))));
        }
    }

    #[tokio::test]
    async fn protected_menu_cleanup_requires_a_positive_protocol_reply() {
        let (result, requests) = query(true, "", committed(None), Query::MalformedAccessible).await;
        assert_eq!(result.unwrap(), "false");
        assert_eq!(requests[0]["method"], "Page.getFrameTree");
        for (error, accessible, blocked) in [
            ("", "true", "false"),
            ("debugger_access_denied: protected frame", "false", "true"),
            ("no isolated world on this target", "false", "false"),
            ("ordinary renderer error", "false", "false"),
        ] {
            for (kind, expected) in [(Query::Accessible, accessible), (Query::Blocked, blocked)] {
                let (result, requests) = query(true, error, committed(None), kind).await;
                assert_eq!(result.unwrap(), expected);
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0]["method"], "Page.getFrameTree");
            }
        }
    }
}

#[cfg(test)]
mod screenshot_window_preparation_tests {
    use super::*;

    #[test]
    fn window_restoration_requires_permission_and_observed_normal_state() {
        let restored = serde_json::json!({"platform":"win","applicable":true,"windowId":9,
            "before":"minimized","state":"normal","restored":true});
        assert!(validate_screenshot_window_preparation(restored.clone(), true).is_ok());
        assert!(validate_screenshot_window_preparation(restored.clone(), false).is_err());
        let mut unknown = restored.clone();
        unknown["state"] = serde_json::json!("minimized");
        assert!(validate_screenshot_window_preparation(unknown, true).is_err());
        let mut missing = restored;
        missing.as_object_mut().unwrap().remove("windowId");
        assert!(validate_screenshot_window_preparation(missing, true).is_err());
        assert!(validate_screenshot_window_preparation(serde_json::json!({}), false).is_err());
        assert!(validate_screenshot_window_preparation(
            serde_json::json!({
            "platform":"mac","applicable":false,"restored":false}),
            false
        )
        .is_ok());
    }

    #[test]
    fn lost_authorized_window_reply_is_not_a_retryable_transport_failure() {
        let timeout = "relay timeout after 8000ms: screenshot window restoration";
        assert!(crate::error_envelope::classify_error(timeout).retryable);
        let guarded = screenshot_window_preparation_error(timeout.into(), true);
        let metadata = crate::error_envelope::classify_error(&guarded);
        assert_eq!(metadata.code, "action_outcome_unknown");
        assert!(!metadata.retryable);
        assert_eq!(
            screenshot_window_preparation_error(timeout.into(), false),
            timeout
        );
        let refusal = "screenshot_window_restore_unavailable: Windows relay only";
        assert_eq!(
            screenshot_window_preparation_error(refusal.into(), true),
            refusal
        );
    }

    #[test]
    fn legacy_window_preflight_fallback_matches_only_its_exact_unsupported_method() {
        assert!(extension_method_unsupported(
            r#"CDP error (ABExt.prepareScreenshot): {"code":-32601,"message":"'ABExt.prepareScreenshot' wasn't found"}"#,
            "ABExt.prepareScreenshot"
        ));
        for error in [
            "permission denied",
            "relay timeout",
            "Unknown method: ABExt.inspectTab",
        ] {
            assert!(!extension_method_unsupported(
                error,
                "ABExt.prepareScreenshot"
            ));
        }
    }
}

#[cfg(test)]
mod extension_frames_tests {
    use super::*;

    #[test]
    fn the_note_names_what_was_removed() {
        let out = json!({"removed": [
            {"extension": "aeblfdkhhhdcdjpifhhbdiojplfjncoa", "tag": "iframe", "host": "com-1password-uso"},
            {"extension": "", "tag": "com-1password-menu", "host": "com-1password-menu"}
        ], "frames": 2});
        let note = extension_frames_note(&out).unwrap();
        assert!(note.contains("removed 2 frame(s)"), "{note}");
        assert!(note.contains("(1Password)"), "{note}");
        assert!(extension_frames_note(&json!({"removed": []})).is_err());
        let other = json!({"removed": [{"extension": "abcdabcdabcdabcdabcdabcdabcdabcd", "tag": "iframe", "host": ""}]});
        assert!(extension_frames_note(&other)
            .unwrap()
            .contains("extension abcdabcd"));
    }
}

#[cfg(test)]
#[path = "blank_bootstrap_tests.rs"]
mod blank_bootstrap_tests;

#[cfg(test)]
mod own_popup_tests {
    use super::relay_tab_opened_by_ours;
    use serde_json::json;
    use std::collections::HashSet;

    /// A tab one of the session's own tabs opened is the session's own when
    /// it is attached later; the user's tabs and other sessions' are not.
    #[test]
    fn a_tab_our_tab_opened_is_ours_when_attached_later() {
        let ours: HashSet<i64> = [10].into();
        let tabs = vec![
            json!({ "id": 10, "groupId": 7, "url": "https://app.test/" }),
            // in our exclusive group (Chrome adds a pop-up to its source tab's group)
            json!({ "id": 11, "groupId": 7, "openerTabId": 3, "url": "https://sso.test/" }),
            // ungrouped, opened by our tab
            json!({ "id": 12, "groupId": -1, "openerTabId": 10, "url": "https://pay.test/" }),
            // the user's: no group, opener is the user's tab
            json!({ "id": 13, "groupId": -1, "openerTabId": 3, "url": "https://mail.test/" }),
            // another session's group, even with our tab as opener
            json!({ "id": 14, "groupId": 99, "openerTabId": 10, "url": "https://x.test/" }),
        ];
        assert!(relay_tab_opened_by_ours(&tabs, 11, &ours, false));
        assert!(relay_tab_opened_by_ours(&tabs, 12, &ours, false));
        assert!(!relay_tab_opened_by_ours(&tabs, 13, &ours, false));
        assert!(!relay_tab_opened_by_ours(&tabs, 14, &ours, false));
        assert!(
            !relay_tab_opened_by_ours(&tabs, 10, &ours, false),
            "our own tab is not a pop-up"
        );
        assert!(!relay_tab_opened_by_ours(&tabs, 404, &ours, false));
    }

    /// In a shared project tab group, group membership alone is not
    /// session-specific provenance: another session's pop-up in the same group
    /// must not be claimed, while a pop-up whose opener is explicitly our tab
    /// still is.
    #[test]
    fn shared_group_requires_session_specific_opener() {
        let ours: HashSet<i64> = [10].into();
        let tabs = vec![
            json!({ "id": 10, "groupId": 7, "url": "https://app-a.test/" }),
            json!({ "id": 20, "groupId": 7, "url": "https://app-b.test/" }),
            // Session B's pop-up in the shared group (opener is B's tab 20)
            json!({ "id": 21, "groupId": 7, "openerTabId": 20, "url": "https://sso-b.test/" }),
            // Ambiguous pop-up in the shared group (opener is user's front tab 3)
            json!({ "id": 22, "groupId": 7, "openerTabId": 3, "url": "https://sso-ambig.test/" }),
            // Session A's own pop-up in the shared group (opener is A's tab 10)
            json!({ "id": 11, "groupId": 7, "openerTabId": 10, "url": "https://sso-a.test/" }),
            // Session A's ungrouped pop-up window (opener is A's tab 10)
            json!({ "id": 12, "groupId": -1, "openerTabId": 10, "url": "https://oauth-a.test/" }),
        ];
        assert!(!relay_tab_opened_by_ours(&tabs, 21, &ours, true));
        assert!(!relay_tab_opened_by_ours(&tabs, 22, &ours, true));
        // Even with group_shared=false, another tab (20) in group 7 outside `ours`
        // blocks group-only attribution.
        assert!(!relay_tab_opened_by_ours(&tabs, 21, &ours, false));
        assert!(!relay_tab_opened_by_ours(&tabs, 22, &ours, false));
        // Explicit opener in `ours` still passes in a shared group.
        assert!(relay_tab_opened_by_ours(&tabs, 11, &ours, true));
        assert!(relay_tab_opened_by_ours(&tabs, 12, &ours, true));

        // Even if Session B already closed its tab 20, group_shared=true still
        // refuses group-only attribution for B's leftover pop-up.
        let b_closed = vec![
            json!({ "id": 10, "groupId": 7, "url": "https://app-a.test/" }),
            json!({ "id": 21, "groupId": 7, "openerTabId": 20, "url": "https://sso-b.test/" }),
        ];
        assert!(!relay_tab_opened_by_ours(&b_closed, 21, &ours, true));
    }
}

/// `open` onto Chrome's own error page, and `close` of a session that adopted
/// tabs: neither may report what did not happen.
#[cfg(test)]
mod truthful_open_close_tests {
    use super::*;

    const ERROR_PAGE: &str = "chrome-error://chromewebdata/";

    fn page(tab_id: u32, target_id: &str, url: &str) -> PageInfo {
        PageInfo {
            tab_id,
            label: None,
            target_id: target_id.to_string(),
            session_id: format!("S-{target_id}"),
            url: url.to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        }
    }

    /// A fake tab whose main frame shows `url` (and `unreachable`, if any),
    /// and whose page answers the error-code read with `code`.
    async fn tab_showing(
        url: &'static str,
        unreachable: Option<&'static str>,
        code: &'static str,
    ) -> (BrowserManager, fake_cdp::Log) {
        let (endpoint, log) = fake_cdp::start_with(move |req| match req["method"].as_str() {
            Some("Page.getFrameTree") => {
                let mut frame = json!({"id": "F", "loaderId": "L", "url": url,
                                       "securityOrigin": "://", "mimeType": "text/html"});
                if let Some(u) = unreachable {
                    frame["unreachableUrl"] = json!(u);
                }
                json!({"frameTree": {"frame": frame}})
            }
            // chrome-use's own reads run in an isolated world, never the page's.
            Some("Page.createIsolatedWorld") => json!({"executionContextId": 7}),
            Some("Runtime.evaluate") => json!({"result": {"type": "string", "value": code}}),
            _ => json!({}),
        })
        .await;
        let mut mgr = BrowserManager::for_test(&endpoint, vec![page(1, "T1", url)]).await;
        // The session's own tab, as `open` navigates or creates it.
        mgr.created_targets.insert("T1".to_string());
        (mgr, log)
    }

    #[test]
    fn a_chrome_error_page_is_a_failed_load_and_says_so() {
        assert!(is_chrome_error_url(ERROR_PAGE));
        assert!(is_chrome_error_url("CHROME-ERROR://chromewebdata/"));
        assert!(!is_chrome_error_url("https://example.com/404"));
        let m = failed_load_message(
            "http://127.0.0.1:18799/",
            Some("http://127.0.0.1:18799/"),
            Some("ERR_CONNECTION_REFUSED"),
        );
        assert!(
            m.starts_with("navigation_incomplete: Navigation to http://127.0.0.1:18799/ failed."),
            "{m}"
        );
        assert!(m.contains("ERR_CONNECTION_REFUSED"), "{m}");
        let m = failed_load_message("https://a.invalid/", None, None);
        assert!(m.contains("not readable"), "{m}");
        assert!(!is_failed_load_error(&m));
    }

    #[test]
    fn an_empty_http_error_response_did_load() {
        assert!(error_page_code_is_failed_load(Some(
            "ERR_CONNECTION_REFUSED"
        )));
        assert!(error_page_code_is_failed_load(Some(
            "DNS_PROBE_FINISHED_NXDOMAIN"
        )));
        assert!(error_page_code_is_failed_load(None));
        assert!(!error_page_code_is_failed_load(Some("HTTP ERROR 404")));
        assert!(!error_page_code_is_failed_load(Some("HTTP ERROR 500")));
    }

    /// The relay's case: a redirect to a port nothing listens on lands on
    /// Chrome's error page, which "loads". That is a failed navigation that
    /// names the requested URL, where it went and Chrome's error code.
    #[tokio::test]
    async fn open_landing_on_chromes_error_page_is_navigation_incomplete() {
        let (mgr, _) = tab_showing(
            ERROR_PAGE,
            Some("http://127.0.0.1:8799/"),
            "ERR_CONNECTION_REFUSED",
        )
        .await;
        let error = mgr
            .failed_load_error("http://127.0.0.1:8765/redirect-port", ERROR_PAGE)
            .await
            .expect("Chrome's error page is not a loaded page");
        assert!(
            error.starts_with(
                "navigation_incomplete: Navigation to http://127.0.0.1:8765/redirect-port failed \
                 (it was loading http://127.0.0.1:8799/). Chrome shows its error page: \
                 ERR_CONNECTION_REFUSED."
            ),
            "{error}"
        );
    }

    /// A page that loaded is never read for an error code: no script runs in
    /// a site's page for this check.
    #[tokio::test]
    async fn a_page_that_loaded_is_not_a_failed_load() {
        let (mgr, log) = tab_showing("https://example.test/", None, "").await;
        assert_eq!(
            mgr.failed_load_error("https://example.test/", "https://example.test/")
                .await,
            None
        );
        assert!(
            !log.lock().unwrap().iter().any(|m| m == "Runtime.evaluate"),
            "{:?}",
            log.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn an_http_status_survives_an_unreadable_error_label() {
        let (endpoint, _) = fake_cdp::start_with(|req| match req["method"].as_str() {
            Some("Page.createIsolatedWorld") => json!({"executionContextId": 7}),
            Some("Runtime.evaluate") => {
                if req["params"]["expression"]
                    .to_string()
                    .contains("responseStatus")
                {
                    json!({"result": {"type": "number", "value": 404}})
                } else {
                    json!({"result": {"type": "string", "value": ""}})
                }
            }
            _ => json!({}),
        })
        .await;
        let mgr = BrowserManager::for_test(&endpoint, vec![page(1, "T1", ERROR_PAGE)]).await;
        assert!(mgr
            .failed_load_error("https://example.test/", ERROR_PAGE)
            .await
            .is_none());
    }

    /// An empty 404 shows Chrome's "HTTP ERROR 404" page, but the server
    /// answered: `open` reports it as loaded, as over direct CDP.
    #[tokio::test]
    async fn an_empty_http_error_page_is_not_a_failed_load() {
        let (mgr, _) = tab_showing(
            ERROR_PAGE,
            Some("http://127.0.0.1:8765/nope"),
            "HTTP ERROR 404",
        )
        .await;
        assert_eq!(
            mgr.failed_load_error("http://127.0.0.1:8765/nope", ERROR_PAGE)
                .await,
            None
        );
    }

    /// A fake tab that starts on `start_url`, then after an in-page
    /// `location.href = ...` jump lands on `landed_url` (with optional
    /// `unreachable` and `.error-code`).
    async fn tab_for_in_page_jump(
        start_url: &'static str,
        landed_url: &'static str,
        unreachable: Option<&'static str>,
        code: &'static str,
    ) -> BrowserManager {
        use std::sync::atomic::{AtomicBool, Ordering};
        let jumped = Arc::new(AtomicBool::new(false));
        let jumped_cb = jumped.clone();
        let (endpoint, _) = fake_cdp::start_with_events(move |req| {
            let sid = req
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("S-T1");
            match req["method"].as_str() {
                Some("Page.getFrameTree") => {
                    let after = jumped_cb.load(Ordering::SeqCst);
                    let u = if after { landed_url } else { start_url };
                    let mut frame = json!({
                        "id": "F",
                        "loaderId": if after { "L2" } else { "L1" },
                        "url": u,
                        "securityOrigin": "://",
                        "mimeType": "text/html"
                    });
                    if after {
                        if let Some(unr) = unreachable {
                            frame["unreachableUrl"] = json!(unr);
                        }
                    }
                    (Ok(json!({"frameTree": {"frame": frame}})), Vec::new())
                }
                Some("Page.createIsolatedWorld") => {
                    (Ok(json!({"executionContextId": 7})), Vec::new())
                }
                Some("Runtime.evaluate") => {
                    let expr = req
                        .pointer("/params/expression")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if expr.starts_with("location.href = ") {
                        jumped_cb.store(true, Ordering::SeqCst);
                        let events = vec![
                            json!({
                                "method": "Page.frameStartedNavigating",
                                "sessionId": sid,
                                "params": { "frameId": "F" }
                            }),
                            json!({
                                "method": "Page.loadEventFired",
                                "sessionId": sid,
                                "params": {}
                            }),
                        ];
                        (
                            Ok(json!({"result": {"type": "string", "value": ""}})),
                            events,
                        )
                    } else if expr == "location.href" {
                        let u = if jumped_cb.load(Ordering::SeqCst) {
                            landed_url
                        } else {
                            start_url
                        };
                        (
                            Ok(json!({"result": {"type": "string", "value": u}})),
                            Vec::new(),
                        )
                    } else if expr == "document.title" {
                        (
                            Ok(json!({"result": {"type": "string", "value": "Title"}})),
                            Vec::new(),
                        )
                    } else if expr.contains(".error-code") {
                        (
                            Ok(json!({"result": {"type": "string", "value": code}})),
                            Vec::new(),
                        )
                    } else {
                        (
                            Ok(json!({"result": {"type": "string", "value": ""}})),
                            Vec::new(),
                        )
                    }
                }
                _ => (Ok(json!({})), Vec::new()),
            }
        })
        .await;
        let mut mgr = BrowserManager::for_test(&endpoint, vec![page(1, "T1", start_url)]).await;
        mgr.created_targets.insert("T1".to_string());
        mgr
    }

    /// A same-origin in-page jump whose target redirects to an unreachable
    /// port lands on Chrome's error page; `try_in_page_jump` must report
    /// `navigation_incomplete` instead of returning success.
    #[tokio::test]
    async fn in_page_jump_landing_on_chromes_error_page_is_navigation_incomplete() {
        let mut mgr = tab_for_in_page_jump(
            "http://127.0.0.1:8765/owned",
            ERROR_PAGE,
            Some("http://127.0.0.1:8799/"),
            "ERR_CONNECTION_REFUSED",
        )
        .await;
        let err = mgr
            .try_in_page_jump("http://127.0.0.1:8765/redirect-port", WaitUntil::Load)
            .await
            .expect_err("in-page jump to error page must fail");
        assert!(is_failed_load_error(&err), "{err}");
        assert!(err.contains("ERR_CONNECTION_REFUSED"), "{err}");
        assert!(err.contains("http://127.0.0.1:8799/"), "{err}");
    }

    /// A same-origin in-page jump to an empty HTTP 404 still loaded and still
    /// succeeds, matching direct CDP and the non-in-page path.
    #[tokio::test]
    async fn in_page_jump_to_empty_http_error_still_succeeds() {
        let mut mgr = tab_for_in_page_jump(
            "http://127.0.0.1:8765/owned",
            ERROR_PAGE,
            Some("http://127.0.0.1:8765/nope"),
            "HTTP ERROR 404",
        )
        .await;
        let done = mgr
            .try_in_page_jump("http://127.0.0.1:8765/nope", WaitUntil::Load)
            .await
            .expect("empty HTTP 404 did load")
            .expect("same-origin in-page jump should run");
        assert_eq!(done["navigation"], "in-page");
    }

    /// A normal same-origin in-page jump still succeeds without running an
    /// error-code read.
    #[tokio::test]
    async fn in_page_jump_to_loaded_page_succeeds() {
        let mut mgr = tab_for_in_page_jump(
            "http://127.0.0.1:8765/owned",
            "http://127.0.0.1:8765/next",
            None,
            "",
        )
        .await;
        let done = mgr
            .try_in_page_jump("http://127.0.0.1:8765/next", WaitUntil::Load)
            .await
            .expect("normal page did load")
            .expect("same-origin in-page jump should run");
        assert_eq!(done["navigation"], "in-page");
        assert_eq!(done["url"], "http://127.0.0.1:8765/next");
    }

    #[tokio::test]
    async fn a_preexisting_foreign_tab_cannot_be_promoted_to_a_late_popup() {
        let (endpoint, _) = fake_cdp::start().await;
        let mut mgr =
            BrowserManager::for_test(&endpoint, vec![page(1, "FOREIGN", "https://user.example/")])
                .await;
        mgr.created_targets.insert("MINE".into());
        mgr.foreign_at_connect.insert("FOREIGN".into());
        let target = serde_json::from_value(json!({
            "type": "page", "targetId": "FOREIGN", "openerId": "MINE"
        }))
        .unwrap();
        assert!(!mgr.claim_if_opened_by_own_tab(&target).await);
        assert!(!mgr.created_targets.contains("FOREIGN"));
    }

    /// `close` names the adopted tabs it leaves open; a tab the session
    /// created is not among them.
    #[tokio::test]
    async fn adopted_tabs_are_the_ones_close_leaves_open() {
        let (endpoint, _) = fake_cdp::start().await;
        let mut mgr = BrowserManager::for_test(
            &endpoint,
            vec![
                page(1, "ADOPTED", "https://user.example/"),
                page(2, "MINE", "https://mine.example/"),
            ],
        )
        .await;
        mgr.adopted_targets.insert("ADOPTED".to_string());
        mgr.created_targets.insert("MINE".to_string());
        assert_eq!(
            mgr.adopted_pages_summary(),
            vec![json!({"tabId": "t1", "targetId": "ADOPTED", "url": "https://user.example/"})]
        );
    }
}

#[cfg(test)]
#[path = "tab_new_ready_tests.rs"]
mod tab_new_ready_tests;
