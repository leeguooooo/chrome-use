//! Relay between the `ab-connect` browser extension and the daemon's `CdpClient`.
//!
//! The extension speaks a small CDP-over-WebSocket "envelope" protocol (adapted
//! from openclaw-browser-relay) and drives the user's real tabs via per-tab
//! `chrome.debugger`. The daemon's `CdpClient`, however, expects a **browser-
//! level** CDP endpoint (`Target.getTargets` / `Target.attachToTarget` → a
//! `sessionId`, then per-session commands). This relay bridges the two: it
//! tracks the targets the extension reports, answers the browser-level
//! `Target.*` discovery commands LOCALLY, and forwards everything else to the
//! extension as `forwardCDPCommand`. That keeps `CdpClient` and `browser.rs`
//! unchanged.
//!
//! ## Multiple clients (concurrent agents on one shared browser)
//!
//! Several chrome-use daemons (one per `--session`) can connect to the same
//! relay/Chrome at once. The extension is a single peer, so the relay must
//! demultiplex: every forwarded command is re-keyed to a relay-global id mapped
//! back to the originating client, and the extension's reply is routed to **only
//! that client** (with its original id restored). Command ids from different
//! clients therefore never collide, and one client never sees another's command
//! replies. CDP *events* (no id) fan out to all clients, which ignore events for
//! sessions they didn't attach.
//!
//! This module is the pure translation core (no I/O) so the protocol can be
//! unit-tested; the tokio WebSocket server that drives it lives alongside.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

/// Protocol version advertised in the connect handshake (matches the extension).
pub const RELAY_PROTOCOL: i64 = 3;

/// Identifies one connected CDP client (chrome-use daemon) for routing.
pub type ClientId = u64;

/// One target (tab) the extension has attached, as the relay tracks it.
#[derive(Clone)]
struct TargetEntry {
    session_id: String,
    target_info: Value,
    /// For a child target a tab auto-attached (a worker), the tab's session:
    /// the child goes when its tab does (#519). `None` for a tab itself.
    parent_session: Option<String>,
}

/// Relay translation state: the targets the extension exposes, plus the
/// in-flight command map used to route extension replies back to the right
/// client.
#[derive(Default)]
pub struct RelayState {
    /// Capabilities announced by the connected extension. An older extension
    /// reports none, allowing daemons to fail unsupported operations clearly.
    extension_capabilities: HashSet<String>,
    /// targetId -> entry
    targets: HashMap<String, TargetEntry>,
    /// relay-global command id -> (client that sent it, its original id)
    pending: HashMap<i64, (ClientId, Value)>,
    /// monotonic source of relay-global command ids
    next_global_id: i64,
    /// Group-scoped isolation (issue #40). A tab group belongs to exactly one
    /// agent/session; the relay scopes `Target.getTargets` per client to its own
    /// group so the daemon can safely adopt new tabs (follow-popup, cross-session
    /// adopt) without ever seeing the user's or another agent's tabs.
    ///
    /// clientId -> group name. A client that never announced a group (older
    /// daemon) is absent here and gets the full, UNSCOPED target list — so this
    /// is fully backward-compatible.
    client_groups: HashMap<ClientId, String>,
    /// clientId -> the daemon's own session name (`AGENT_BROWSER_SESSION`),
    /// announced with its group. Forwarded with each command as
    /// `agentSession`, so the extension can keep a tab the user lent to one
    /// panel conversation away from every other session. The group is a
    /// display title and can change; the session name cannot.
    client_sessions: HashMap<ClientId, String>,
    /// targetId -> group name. Created and duplicated tabs are tagged from the
    /// command's `agentGroup`; an explicitly adopted tab is tagged to the adopter;
    /// a pop-up inherits its opener's group.
    target_group: HashMap<String, String>,
    /// Relay-global id of an in-flight target-creating command to its
    /// `agentGroup`, so the reply's `targetId` can be tagged with that group.
    pending_target_group: HashMap<i64, String>,
    /// Relay-global id of an in-flight `ABExt.renameGroup` to its old and new
    /// titles. The extension files every tab it announces under its Chrome
    /// group's current title, so once it reports the group relabelled, the
    /// clients and tabs filed under the old title move to the new one (see
    /// [`RelayState::follow_group_rename`]). Kept when the asking client
    /// disconnects: the group is relabelled either way.
    pending_group_renames: HashMap<i64, (String, String)>,
    /// Sessions of OOPIF (cross-origin iframe) child targets the extension
    /// auto-attached (flat `Target.setAutoAttach`). Unlike the page-level
    /// `cb-tab-*` attaches (which the relay consumes to maintain `targets`),
    /// these are FORWARDED to clients so the daemon can build its
    /// `iframe_sessions` map and pierce cross-origin iframes (e.g. the Google
    /// GSI sign-in iframe). Tracked here so the matching `detachedFromTarget`
    /// is forwarded too — and so they're never mistaken for a tab in
    /// `getTargets` (they're not added to `targets`). (OAuth/OOPIF support)
    /// Session -> the frame's targetId, which `ABRelay.iframeSessions` hands
    /// back to a daemon that missed the attach (#882).
    oopif_sessions: HashMap<String, String>,
    /// Child iframe session -> parent session, for event routing.
    oopif_parents: HashMap<String, String>,
}

/// What to do with a raw CDP command received from a `CdpClient`.
#[derive(Debug, PartialEq)]
pub enum ClientRoute {
    /// Answer locally; the value is a raw CDP response `{id, result}` to send
    /// back to the originating client only.
    Local(Value),
    /// Forward to the extension; the value is a `forwardCDPCommand` envelope
    /// already re-keyed to a relay-global id.
    Forward(Value),
}

/// An output the relay emits while handling an extension message.
#[derive(Debug, PartialEq)]
pub enum RelayOut {
    /// Send this raw CDP message to clients. `to = Some(id)` targets one client
    /// (a command reply); `to = None` broadcasts (a CDP event).
    ToClient { to: Option<ClientId>, msg: Value },
    /// Page event for an identified session group; legacy clients still receive it.
    GroupEvent { group: String, msg: Value },
    /// Send this envelope message back to the extension.
    ToExt(Value),
}

impl RelayState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clients with a different announced group must not parse this page event.
    /// Clients without a group keep the legacy discovery behavior.
    pub fn excluded_clients_for_group(&self, group: &str) -> HashSet<ClientId> {
        self.client_groups
            .iter()
            .filter(|(_, g)| g.as_str() != group)
            .map(|(id, _)| *id)
            .collect()
    }

    fn group_for_session(&self, session: Option<&str>) -> Option<String> {
        let mut current = session?;
        let mut seen = HashSet::new();
        while seen.insert(current) {
            if let Some((target, entry)) =
                self.targets.iter().find(|(_, e)| e.session_id == current)
            {
                if let Some(group) = self.target_group.get(target) {
                    return Some(group.clone());
                }
                current = entry.parent_session.as_deref()?;
            } else {
                current = self.oopif_parents.get(current)?.as_str();
            }
        }
        None
    }

    /// The page session an out-of-process frame session hangs under, through
    /// any nesting. `None` for a session the relay holds no frame record of.
    fn oopif_root<'a>(&'a self, session: &'a str) -> Option<&'a str> {
        let mut current = session;
        let mut seen = HashSet::new();
        while let Some(parent) = self.oopif_parents.get(current) {
            if !seen.insert(current) {
                return None;
            }
            current = parent.as_str();
        }
        (current != session).then_some(current)
    }

    /// Every frame session nested under `session`, at any depth.
    fn iframe_descendants(&self, session: &str) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        let mut frontier = vec![session.to_string()];
        while let Some(parent) = frontier.pop() {
            for (child, p) in &self.oopif_parents {
                if *p == parent && child != session && !found.contains(child) {
                    found.push(child.clone());
                    frontier.push(child.clone());
                }
            }
        }
        found.sort();
        found
    }

    fn forget_iframe_children(&mut self, session: &str) {
        let mut gone = HashSet::from([session.to_string()]);
        loop {
            let children: Vec<String> = self
                .oopif_parents
                .iter()
                .filter(|(_, parent)| gone.contains(*parent))
                .map(|(id, _)| id.clone())
                .collect();
            if children.is_empty() {
                break;
            }
            for child in children {
                self.oopif_parents.remove(&child);
                self.oopif_sessions.remove(&child);
                gone.insert(child);
            }
        }
    }

    fn page_event(&self, session: Option<&str>, msg: Value) -> RelayOut {
        match self.group_for_session(session) {
            Some(group) => RelayOut::GroupEvent { group, msg },
            None => RelayOut::ToClient { to: None, msg },
        }
    }

    pub fn set_extension_capabilities<I, S>(&mut self, capabilities: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extension_capabilities = capabilities.into_iter().map(Into::into).collect();
    }

    /// The challenge the relay sends to the extension as soon as it connects,
    /// kicking off the connect handshake.
    pub fn connect_challenge(nonce: &str) -> Value {
        json!({ "type": "event", "event": "connect.challenge", "payload": { "nonce": nonce } })
    }

    /// A keepalive ping for the extension.
    pub fn ping() -> Value {
        json!({ "method": "ping" })
    }

    /// Forget a disconnected client's in-flight commands so its orphaned
    /// `pending` entries don't leak.
    pub fn drop_client(&mut self, client_id: ClientId) {
        let dropped: Vec<i64> = self
            .pending
            .iter()
            .filter_map(|(gid, (cid, _))| (*cid == client_id).then_some(*gid))
            .collect();
        for gid in dropped {
            self.pending_target_group.remove(&gid);
        }
        self.pending.retain(|_, (cid, _)| *cid != client_id);
        self.client_groups.remove(&client_id);
        self.client_sessions.remove(&client_id);
    }

    /// Route a raw CDP command `{id, method, params?, sessionId?}` from a
    /// `CdpClient`: answer browser-level `Target.*` discovery locally, forward
    /// the rest to the extension under a relay-global id keyed to `client_id`.
    pub fn route_client_command(&mut self, client_id: ClientId, raw: &Value) -> ClientRoute {
        let id = raw.get("id").cloned().unwrap_or(Value::Null);
        let method = raw.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = raw.get("params").cloned().unwrap_or_else(|| json!({}));
        let session_id = raw.get("sessionId").and_then(|s| s.as_str());

        match method {
            // Browser-level command the daemon uses as its liveness probe
            // (`is_connection_alive` → `Browser.getVersion`). The extension only
            // speaks per-tab `chrome.debugger`, so forwarding it errors → the
            // daemon would deem the connection dead and reconnect+re-discover on
            // EVERY command, resetting the active tab (eval/screenshot drift).
            // Answer it locally so the relay connection reads as alive.
            "Browser.getVersion" => ClientRoute::Local(json!({
                "id": id,
                "result": {
                    "protocolVersion": "1.3",
                    "product": "Chrome/ab-connect-relay",
                    "revision": "",
                    "userAgent": "",
                    "jsVersion": ""
                }
            })),
            // Non-CDP control message: a daemon announces which tab group
            // (session) it owns, so getTargets can be scoped to it (issue #40).
            "ABRelay.setGroup" => {
                if let Some(g) = params.get("group").and_then(|g| g.as_str()) {
                    if !g.is_empty() {
                        self.client_groups.insert(client_id, g.to_string());
                    }
                }
                if let Some(s) = params.get("session").and_then(|s| s.as_str()) {
                    if !s.is_empty() {
                        self.client_sessions.insert(client_id, s.to_string());
                    }
                }
                ClientRoute::Local(json!({ "id": id, "result": {} }))
            }
            "ABRelay.getCapabilities" => {
                let mut capabilities: Vec<&str> = self
                    .extension_capabilities
                    .iter()
                    .map(String::as_str)
                    .collect();
                capabilities.sort_unstable();
                ClientRoute::Local(json!({
                    "id": id,
                    "result": { "capabilities": capabilities }
                }))
            }
            // The extension owns discovery and auto-attachment, including
            // recursive iframe filters. A daemon's per-child setup is also
            // acknowledged locally; it must not overwrite the extension's
            // configuration through chrome.debugger.
            "Target.setDiscoverTargets" | "Target.setAutoAttach" => {
                ClientRoute::Local(json!({ "id": id, "result": {} }))
            }
            // Unscoped discovery for EXPLICIT cross-group adoption (`chrome-use
            // adopt`): returns every target the extension has attached, ignoring
            // group scoping, so an agent can find a specific pre-existing tab (the
            // user's, another session's) by URL/targetId and adopt it. Isolation
            // is preserved because the daemon only acts on the one tab it then
            // attaches (which the relay re-tags into the adopter's group).
            // The out-of-process frames under a page session, at any depth.
            // Chrome reports a frame's attach once; a daemon that dropped it
            // (it cleared its frame map after the event, or the frame outlived
            // a navigation) gets the sessions back from here instead of
            // resolving the frame's nodes on the page session (#882). Sent on
            // the page session, so an older relay forwards it to that tab
            // (where it fails) and not to whichever tab happens to be first.
            "ABRelay.iframeSessions" => {
                let page = session_id.unwrap_or("");
                let mut sessions: Vec<Value> = self
                    .oopif_sessions
                    .iter()
                    .filter(|(sid, target)| {
                        !target.is_empty() && self.oopif_root(sid.as_str()) == Some(page)
                    })
                    .map(|(sid, target)| json!({ "sessionId": sid, "targetId": target }))
                    .collect();
                sessions.sort_by(|a, b| a["sessionId"].as_str().cmp(&b["sessionId"].as_str()));
                ClientRoute::Local(json!({ "id": id, "result": { "sessions": sessions } }))
            }
            "ABRelay.getAllTargets" => {
                let infos: Vec<Value> = self
                    .targets
                    .values()
                    .map(|t| t.target_info.clone())
                    .collect();
                ClientRoute::Local(json!({ "id": id, "result": { "targetInfos": infos } }))
            }
            "Target.getTargets" => {
                // Scope to the client's own group when it announced one; an
                // un-announced (legacy) client gets the full list (back-compat).
                let scoped = self.client_groups.get(&client_id).cloned();
                let infos: Vec<Value> = self
                    .targets
                    .iter()
                    .filter(|(tid, _)| match &scoped {
                        Some(g) => self
                            .target_group
                            .get(*tid)
                            .map(|tg| tg == g)
                            .unwrap_or(false),
                        None => true,
                    })
                    .map(|(_, t)| t.target_info.clone())
                    .collect();
                ClientRoute::Local(json!({ "id": id, "result": { "targetInfos": infos } }))
            }
            "Target.attachToTarget" => {
                let target_id = params
                    .get("targetId")
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                match self.targets.get(target_id) {
                    Some(entry) => {
                        let session_id = entry.session_id.clone();
                        // Explicitly adopting a target makes it this client's
                        // (cross-session adopt, #21) — tag it into the adopter's
                        // group so it stays in that client's scoped getTargets and
                        // isn't churn-pruned.
                        if let Some(g) = self.client_groups.get(&client_id).cloned() {
                            self.target_group.insert(target_id.to_string(), g);
                        }
                        ClientRoute::Local(
                            json!({ "id": id, "result": { "sessionId": session_id } }),
                        )
                    }
                    None => ClientRoute::Local(json!({
                        "id": id,
                        "error": { "code": -32602, "message": format!("No such target {target_id}") }
                    })),
                }
            }
            // Everything else goes to the extension's chrome.debugger. Re-key the
            // id so this client's reply can be routed back unambiguously.
            _ => {
                self.next_global_id += 1;
                let gid = self.next_global_id;
                self.pending.insert(gid, (client_id, id));
                // Remember the group a target-creating command carries so its
                // reply can be attributed even when attach arrives first.
                if method == "Target.createTarget" || method == "ABExt.duplicateTab" {
                    if let Some(g) = params.get("agentGroup").and_then(|g| g.as_str()) {
                        if !g.is_empty() {
                            self.pending_target_group.insert(gid, g.to_string());
                            self.client_groups
                                .entry(client_id)
                                .or_insert_with(|| g.to_string());
                        }
                    }
                }
                // `session name` relabels a session's group through here. The
                // extension trims both titles the same way.
                if method == "ABExt.renameGroup" {
                    let title = |key: &str| {
                        params
                            .get(key)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                            .map(str::to_string)
                    };
                    if let (Some(from), Some(to)) = (title("from"), title("to")) {
                        if from != to {
                            self.pending_group_renames.insert(gid, (from, to));
                        }
                    }
                }
                let mut forward = json!({
                    "id": gid,
                    "method": "forwardCDPCommand",
                    "params": { "method": method, "params": params, "sessionId": session_id },
                });
                if let Some(session) = self.client_sessions.get(&client_id) {
                    forward["params"]["agentSession"] = json!(session);
                }
                ClientRoute::Forward(forward)
            }
        }
    }

    /// Handle one decoded message from the extension. Updates target state and
    /// returns the messages to emit (routed to a client and/or back to the
    /// extension). `expected_token` is matched against the connect handshake.
    pub fn handle_ext_message(&mut self, msg: &Value, expected_token: &str) -> Vec<RelayOut> {
        // Connect handshake request from the extension.
        if msg.get("type").and_then(|t| t.as_str()) == Some("req")
            && msg.get("method").and_then(|m| m.as_str()) == Some("connect")
        {
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            let token = msg
                .get("params")
                .and_then(|p| p.get("auth"))
                .and_then(|a| a.get("token"))
                .and_then(|t| t.as_str())
                .unwrap_or("");
            let ok = !expected_token.is_empty() && token == expected_token;
            let mut res = json!({ "type": "res", "id": id, "ok": ok });
            if !ok {
                res["error"] = json!({ "message": "invalid relay token" });
            }
            return vec![RelayOut::ToExt(res)];
        }

        // A native Port can be constructed before Chrome reports a missing host.
        // Reply explicitly so the extension only marks a confirmed connection.
        if msg.get("method").and_then(|m| m.as_str()) == Some("ping") {
            return vec![RelayOut::ToExt(json!({ "method": "pong" }))];
        }
        // Keepalive.
        if msg.get("method").and_then(|m| m.as_str()) == Some("pong") {
            return vec![];
        }

        // The extension's full list of the tabs it holds (ab-connect 0.5.34,
        // #519), sent after it re-announces them on (re)connect and
        // periodically. Every other tab record is a tab whose detach this host
        // was never told about, or was told about before a late announce
        // re-added it: drop it, so `getTargets` lists only live tabs.
        if msg.get("method").and_then(|m| m.as_str()) == Some("relayTargets") {
            if let Some(list) = msg.get("targets").and_then(Value::as_array) {
                let held: HashSet<(String, String)> = list
                    .iter()
                    .filter_map(|t| {
                        Some((
                            t.get("targetId")?.as_str()?.to_string(),
                            t.get("sessionId")?.as_str()?.to_string(),
                        ))
                    })
                    .collect();
                self.retain_held_targets(&held);
            }
            return vec![];
        }

        // Response to a forwardCDPCommand we sent → route the raw CDP response
        // back to the client that issued it, with its original id restored.
        if msg.get("id").is_some()
            && (msg.get("result").is_some() || msg.get("error").is_some())
            && msg.get("method").is_none()
        {
            let gid = msg.get("id").and_then(|i| i.as_i64());
            // A target-creating reply: tag the new target with the request's
            // group, including when its attach event arrived before this reply.
            if let Some(g) = gid.and_then(|g| self.pending_target_group.remove(&g)) {
                if let Some(tid) = msg
                    .get("result")
                    .and_then(|r| r.get("targetId"))
                    .and_then(|t| t.as_str())
                {
                    self.target_group.insert(tid.to_string(), g);
                }
            }
            // A group the extension relabelled: only a reply that counts a
            // relabelled group changed the title Chrome shows.
            if let Some((from, to)) = gid.and_then(|g| self.pending_group_renames.remove(&g)) {
                let renamed = msg
                    .get("result")
                    .and_then(|r| r.get("renamed"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if renamed > 0 {
                    self.follow_group_rename(&from, &to);
                }
            }
            let (to, orig_id) = match gid.and_then(|g| self.pending.remove(&g)) {
                Some((client_id, orig)) => (Some(client_id), orig),
                // No mapping (stale/unknown id) — fall back to broadcasting with
                // whatever id the extension echoed.
                None => (None, msg.get("id").cloned().unwrap_or(Value::Null)),
            };
            let mut out = json!({ "id": orig_id });
            if let Some(r) = msg.get("result") {
                out["result"] = r.clone();
            }
            if let Some(e) = msg.get("error") {
                // CdpClient expects an error object; wrap a bare string.
                out["error"] = match e {
                    Value::String(s) => json!({ "code": -32000, "message": s }),
                    other => other.clone(),
                };
            }
            return vec![RelayOut::ToClient { to, msg: out }];
        }

        // A copy of a tab's event for a session that followed the tab as the
        // replacement of a tab Chrome discarded (ab-connect aliases the old
        // tab's `cb-tab-*` session to it). The relay drops the old session's
        // record with its tab, so the copy is routed by the tab's own session
        // (`tabSessionId`): to that tab's group, never to every client, and
        // dropped when the group is unknown. The tab's own event, forwarded
        // as `forwardCDPEvent`, keeps the relay's records; a copy changes
        // none, and a tab-level child target, which the relay keeps as state
        // and does not forward, is not forwarded as a copy either.
        if msg.get("method").and_then(|m| m.as_str()) == Some("forwardCDPAliasEvent") {
            let p = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let (Some(session_id), Some(tab_session), Some(inner_method)) = (
                p.get("sessionId").and_then(Value::as_str),
                p.get("tabSessionId").and_then(Value::as_str),
                p.get("method").and_then(Value::as_str),
            ) else {
                return vec![];
            };
            let inner_params = p.get("params").cloned().unwrap_or_else(|| json!({}));
            if inner_method == "Target.attachedToTarget"
                && inner_params
                    .pointer("/targetInfo/type")
                    .and_then(Value::as_str)
                    != Some("iframe")
            {
                return vec![];
            }
            let Some(group) = self.group_for_session(Some(tab_session)) else {
                return vec![];
            };
            return vec![RelayOut::GroupEvent {
                group,
                msg: json!({ "method": inner_method, "params": inner_params, "sessionId": session_id }),
            }];
        }

        // CDP event forwarded from a tab.
        if msg.get("method").and_then(|m| m.as_str()) == Some("forwardCDPEvent") {
            let p = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let inner_method = p.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let inner_params = p.get("params").cloned().unwrap_or_else(|| json!({}));
            let session_id = p.get("sessionId").and_then(|s| s.as_str());

            // Learn/forget targets from the extension's synthesized Target events.
            // We consume these to maintain state and do NOT forward them: abs
            // discovers targets by pulling getTargets, and forwarding a second
            // attachedToTarget would duplicate the one attachToTarget emits.
            match inner_method {
                "Target.attachedToTarget" => {
                    // OOPIF (cross-origin iframe) child session: the extension
                    // flat-auto-attached it. The daemon builds `iframe_sessions`
                    // from this event to snapshot INTO the iframe (so the GSI
                    // "Continue as …" button gets a ref instead of an opaque
                    // `Iframe` leaf). Forward it through instead of consuming —
                    // it's a sub-frame session, NOT a tab, so it never enters
                    // `targets`/`getTargets`. Remember the sid so its detach is
                    // forwarded too. (OAuth/OOPIF support)
                    let is_oopif = inner_params
                        .get("targetInfo")
                        .and_then(|i| i.get("type"))
                        .and_then(|t| t.as_str())
                        == Some("iframe");
                    if is_oopif {
                        if let Some(sid) = inner_params.get("sessionId").and_then(|s| s.as_str()) {
                            let target = inner_params
                                .pointer("/targetInfo/targetId")
                                .and_then(|t| t.as_str())
                                .unwrap_or("")
                                .to_string();
                            // A frame attached again (the debugger was idle-
                            // detached and came back) has one live session:
                            // the old one must not be handed out (#882).
                            let replaced: Vec<String> = self
                                .oopif_sessions
                                .iter()
                                .filter(|(old, t)| {
                                    !target.is_empty() && **t == target && old.as_str() != sid
                                })
                                .map(|(old, _)| old.clone())
                                .collect();
                            for old in replaced {
                                self.oopif_sessions.remove(&old);
                                self.oopif_parents.remove(&old);
                                self.forget_iframe_children(&old);
                            }
                            self.oopif_sessions.insert(sid.to_string(), target);
                            if let Some(parent) = session_id {
                                self.oopif_parents
                                    .insert(sid.to_string(), parent.to_string());
                            }
                        }
                        let mut ev = json!({ "method": inner_method, "params": inner_params });
                        if let Some(sid) = session_id {
                            ev["sessionId"] = json!(sid);
                        }
                        return vec![self.page_event(session_id, ev)];
                    }
                    if let Some(info) = inner_params.get("targetInfo") {
                        if let Some(tid) = info.get("targetId").and_then(|t| t.as_str()) {
                            let sid = inner_params
                                .get("sessionId")
                                .and_then(|s| s.as_str())
                                .unwrap_or("")
                                .to_string();
                            // Attribute the tab to a group for scoping (issue #40),
                            // unless we already know it (createTarget tag). An
                            // explicit `abGroup` from the extension wins; otherwise a
                            // pop-up inherits its opener's group via `openerTargetId`.
                            if !self.target_group.contains_key(tid) {
                                if let Some(g) = info
                                    .get("abGroup")
                                    .and_then(|g| g.as_str())
                                    .filter(|g| !g.is_empty())
                                {
                                    self.target_group.insert(tid.to_string(), g.to_string());
                                } else if let Some(opener) = info
                                    .get("openerTargetId")
                                    .and_then(|o| o.as_str())
                                    .filter(|o| !o.is_empty())
                                {
                                    if let Some(g) = self.target_group.get(opener).cloned() {
                                        self.target_group.insert(tid.to_string(), g);
                                    }
                                }
                            }
                            // A tab announces itself on its own `cb-tab-*`
                            // session; a child target (a worker) arrives on
                            // its tab's session with a session of its own.
                            let parent_session = session_id
                                .filter(|parent| !parent.is_empty() && *parent != sid)
                                .map(str::to_string);
                            if parent_session.is_none() && !sid.is_empty() {
                                // One tab has one page target. A record of the
                                // same tab under an older target id is stale
                                // and nothing else would ever remove it.
                                let stale: Vec<String> = self
                                    .targets
                                    .iter()
                                    .filter(|(other, e)| {
                                        other.as_str() != tid
                                            && e.parent_session.is_none()
                                            && e.session_id == sid
                                    })
                                    .map(|(other, _)| other.clone())
                                    .collect();
                                for other in stale {
                                    self.targets.remove(&other);
                                    self.target_group.remove(&other);
                                }
                            }
                            self.targets.insert(
                                tid.to_string(),
                                TargetEntry {
                                    session_id: sid,
                                    target_info: info.clone(),
                                    parent_session,
                                },
                            );
                        }
                    }
                    return vec![];
                }
                "Target.detachedFromTarget" => {
                    let gone = inner_params.get("sessionId").and_then(|s| s.as_str());
                    // An OOPIF child session went away (iframe removed / cross-
                    // process re-nav) — forward it so the daemon prunes the stale
                    // entry from `iframe_sessions`. (Pairs with the iframe attach
                    // forward above.)
                    if let Some(g) = gone {
                        if self.oopif_sessions.remove(g).is_some() {
                            let mut ev = json!({ "method": inner_method, "params": inner_params });
                            if let Some(sid) = session_id {
                                ev["sessionId"] = json!(sid);
                            }
                            let route = session_id.or(Some(g));
                            let mut out = vec![self.page_event(route, ev)];
                            // Frames nested in it go with it, and Chrome may
                            // not say so before its own detach: tell the
                            // daemon, or it keeps routing to dead sessions.
                            for child in self.iframe_descendants(g) {
                                out.push(self.page_event(
                                    route,
                                    json!({
                                        "method": "Target.detachedFromTarget",
                                        "params": { "sessionId": child },
                                        "sessionId": g,
                                    }),
                                ));
                            }
                            self.oopif_parents.remove(g);
                            self.forget_iframe_children(g);
                            return out;
                        }
                    }
                    if let Some(gone) = gone {
                        self.forget_iframe_children(gone);
                        // The session's own record, and every child target
                        // (worker) its tab carried: those die with the tab and
                        // Chrome sends no detach for them (#519).
                        let gone_tids: Vec<String> = self
                            .targets
                            .iter()
                            .filter(|(_, e)| {
                                e.session_id == gone || e.parent_session.as_deref() == Some(gone)
                            })
                            .map(|(tid, _)| tid.clone())
                            .collect();
                        for tid in gone_tids {
                            self.target_group.remove(&tid);
                            self.targets.remove(&tid);
                        }
                    }
                    return vec![];
                }
                // Keep each target's url current. It was recorded once at attach
                // and never updated, so `getAllTargets` described tabs by pages
                // they had long left, and URL-based adoption picked the wrong
                // tab (#357). Updated here and still forwarded below.
                "Page.frameNavigated" => {
                    let frame = inner_params.get("frame");
                    let top_level = frame
                        .map(|f| f.get("parentId").is_none_or(Value::is_null))
                        .unwrap_or(false);
                    if let (true, Some(sid), Some(url)) = (
                        top_level,
                        session_id,
                        frame.and_then(|f| f.get("url")).and_then(|u| u.as_str()),
                    ) {
                        for entry in self.targets.values_mut().filter(|e| e.session_id == sid) {
                            entry.target_info["url"] = json!(url);
                        }
                    }
                }
                "Target.targetInfoChanged" => {
                    if let Some(info) = inner_params.get("targetInfo") {
                        let tid = info.get("targetId").and_then(|t| t.as_str());
                        if let Some(entry) = tid.and_then(|tid| self.targets.get_mut(tid)) {
                            for key in ["url", "title"] {
                                if let Some(v) = info.get(key).filter(|v| v.is_string()) {
                                    entry.target_info[key] = v.clone();
                                }
                            }
                        }
                    }
                }
                _ => {}
            }

            // Regular CDP event → fan out to all clients (each filters by the
            // sessions it attached to).
            let mut ev = json!({ "method": inner_method, "params": inner_params });
            if let Some(sid) = session_id {
                ev["sessionId"] = json!(sid);
            }
            return vec![self.page_event(session_id, ev)];
        }

        vec![]
    }

    /// A Chrome group relabelled from `from` to `to`: the clients that
    /// announced `from` and the tabs filed under it go with it. Without this
    /// a tab the extension announces after the relabel (the replacement
    /// Chrome gives a discarded tab) is filed under `to`, which no client of
    /// the group is scoped to, and its session never sees it again.
    fn follow_group_rename(&mut self, from: &str, to: &str) {
        let groups = self
            .client_groups
            .values_mut()
            .chain(self.target_group.values_mut())
            .chain(self.pending_target_group.values_mut());
        for group in groups.filter(|g| g.as_str() == from) {
            *group = to.to_string();
        }
    }

    /// Keep only the tab records the extension holds (`(targetId, sessionId)`
    /// pairs) and the child targets of those tabs; drop the rest with their
    /// group tags.
    fn retain_held_targets(&mut self, held: &HashSet<(String, String)>) {
        let held_sessions: HashSet<&str> = held.iter().map(|(_, s)| s.as_str()).collect();
        let dropped: Vec<String> = self
            .targets
            .iter()
            .filter(|(tid, e)| match &e.parent_session {
                None => !held.contains(&((*tid).clone(), e.session_id.clone())),
                Some(parent) => !held_sessions.contains(parent.as_str()),
            })
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in dropped {
            if let Some(entry) = self.targets.remove(&tid) {
                self.forget_iframe_children(&entry.session_id);
            }
            self.target_group.remove(&tid);
        }
    }

    #[cfg(test)]
    fn seed_target(&mut self, target_id: &str, session_id: &str) {
        self.targets.insert(
            target_id.to_string(),
            TargetEntry {
                session_id: session_id.to_string(),
                target_info: json!({
                    "targetId": target_id,
                    "type": "page",
                    "title": "",
                    "url": "about:blank",
                    "attached": true,
                }),
                parent_session: None,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that missed a frame's attach gets the page's frame sessions,
    /// nested ones included, and only that page's (#882).
    #[test]
    fn iframe_sessions_lists_the_frames_under_one_page() {
        let mut s = RelayState::new();
        let attach = |parent: &str, child: &str, target: &str| {
            json!({"method":"forwardCDPEvent","params":{
                "sessionId": parent, "method":"Target.attachedToTarget","params":{
                    "sessionId": child, "targetInfo":{"targetId": target, "type":"iframe"}}}})
        };
        s.handle_ext_message(&attach("cb-tab-1", "child-a", "FA"), "");
        s.handle_ext_message(&attach("child-a", "child-b", "FB"), "");
        s.handle_ext_message(&attach("cb-tab-2", "child-c", "FC"), "");
        fn ask(s: &mut RelayState, page: &str) -> Value {
            let command = json!({
                "id": 7, "method": "ABRelay.iframeSessions", "params": {}, "sessionId": page
            });
            match s.route_client_command(1, &command) {
                ClientRoute::Local(v) => v["result"]["sessions"].clone(),
                other => panic!("answered locally: {other:?}"),
            }
        }
        assert_eq!(
            ask(&mut s, "cb-tab-1"),
            json!([
                {"sessionId": "child-a", "targetId": "FA"},
                {"sessionId": "child-b", "targetId": "FB"}
            ])
        );
        assert_eq!(
            ask(&mut s, "cb-tab-2"),
            json!([{"sessionId": "child-c", "targetId": "FC"}])
        );
        s.handle_ext_message(
            &json!({"method":"forwardCDPEvent","params":{
                "sessionId":"cb-tab-1","method":"Target.detachedFromTarget",
                "params":{"sessionId":"child-a"}}}),
            "",
        );
        assert_eq!(ask(&mut s, "cb-tab-1"), json!([]));
        assert_eq!(ask(&mut s, "unknown"), json!([]));
    }

    /// A frame attached again keeps only its new session; a parent's detach
    /// is forwarded for the frames nested in it too (#882).
    #[test]
    fn reattached_and_nested_frame_sessions_stay_current() {
        let mut s = RelayState::new();
        let attach = |parent: &str, child: &str, target: &str| {
            json!({"method":"forwardCDPEvent","params":{
                "sessionId": parent, "method":"Target.attachedToTarget","params":{
                    "sessionId": child, "targetInfo":{"targetId": target, "type":"iframe"}}}})
        };
        s.handle_ext_message(&attach("cb-tab-1", "old-a", "FA"), "");
        s.handle_ext_message(&attach("cb-tab-1", "new-a", "FA"), "");
        s.handle_ext_message(&attach("new-a", "nested", "FN"), "");
        let ask = s.route_client_command(
            1,
            &json!({"id": 1, "method": "ABRelay.iframeSessions", "params": {}, "sessionId": "cb-tab-1"}),
        );
        assert_eq!(
            ask,
            ClientRoute::Local(json!({"id": 1, "result": {"sessions": [
                {"sessionId": "nested", "targetId": "FN"},
                {"sessionId": "new-a", "targetId": "FA"}
            ]}}))
        );
        let out = s.handle_ext_message(
            &json!({"method":"forwardCDPEvent","params":{
                "sessionId":"cb-tab-1","method":"Target.detachedFromTarget",
                "params":{"sessionId":"new-a"}}}),
            "",
        );
        let detached: Vec<String> = out
            .iter()
            .filter_map(|o| match o {
                RelayOut::ToClient { msg, .. } | RelayOut::GroupEvent { msg, .. } => msg
                    .pointer("/params/sessionId")
                    .and_then(Value::as_str)
                    .map(String::from),
                _ => None,
            })
            .collect();
        assert_eq!(detached, vec!["new-a".to_string(), "nested".to_string()]);
        assert!(s.oopif_sessions.is_empty());
    }

    #[test]
    fn daemon_child_auto_attach_cannot_override_extension_filter() {
        let mut state = RelayState::new();
        for session in [None, Some("cb-tab-12"), Some("nested-iframe-session")] {
            let mut command = json!({
                "id": 42,
                "method": "Target.setAutoAttach",
                "params": {
                    "autoAttach": true,
                    "flatten": true,
                    "waitForDebuggerOnStart": false
                }
            });
            if let Some(session) = session {
                command["sessionId"] = json!(session);
            }
            assert_eq!(
                state.route_client_command(1, &command),
                ClientRoute::Local(json!({"id": 42, "result": {}}))
            );
        }
        assert!(state.pending.is_empty());
    }

    fn attached_event(target_id: &str, session_id: &str) -> Value {
        json!({
            "method": "forwardCDPEvent",
            "params": {
                "sessionId": session_id,
                "method": "Target.attachedToTarget",
                "params": {
                    "sessionId": session_id,
                    "targetInfo": { "targetId": target_id, "type": "page", "url": "https://x", "title": "X" }
                }
            }
        })
    }

    #[test]
    fn native_host_ping_confirms_liveness_without_broadcasting_to_clients() {
        let mut state = RelayState::new();
        assert_eq!(
            state.handle_ext_message(&json!({"method": "ping"}), ""),
            vec![RelayOut::ToExt(json!({"method": "pong"}))]
        );
        assert!(state
            .handle_ext_message(&json!({"method": "pong"}), "")
            .is_empty());
    }

    #[test]
    fn learns_target_from_attached_event_and_does_not_forward_it() {
        let mut s = RelayState::new();
        let out = s.handle_ext_message(&attached_event("T1", "cb-tab-1"), "tok");
        assert!(
            out.is_empty(),
            "attachedToTarget should be consumed, not forwarded"
        );
        // Now getTargets must report it.
        let route = s.route_client_command(1, &json!({ "id": 1, "method": "Target.getTargets" }));
        match route {
            ClientRoute::Local(v) => {
                let infos = v["result"]["targetInfos"].as_array().unwrap();
                assert_eq!(infos.len(), 1);
                assert_eq!(infos[0]["targetId"], "T1");
            }
            _ => panic!("getTargets must be local"),
        }
    }

    #[test]
    fn reattach_with_same_session_restores_target() {
        // Issue #17 recovery contract. A tab's chrome.debugger session is torn
        // down (cross-process nav, SW restart, …) then re-attached. The fix has
        // the extension reuse the SAME `cb-tab-<tabId>` id across that churn, so
        // after detach+reattach the relay must expose the NEW target under the
        // SAME session — which is exactly the session the daemon is still bound
        // to, so its eval/snapshot auto-follow the new page instead of going stale.
        let mut s = RelayState::new();
        s.handle_ext_message(&attached_event("T_old", "cb-tab-42"), "tok");
        s.handle_ext_message(
            &json!({
                "method": "forwardCDPEvent",
                "params": { "method": "Target.detachedFromTarget", "params": { "sessionId": "cb-tab-42" } }
            }),
            "tok",
        );
        s.handle_ext_message(&attached_event("T_new", "cb-tab-42"), "tok");

        let route = s.route_client_command(1, &json!({ "id": 1, "method": "Target.getTargets" }));
        match route {
            ClientRoute::Local(v) => {
                let infos = v["result"]["targetInfos"].as_array().unwrap();
                assert_eq!(infos.len(), 1, "only the new target should remain");
                assert_eq!(infos[0]["targetId"], "T_new");
            }
            _ => panic!("getTargets must be local"),
        }
        // The daemon's existing session id still resolves — to the new target.
        let route = s.route_client_command(
            1,
            &json!({ "id": 2, "method": "Target.attachToTarget", "params": { "targetId": "T_new" } }),
        );
        assert_eq!(
            route,
            ClientRoute::Local(json!({ "id": 2, "result": { "sessionId": "cb-tab-42" } }))
        );
    }

    #[test]
    fn oopif_iframe_attach_is_forwarded_not_consumed() {
        // A cross-origin iframe (OOPIF) child session the extension flat-auto-
        // attached must FLOW THROUGH to the daemon (it builds iframe_sessions
        // from it), unlike a page-level `cb-tab-*` attach which is consumed.
        let mut s = RelayState::new();
        let ev = json!({
            "method": "forwardCDPEvent",
            "params": {
                "sessionId": "cb-tab-9",
                "method": "Target.attachedToTarget",
                "params": {
                    "sessionId": "OOPIF-SID",
                    "targetInfo": {
                        "targetId": "FRAME-1", "type": "iframe",
                        "url": "https://accounts.google.com/gsi/", "attached": true
                    }
                }
            }
        });
        let out = s.handle_ext_message(&ev, "tok");
        // Forwarded to all clients (broadcast), carrying the child sessionId.
        match &out[..] {
            [RelayOut::ToClient { to, msg }] => {
                assert_eq!(*to, None);
                assert_eq!(msg["method"], "Target.attachedToTarget");
                assert_eq!(msg["params"]["sessionId"], "OOPIF-SID");
                assert_eq!(msg["params"]["targetInfo"]["type"], "iframe");
            }
            _ => panic!("OOPIF attach must be forwarded as a single ToClient event"),
        }
        // It is NOT a tab — never surfaces in getTargets.
        let route = s.route_client_command(1, &json!({ "id": 1, "method": "Target.getTargets" }));
        match route {
            ClientRoute::Local(v) => {
                assert!(v["result"]["targetInfos"].as_array().unwrap().is_empty());
            }
            _ => panic!("getTargets must be local"),
        }
        // Its detach is forwarded too, so the daemon can prune iframe_sessions.
        let det = json!({
            "method": "forwardCDPEvent",
            "params": {
                "sessionId": "cb-tab-9",
                "method": "Target.detachedFromTarget",
                "params": { "sessionId": "OOPIF-SID" }
            }
        });
        let out = s.handle_ext_message(&det, "tok");
        match &out[..] {
            [RelayOut::ToClient { to, msg }] => {
                assert_eq!(*to, None);
                assert_eq!(msg["method"], "Target.detachedFromTarget");
                assert_eq!(msg["params"]["sessionId"], "OOPIF-SID");
            }
            _ => panic!("OOPIF detach must be forwarded"),
        }
    }

    #[test]
    fn browser_get_version_is_answered_locally() {
        // Liveness probe must NOT be forwarded (the extension can't do
        // browser-level commands) — else the daemon reconnects on every command.
        let mut s = RelayState::new();
        let route = s.route_client_command(1, &json!({ "id": 7, "method": "Browser.getVersion" }));
        match route {
            ClientRoute::Local(v) => {
                assert_eq!(v["id"], 7);
                assert!(v["result"]["protocolVersion"].is_string());
            }
            _ => panic!("Browser.getVersion must be answered locally"),
        }
    }

    #[test]
    fn attach_to_target_returns_known_session() {
        let mut s = RelayState::new();
        s.seed_target("T1", "cb-tab-1");
        let route = s.route_client_command(
            7,
            &json!({ "id": 5, "method": "Target.attachToTarget", "params": { "targetId": "T1", "flatten": true } }),
        );
        assert_eq!(
            route,
            ClientRoute::Local(json!({ "id": 5, "result": { "sessionId": "cb-tab-1" } }))
        );
    }

    #[test]
    fn attach_to_unknown_target_errors_locally() {
        let mut s = RelayState::new();
        let route = s.route_client_command(
            1,
            &json!({ "id": 6, "method": "Target.attachToTarget", "params": { "targetId": "nope" } }),
        );
        match route {
            ClientRoute::Local(v) => assert!(v.get("error").is_some()),
            _ => panic!("should answer locally"),
        }
    }

    #[test]
    fn other_commands_forward_under_global_id() {
        let mut s = RelayState::new();
        let route = s.route_client_command(
            42,
            &json!({ "id": 9, "method": "Page.navigate", "params": { "url": "https://x" }, "sessionId": "cb-tab-1" }),
        );
        match route {
            ClientRoute::Forward(v) => {
                assert_eq!(v["method"], "forwardCDPCommand");
                // id is re-keyed to a relay-global id (not the client's 9).
                assert_eq!(v["id"], 1);
                assert_eq!(v["params"]["method"], "Page.navigate");
                assert_eq!(v["params"]["sessionId"], "cb-tab-1");
                assert_eq!(v["params"]["params"]["url"], "https://x");
            }
            _ => panic!("Page.navigate must forward"),
        }
    }

    #[test]
    fn reply_routes_back_to_the_issuing_client_with_original_id() {
        let mut s = RelayState::new();
        // Two clients each send a command that happens to share original id 1.
        let r1 = s.route_client_command(
            100,
            &json!({ "id": 1, "method": "Page.navigate", "params": {} }),
        );
        let r2 = s.route_client_command(
            200,
            &json!({ "id": 1, "method": "Page.reload", "params": {} }),
        );
        let g1 = match r1 {
            ClientRoute::Forward(v) => v["id"].as_i64().unwrap(),
            _ => panic!(),
        };
        let g2 = match r2 {
            ClientRoute::Forward(v) => v["id"].as_i64().unwrap(),
            _ => panic!(),
        };
        assert_ne!(g1, g2, "global ids must be distinct across clients");

        // Extension replies for g2 → must go to client 200 with original id 1.
        let out = s.handle_ext_message(&json!({ "id": g2, "result": { "ok": true } }), "tok");
        assert_eq!(
            out,
            vec![RelayOut::ToClient {
                to: Some(200),
                msg: json!({ "id": 1, "result": { "ok": true } })
            }]
        );
        // And g1 → client 100.
        let out = s.handle_ext_message(&json!({ "id": g1, "result": { "ok": false } }), "tok");
        assert_eq!(
            out,
            vec![RelayOut::ToClient {
                to: Some(100),
                msg: json!({ "id": 1, "result": { "ok": false } })
            }]
        );
    }

    #[test]
    fn forward_command_error_is_wrapped_and_routed() {
        let mut s = RelayState::new();
        let r = s.route_client_command(
            5,
            &json!({ "id": 3, "method": "Page.navigate", "params": {} }),
        );
        let gid = match r {
            ClientRoute::Forward(v) => v["id"].as_i64().unwrap(),
            _ => panic!(),
        };
        let out = s.handle_ext_message(&json!({ "id": gid, "error": "boom" }), "tok");
        match &out[0] {
            RelayOut::ToClient { to, msg } => {
                assert_eq!(*to, Some(5));
                assert_eq!(msg["id"], 3);
                assert_eq!(msg["error"]["message"], "boom");
            }
            _ => panic!("expected ToClient"),
        }
    }

    #[test]
    fn grouped_page_events_exclude_foreign_groups_but_keep_legacy_clients() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "a", "T1", "S1");
        create_in_group(&mut s, 2, "b", "T2", "S2");
        let event = json!({"method":"forwardCDPEvent","params":{
            "sessionId":"S1","method":"Page.loadEventFired","params":{}}});
        assert_eq!(
            s.handle_ext_message(&event, ""),
            vec![RelayOut::GroupEvent {
                group: "a".into(),
                msg: json!({"sessionId":"S1","method":"Page.loadEventFired","params":{}})
            }]
        );
        assert_eq!(s.excluded_clients_for_group("a"), HashSet::from([2]));
        // Client 9 never announced a group; it is not excluded.
        assert!(!s.excluded_clients_for_group("a").contains(&9));
    }

    #[test]
    fn iframe_events_inherit_parent_group_and_drop_mappings_on_detach() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "a", "T1", "S1");
        let attached = json!({"method":"forwardCDPEvent","params":{
            "sessionId":"S1","method":"Target.attachedToTarget","params":{
                "sessionId":"child","targetInfo":{"targetId":"I1","type":"iframe"}}}});
        assert!(
            matches!(&s.handle_ext_message(&attached, "")[0], RelayOut::GroupEvent {group,..} if group == "a")
        );
        let event = json!({"method":"forwardCDPEvent","params":{
            "sessionId":"child","method":"Runtime.consoleAPICalled","params":{}}});
        assert!(
            matches!(&s.handle_ext_message(&event, "")[0], RelayOut::GroupEvent {group,..} if group == "a")
        );
        s.handle_ext_message(
            &json!({"method":"forwardCDPEvent","params":{
            "sessionId":"S1","method":"Target.detachedFromTarget","params":{"sessionId":"S1"}}}),
            "",
        );
        assert!(s.oopif_parents.is_empty());
        assert!(s.oopif_sessions.is_empty());
        assert!(s.group_for_session(Some("child")).is_none());
    }

    // ab-connect copies a tab's event to each session that followed the tab
    // as the replacement of the tab Chrome discarded (`cb-tab-7` aliased to
    // the replacement's own `cb-tab-42`). The relay holds no record of the
    // old session once its tab is gone, so a copy must be routed by the
    // replacement's own session and never fanned out.
    fn alias_event(session: &str, tab_session: &str, method: &str, params: Value) -> Value {
        json!({"method":"forwardCDPAliasEvent","params":{
            "sessionId":session,"tabSessionId":tab_session,"method":method,"params":params}})
    }

    #[test]
    fn an_alias_copy_reaches_only_the_group_of_the_replacement() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "a", "T42", "cb-tab-42");
        create_in_group(&mut s, 2, "b", "T9", "cb-tab-9");
        let out = s.handle_ext_message(
            &alias_event(
                "cb-tab-7",
                "cb-tab-42",
                "Page.loadEventFired",
                json!({"timestamp":1.0}),
            ),
            "",
        );
        assert_eq!(
            out,
            vec![RelayOut::GroupEvent {
                group: "a".into(),
                msg: json!({"sessionId":"cb-tab-7","method":"Page.loadEventFired",
                    "params":{"timestamp":1.0}})
            }]
        );
        assert_eq!(s.excluded_clients_for_group("a"), HashSet::from([2]));
    }

    #[test]
    fn an_alias_copy_of_a_tab_whose_group_is_unknown_is_dropped() {
        let mut s = RelayState::new();
        s.seed_target("T42", "cb-tab-42");
        for tab_session in ["cb-tab-42", "cb-tab-99"] {
            let msg = alias_event(
                "cb-tab-7",
                tab_session,
                "Network.requestWillBeSent",
                json!({}),
            );
            assert_eq!(s.handle_ext_message(&msg, ""), vec![], "{tab_session}");
        }
        let incomplete = json!({"method":"forwardCDPAliasEvent","params":{
            "sessionId":"cb-tab-7","method":"Page.loadEventFired","params":{}}});
        assert_eq!(s.handle_ext_message(&incomplete, ""), vec![]);
    }

    #[test]
    fn an_alias_copy_changes_no_relay_record() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "a", "T42", "cb-tab-42");
        let frame = json!({"sessionId":"child","targetInfo":{"targetId":"I1","type":"iframe"}});
        s.handle_ext_message(
            &json!({"method":"forwardCDPEvent","params":{
                "sessionId":"cb-tab-42","method":"Target.attachedToTarget","params":frame}}),
            "",
        );
        let out = s.handle_ext_message(
            &alias_event(
                "cb-tab-7",
                "cb-tab-42",
                "Target.attachedToTarget",
                frame.clone(),
            ),
            "",
        );
        assert!(
            matches!(&out[..], [RelayOut::GroupEvent { group, msg }]
                if group == "a" && msg["sessionId"] == "cb-tab-7"),
            "{out:?}"
        );
        assert_eq!(
            s.oopif_parents.get("child").map(String::as_str),
            Some("cb-tab-42")
        );
        let worker = json!({"sessionId":"w1","targetInfo":{"targetId":"W1","type":"worker"}});
        let out = s.handle_ext_message(
            &alias_event("cb-tab-7", "cb-tab-42", "Target.attachedToTarget", worker),
            "",
        );
        assert_eq!(
            out,
            vec![],
            "a tab-level child target is relay state, never forwarded"
        );
        assert!(!s.targets.contains_key("W1"));
        let navigated = json!({"frame":{"id":"F","url":"https://fixture.invalid/next"}});
        s.handle_ext_message(
            &alias_event("cb-tab-7", "cb-tab-42", "Page.frameNavigated", navigated),
            "",
        );
        assert_eq!(s.targets["T42"].target_info["url"], "about:blank");
        assert!(s.group_for_session(Some("cb-tab-7")).is_none());
    }

    #[test]
    fn regular_event_broadcasts_with_session() {
        let mut s = RelayState::new();
        let ev = json!({
            "method": "forwardCDPEvent",
            "params": { "sessionId": "cb-tab-1", "method": "Page.loadEventFired", "params": { "timestamp": 1.0 } }
        });
        let out = s.handle_ext_message(&ev, "tok");
        assert_eq!(
            out,
            vec![RelayOut::ToClient {
                to: None,
                msg: json!({
                    "method": "Page.loadEventFired",
                    "params": { "timestamp": 1.0 },
                    "sessionId": "cb-tab-1"
                })
            }]
        );
    }

    #[test]
    fn drop_client_clears_its_pending() {
        let mut s = RelayState::new();
        let r = s.route_client_command(
            9,
            &json!({ "id": 1, "method": "Page.navigate", "params": {} }),
        );
        let gid = match r {
            ClientRoute::Forward(v) => v["id"].as_i64().unwrap(),
            _ => panic!(),
        };
        s.drop_client(9);
        // Reply now has no mapping → broadcast fallback (to: None), echoed id.
        let out = s.handle_ext_message(&json!({ "id": gid, "result": {} }), "tok");
        match &out[0] {
            RelayOut::ToClient { to, .. } => assert_eq!(*to, None),
            _ => panic!(),
        }

        let duplicate = s.route_client_command(
            9,
            &json!({ "id": 2, "method": "ABExt.duplicateTab", "params": {
                "sourceTargetId": "source", "agentGroup": "agent-a"
            } }),
        );
        let duplicate_gid = match duplicate {
            ClientRoute::Forward(v) => v["id"].as_i64().unwrap(),
            _ => panic!(),
        };
        assert!(s.pending_target_group.contains_key(&duplicate_gid));
        s.drop_client(9);
        assert!(!s.pending_target_group.contains_key(&duplicate_gid));
    }

    #[test]
    fn connect_handshake_validates_token() {
        let mut s = RelayState::new();
        let req = json!({ "type": "req", "id": "c1", "method": "connect", "params": { "auth": { "token": "good" } } });
        let ok = s.handle_ext_message(&req, "good");
        assert_eq!(
            ok,
            vec![RelayOut::ToExt(
                json!({ "type": "res", "id": "c1", "ok": true })
            )]
        );

        let bad = s.handle_ext_message(&req, "different");
        match &bad[0] {
            RelayOut::ToExt(v) => {
                assert_eq!(v["ok"], false);
                assert!(v.get("error").is_some());
            }
            _ => panic!("expected ToExt"),
        }
    }

    #[test]
    fn capabilities_are_empty_until_the_extension_announces_them() {
        let mut s = RelayState::new();
        let empty =
            s.route_client_command(1, &json!({ "id": 1, "method": "ABRelay.getCapabilities" }));
        assert_eq!(
            empty,
            ClientRoute::Local(json!({
                "id": 1,
                "result": { "capabilities": [] }
            }))
        );

        s.set_extension_capabilities(["nativeTabDuplicate"]);
        let announced =
            s.route_client_command(1, &json!({ "id": 2, "method": "ABRelay.getCapabilities" }));
        assert_eq!(
            announced,
            ClientRoute::Local(json!({
                "id": 2,
                "result": { "capabilities": ["nativeTabDuplicate"] }
            }))
        );
    }

    // === Group-scoped isolation (issue #40) ===

    /// Drive the real create path: announce group, createTarget(agentGroup), feed
    /// the ext reply (tags target→group) + the attachedToTarget event (creates the
    /// entry). Returns nothing; mutates `s`.
    fn create_in_group(s: &mut RelayState, client: ClientId, group: &str, tid: &str, sid: &str) {
        s.route_client_command(
            client,
            &json!({ "id": 1, "method": "ABRelay.setGroup", "params": { "group": group } }),
        );
        let route = s.route_client_command(
            client,
            &json!({ "id": 2, "method": "Target.createTarget",
                     "params": { "url": "about:blank", "agentGroup": group } }),
        );
        let gid = match route {
            ClientRoute::Forward(env) => env["id"].as_i64().unwrap(),
            _ => panic!("createTarget must forward"),
        };
        s.handle_ext_message(&json!({ "id": gid, "result": { "targetId": tid } }), "");
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "method": "Target.attachedToTarget",
                "params": { "sessionId": sid, "targetInfo": {
                    "targetId": tid, "type": "page", "url": "about:blank", "attached": true } } } }),
            "",
        );
    }

    #[test]
    fn commands_carry_the_session_their_daemon_announced() {
        let mut s = RelayState::new();
        s.route_client_command(
            1,
            &json!({ "id": 1, "method": "ABRelay.setGroup", "params": { "group": "Orders", "session": "panel-c1" } }),
        );
        s.route_client_command(
            2,
            &json!({ "id": 1, "method": "ABRelay.setGroup", "params": { "group": "agent-b" } }),
        );
        let forwarded = |s: &mut RelayState, client| {
            match s.route_client_command(
            client,
            &json!({ "id": 9, "method": "Runtime.evaluate", "sessionId": "cb-tab-7", "params": {} }),
        ) {
            ClientRoute::Forward(env) => env,
            _ => panic!("must forward"),
        }
        };
        assert_eq!(forwarded(&mut s, 1)["params"]["agentSession"], "panel-c1");
        // A daemon that names no session (an older build) is forwarded without one.
        assert!(forwarded(&mut s, 2)["params"].get("agentSession").is_none());
        assert!(forwarded(&mut s, 3)["params"].get("agentSession").is_none());
        s.drop_client(1);
        assert!(forwarded(&mut s, 1)["params"].get("agentSession").is_none());
    }

    #[test]
    fn duplicate_reply_attributes_target_to_requesting_group() {
        let mut s = RelayState::new();
        s.route_client_command(
            1,
            &json!({ "id": 1, "method": "ABRelay.setGroup", "params": { "group": "agent-a" } }),
        );
        let route = s.route_client_command(
            1,
            &json!({ "id": 2, "method": "ABExt.duplicateTab", "params": {
                "sourceTargetId": "source", "agentGroup": "agent-a"
            } }),
        );
        let gid = match route {
            ClientRoute::Forward(env) => env["id"].as_i64().unwrap(),
            _ => panic!("duplicateTab must forward to the extension"),
        };

        // attachTab announces the target before the extension sends the command
        // response. The response must still make the target visible to agent-a.
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "method": "Target.attachedToTarget",
                "params": { "sessionId": "sd", "targetInfo": {
                    "targetId": "duplicate", "type": "page", "url": "https://example.com",
                    "attached": true
                } }
            } }),
            "",
        );
        assert!(get_target_ids(&mut s, 1).is_empty());

        s.handle_ext_message(
            &json!({ "id": gid, "result": {
                "sourceTargetId": "source", "targetId": "duplicate"
            } }),
            "",
        );
        assert_eq!(get_target_ids(&mut s, 1), vec!["duplicate"]);
    }

    fn get_target_ids(s: &mut RelayState, client: ClientId) -> Vec<String> {
        match s.route_client_command(client, &json!({ "id": 9, "method": "Target.getTargets" })) {
            ClientRoute::Local(v) => v["result"]["targetInfos"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["targetId"].as_str().unwrap().to_string())
                .collect(),
            _ => panic!("getTargets must be local"),
        }
    }

    #[test]
    fn get_targets_is_scoped_to_each_clients_group() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "agent-a", "ta", "sa");
        create_in_group(&mut s, 2, "agent-b", "tb", "sb");
        // Each client sees ONLY its own group's tab — never the other agent's.
        assert_eq!(get_target_ids(&mut s, 1), vec!["ta"]);
        assert_eq!(get_target_ids(&mut s, 2), vec!["tb"]);
    }

    /// The extension files each tab it announces under its Chrome group's title.
    /// After `session name` relabels the group, a tab announced from then on
    /// (the replacement Chrome gives a discarded tab) must stay in the scope of
    /// every client of that group, and the tabs filed before stay there too.
    /// Cases: a relabelled group whose session has one tab, one whose session
    /// has two, and a group the extension did not relabel (`renamed: 0`).
    #[test]
    fn a_relabelled_group_keeps_its_clients_and_tabs_together() {
        for (renamed, own) in [(1, vec!["ta"]), (1, vec!["ta", "tz"]), (0, vec!["ta"])] {
            let mut s = RelayState::new();
            for (n, tid) in own.iter().enumerate() {
                create_in_group(&mut s, 1, "✦ s1", tid, &format!("cb-tab-1{n}"));
            }
            // Another session of the same project group shares the title.
            create_in_group(&mut s, 2, "✦ s1", "tb", "cb-tab-2");
            create_in_group(&mut s, 3, "✦ other", "tc", "cb-tab-3");
            let route = s.route_client_command(
                1,
                &json!({ "id": 5, "method": "ABExt.renameGroup",
                         "params": { "from": "✦ s1", "to": "✦ named" } }),
            );
            let gid = match route {
                ClientRoute::Forward(env) => env["id"].as_i64().unwrap(),
                _ => panic!("renameGroup must forward to the extension"),
            };
            s.handle_ext_message(&json!({ "id": gid, "result": { "renamed": renamed } }), "");
            // A replacement announced under the title Chrome shows now.
            let title = if renamed > 0 { "✦ named" } else { "✦ s1" };
            s.handle_ext_message(
                &json!({ "method": "forwardCDPEvent", "params": {
                    "method": "Target.attachedToTarget",
                    "params": { "sessionId": "cb-tab-4", "targetInfo": {
                        "targetId": "td", "type": "page", "url": "https://example.test/",
                        "attached": true, "abGroup": title } } } }),
                "",
            );
            let mut want = own.clone();
            want.extend(["tb", "td"]);
            want.sort();
            for client in [1, 2] {
                let mut seen = get_target_ids(&mut s, client);
                seen.sort();
                assert_eq!(
                    seen, want,
                    "client {client}, renamed {renamed}, own {own:?}"
                );
            }
            assert_eq!(get_target_ids(&mut s, 3), vec!["tc"]);
        }
    }

    #[test]
    fn legacy_client_without_group_sees_all_targets() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "agent-a", "ta", "sa");
        create_in_group(&mut s, 2, "agent-b", "tb", "sb");
        // Client 3 never announced a group → full, unscoped list (back-compat).
        let mut all = get_target_ids(&mut s, 3);
        all.sort();
        assert_eq!(all, vec!["ta", "tb"]);
    }

    #[test]
    fn popup_inherits_opener_group_and_is_visible_to_that_client_only() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "agent-a", "ta", "sa");
        create_in_group(&mut s, 2, "agent-b", "tb", "sb");
        // A pop-up that agent-a's tab opened: extension reports openerTargetId=ta.
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "method": "Target.attachedToTarget",
                "params": { "sessionId": "sp", "targetInfo": {
                    "targetId": "tp", "type": "page", "url": "https://oauth.example/",
                    "attached": true, "openerTargetId": "ta" } } } }),
            "",
        );
        // Only agent-a sees the pop-up; agent-b never does.
        let mut a = get_target_ids(&mut s, 1);
        a.sort();
        assert_eq!(a, vec!["ta", "tp"]);
        assert_eq!(get_target_ids(&mut s, 2), vec!["tb"]);
    }

    #[test]
    fn explicit_attach_tags_target_into_adopter_group() {
        let mut s = RelayState::new();
        // A pre-existing, ungrouped tab the extension reported (e.g. user's tab).
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "method": "Target.attachedToTarget",
                "params": { "sessionId": "su", "targetInfo": {
                    "targetId": "tu", "type": "page", "url": "https://user.example/", "attached": true } } } }),
            "",
        );
        // Client 1 (group agent-a) explicitly adopts it by targetId (#21).
        s.route_client_command(
            1,
            &json!({ "id": 1, "method": "ABRelay.setGroup", "params": { "group": "agent-a" } }),
        );
        s.route_client_command(
            1,
            &json!({ "id": 2, "method": "Target.attachToTarget", "params": { "targetId": "tu" } }),
        );
        // Now it's in agent-a's scope and survives the scoped getTargets.
        assert_eq!(get_target_ids(&mut s, 1), vec!["tu"]);
        // A different agent still doesn't see it.
        s.route_client_command(
            2,
            &json!({ "id": 1, "method": "ABRelay.setGroup", "params": { "group": "agent-b" } }),
        );
        assert!(get_target_ids(&mut s, 2).is_empty());
    }

    #[test]
    fn get_all_targets_is_unscoped() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "agent-a", "ta", "sa");
        create_in_group(&mut s, 2, "agent-b", "tb", "sb");
        // Client 1's scoped getTargets sees only its own group...
        assert_eq!(get_target_ids(&mut s, 1), vec!["ta"]);
        // ...but ABRelay.getAllTargets returns EVERY target regardless of group
        // (for explicit cross-group adoption).
        let all = match s
            .route_client_command(1, &json!({ "id": 1, "method": "ABRelay.getAllTargets" }))
        {
            ClientRoute::Local(v) => {
                let mut ids: Vec<String> = v["result"]["targetInfos"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t["targetId"].as_str().unwrap().to_string())
                    .collect();
                ids.sort();
                ids
            }
            _ => panic!("getAllTargets must be local"),
        };
        assert_eq!(all, vec!["ta", "tb"]);
    }

    #[test]
    fn detach_clears_target_group() {
        let mut s = RelayState::new();
        create_in_group(&mut s, 1, "agent-a", "ta", "sa");
        assert_eq!(get_target_ids(&mut s, 1), vec!["ta"]);
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "method": "Target.detachedFromTarget", "params": { "sessionId": "sa" } } }),
            "",
        );
        assert!(get_target_ids(&mut s, 1).is_empty());
        assert!(!s.target_group.contains_key("ta"));
    }

    fn all_target_urls(s: &mut RelayState) -> Vec<(String, String)> {
        match s.route_client_command(9, &json!({ "id": 1, "method": "ABRelay.getAllTargets" })) {
            ClientRoute::Local(v) => {
                let mut rows: Vec<(String, String)> = v["result"]["targetInfos"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| {
                        (
                            t["targetId"].as_str().unwrap().to_string(),
                            t["url"].as_str().unwrap_or("").to_string(),
                        )
                    })
                    .collect();
                rows.sort();
                rows
            }
            _ => panic!("getAllTargets must be local"),
        }
    }

    /// A tab that navigates away must stop matching its old url, or URL-based
    /// adoption takes an unrelated tab (#357).
    #[test]
    fn top_level_navigation_updates_the_cached_target_url() {
        let mut s = RelayState::new();
        s.handle_ext_message(&attached_event("ta", "sa"), "");
        s.handle_ext_message(&attached_event("tb", "sb"), "");

        // A child frame navigating changes nothing.
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "sessionId": "sa", "method": "Page.frameNavigated",
                "params": { "frame": { "id": "f2", "parentId": "f1", "url": "https://captcha.example/" } }
            }}),
            "",
        );
        assert_eq!(
            all_target_urls(&mut s),
            vec![
                ("ta".into(), "https://x".into()),
                ("tb".into(), "https://x".into())
            ]
        );

        let out = s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "sessionId": "sa", "method": "Page.frameNavigated",
                "params": { "frame": { "id": "f1", "url": "https://www.xiaohongshu.com/" } }
            }}),
            "",
        );
        // Still forwarded to clients.
        assert_eq!(out.len(), 1);
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "sessionId": "sb", "method": "Target.targetInfoChanged",
                "params": { "targetInfo": { "targetId": "tb", "url": "https://b.example/home", "title": "B" } }
            }}),
            "",
        );
        assert_eq!(
            all_target_urls(&mut s),
            vec![
                ("ta".into(), "https://www.xiaohongshu.com/".into()),
                ("tb".into(), "https://b.example/home".into()),
            ]
        );
    }

    fn detached_event(session_id: &str) -> Value {
        json!({ "method": "forwardCDPEvent", "params": {
            "sessionId": session_id, "method": "Target.detachedFromTarget",
            "params": { "sessionId": session_id }
        }})
    }

    fn page_ids(s: &mut RelayState) -> Vec<String> {
        let mut ids: Vec<String> = all_target_urls(s).into_iter().map(|(id, _)| id).collect();
        ids.sort();
        ids
    }

    /// #519: an announce that lands after its tab's detach (the extension
    /// read the closed tab, then posted) used to leave a url-less "attached"
    /// page no event removed, and attaching to it succeeded. The extension's
    /// list of what it holds (0.5.34) drops it; a live tab stays.
    #[test]
    fn relay_targets_list_drops_a_record_announced_after_its_detach() {
        let mut s = RelayState::new();
        s.handle_ext_message(&attached_event("LIVE", "cb-tab-1"), "");
        s.handle_ext_message(&detached_event("cb-tab-2"), "");
        let mut late = attached_event("DEAD", "cb-tab-2");
        late["params"]["params"]["targetInfo"]["url"] = json!("");
        late["params"]["params"]["targetInfo"]["title"] = json!("");
        s.handle_ext_message(&late, "");
        assert_eq!(
            page_ids(&mut s),
            vec!["DEAD", "LIVE"],
            "the phantom the issue saw"
        );

        let out = s.handle_ext_message(
            &json!({ "method": "relayTargets",
                     "targets": [{ "targetId": "LIVE", "sessionId": "cb-tab-1" }] }),
            "",
        );
        assert!(out.is_empty(), "consumed, never sent to a client");
        assert_eq!(page_ids(&mut s), vec!["LIVE"]);
        match s.route_client_command(
            1,
            &json!({ "id": 3, "method": "Target.attachToTarget", "params": { "targetId": "DEAD" } }),
        ) {
            ClientRoute::Local(v) => assert!(v.get("error").is_some(), "{v}"),
            other => panic!("attach must be answered locally: {other:?}"),
        }
    }

    /// A malformed list proves nothing and changes nothing; an empty one means
    /// the extension holds no tab at all.
    #[test]
    fn relay_targets_list_malformed_is_ignored_empty_clears() {
        let mut s = RelayState::new();
        s.handle_ext_message(&attached_event("T1", "cb-tab-1"), "");
        s.handle_ext_message(&json!({ "method": "relayTargets" }), "");
        s.handle_ext_message(&json!({ "method": "relayTargets", "targets": "x" }), "");
        assert_eq!(page_ids(&mut s), vec!["T1"]);
        // Same target id under another session is not the record the extension holds.
        s.handle_ext_message(
            &json!({ "method": "relayTargets",
                     "targets": [{ "targetId": "T1", "sessionId": "cb-tab-9" }] }),
            "",
        );
        assert!(page_ids(&mut s).is_empty());
    }

    /// A worker a tab auto-attached is recorded under the tab's session and
    /// goes with it: Chrome sends no detach for it when the tab closes.
    #[test]
    fn a_tabs_child_targets_go_when_the_tab_detaches() {
        let mut s = RelayState::new();
        s.handle_ext_message(&attached_event("PAGE", "cb-tab-5"), "");
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "sessionId": "cb-tab-5", "method": "Target.attachedToTarget",
                "params": { "sessionId": "W-SID", "targetInfo": {
                    "targetId": "WORKER", "type": "worker", "url": "https://x/w.js", "title": "" } }
            }}),
            "",
        );
        assert_eq!(page_ids(&mut s), vec!["PAGE", "WORKER"]);
        s.handle_ext_message(&detached_event("cb-tab-5"), "");
        assert!(page_ids(&mut s).is_empty(), "the worker outlived its tab");

        // The same through the extension's list: a child of a dropped tab goes.
        s.handle_ext_message(&attached_event("P2", "cb-tab-6"), "");
        s.handle_ext_message(
            &json!({ "method": "forwardCDPEvent", "params": {
                "sessionId": "cb-tab-6", "method": "Target.attachedToTarget",
                "params": { "sessionId": "W2", "targetInfo": {
                    "targetId": "W2T", "type": "worker", "url": "", "title": "" } }
            }}),
            "",
        );
        s.handle_ext_message(&attached_event("P3", "cb-tab-7"), "");
        s.handle_ext_message(
            &json!({ "method": "relayTargets",
                     "targets": [{ "targetId": "P3", "sessionId": "cb-tab-7" }] }),
            "",
        );
        assert_eq!(page_ids(&mut s), vec!["P3"]);
    }

    /// One tab has one page target: re-announcing it under a new target id
    /// replaces the old record instead of leaving it behind.
    #[test]
    fn a_tab_reannounced_under_a_new_target_id_keeps_one_record() {
        let mut s = RelayState::new();
        s.handle_ext_message(&attached_event("OLD", "cb-tab-8"), "");
        s.handle_ext_message(&attached_event("NEW", "cb-tab-8"), "");
        assert_eq!(page_ids(&mut s), vec!["NEW"]);
    }
}
