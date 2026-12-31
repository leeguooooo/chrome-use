use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{broadcast, oneshot, Mutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use super::types::{CdpCommand, CdpEvent, CdpMessage};

#[cfg(all(
    windows,
    target_arch = "x86_64",
    feature = "windows-tcp-owner-prototype"
))]
#[path = "focus_transport.rs"]
mod focus_transport;

/// How a command's error names a connection that dropped under it. A caller
/// that only reads may read again (`only_reads` in actions.rs).
pub(crate) const REPLY_LOST: &str = "CDP response channel closed";
pub(crate) const SEND_FAILED: &str = "Failed to send CDP command";

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<CdpMessage>>>>;

/// A request's entry in the pending map, removed again if the request's
/// future is dropped before its answer arrives: a caller's own timeout, or a
/// `select!` that finished on another branch, would otherwise leave the
/// sender in the map until a reply that may never come (a hidden page that
/// cannot draw never answers `Page.captureScreenshot`).
struct PendingRegistration {
    pending: PendingMap,
    id: u64,
    armed: bool,
}

impl PendingRegistration {
    /// The reader has taken the entry out with its answer.
    fn answered(mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRegistration {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let id = self.id;
        if let Ok(mut pending) = self.pending.try_lock() {
            pending.remove(&id);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let pending = self.pending.clone();
            runtime.spawn(async move {
                pending.lock().await.remove(&id);
            });
        }
    }
}

type WsSink = Arc<
    Mutex<
        futures_util::stream::SplitSink<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            Message,
        >,
    >,
>;

/// Interval between WebSocket ping frames sent to keep the connection alive
/// through intermediate proxies (reverse proxies, load balancers, service meshes).
const WS_KEEPALIVE_INTERVAL_SECS: u64 = 30;

fn normalize_websocket_root_path(url: &str) -> String {
    let Some(scheme_end) = url.find("://").map(|index| index + 3) else {
        return url.to_string();
    };
    let authority = &url[scheme_end..];
    let Some(query_offset) = authority.find('?') else {
        return url.to_string();
    };
    if authority[..query_offset].contains('/') {
        return url.to_string();
    }
    let query_index = scheme_end + query_offset;
    format!("{}/{}", &url[..query_index], &url[query_index..])
}

/// The command id of a message that failed typed parsing, when it is a
/// reply to one of our commands (a positive integer `id`).
fn malformed_reply_id(raw: &str) -> Option<u64> {
    serde_json::from_str::<Value>(raw).ok()?.get("id")?.as_u64()
}

/// The error a command receives when its reply could not be parsed.
fn malformed_reply(id: u64, error: &serde_json::Error) -> CdpMessage {
    CdpMessage {
        id: Some(id),
        result: None,
        error: Some(super::types::CdpError {
            code: None,
            message: format!("malformed CDP reply: {error}"),
            data: None,
        }),
        method: None,
        params: None,
        session_id: None,
    }
}

fn command_error(method: &str, error: super::types::CdpError) -> String {
    // CdpError's Display keeps only the message. A legacy relay can send a
    // bare "Method not found" with the only reliable evidence in the code.
    // Keep that distinction for the handoff without changing other callers.
    if error.code == Some(-32601) && matches!(method, "ABExt.ungroupTab" | "ABExt.releaseOwnedTab")
    {
        return format!("CDP error ({method}): Method not found: {method}");
    }
    crate::system_load::annotate_timeout(format!("CDP error ({method}): {error}"))
}

/// Raw incoming CDP message (text) broadcast to all subscribers.
/// Used by the inspect proxy to forward responses and events to DevTools.
#[derive(Debug, Clone)]
pub struct RawCdpMessage {
    pub text: String,
    pub session_id: Option<String>,
}

#[derive(Default)]
struct ActiveDownloads {
    begins: std::collections::VecDeque<CdpEvent>,
    // Child session -> (parent session, OOPIF frame). Never infer ownership
    // from the set of all attached targets across tabs.
    children: HashMap<String, (String, String)>,
}

impl ActiveDownloads {
    fn observe(&mut self, event: &CdpEvent) {
        let p = &event.params;
        match event.method.as_str() {
            "Target.attachedToTarget" if p["targetInfo"]["type"] == "iframe" => {
                if let (Some(parent), Some(child), Some(frame)) = (
                    &event.session_id,
                    p["sessionId"].as_str(),
                    p["targetInfo"]["targetId"].as_str(),
                ) {
                    self.children
                        .insert(child.into(), (parent.clone(), frame.into()));
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(child) = p["sessionId"].as_str() {
                    self.children.remove(child);
                }
            }
            "Browser.downloadWillBegin" | "Page.downloadWillBegin" => {
                if p["guid"].as_str().is_some_and(|s| !s.is_empty()) {
                    self.begins
                        .retain(|e| e.params["guid"] != p["guid"] || e.method != event.method);
                    if self.begins.len() >= 128 {
                        self.begins.pop_front();
                    }
                    self.begins.push_back(event.clone());
                }
            }
            "Browser.downloadProgress" | "Page.downloadProgress"
                if matches!(p["state"].as_str(), Some("completed" | "canceled")) =>
            {
                self.begins.retain(|e| e.params["guid"] != p["guid"]);
            }
            _ => {}
        }
    }

    fn children_of(&self, root: &str) -> Vec<String> {
        self.children
            .values()
            .filter_map(|(parent, frame)| {
                let mut current = parent;
                for _ in 0..=self.children.len() {
                    if current == root {
                        return Some(frame.clone());
                    }
                    current = &self.children.get(current)?.0;
                }
                None
            })
            .collect()
    }
}

pub struct CdpClient {
    downloads: Arc<std::sync::Mutex<ActiveDownloads>>,
    #[cfg(all(
        windows,
        target_arch = "x86_64",
        feature = "windows-tcp-owner-prototype"
    ))]
    #[allow(dead_code)] // Prototype awaits the separately verified root control adapter.
    focus_transport: Option<focus_transport::FocusTransport>,
    ws_tx: WsSink,
    next_id: Arc<AtomicU64>,
    pending: PendingMap,
    /// The optional action-position marker (#849–#851); off unless enabled.
    marker: crate::native::position_marker::Marker,
    pub(crate) quiet_worlds: Arc<crate::native::quiet_dom::WorldCache>,
    /// Sessions this connection sent `Fetch.enable` for.
    fetch_sessions: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Set while a vault login's password may be on a page: recordings and
    /// the live view skip their frames.
    frames_held: std::sync::atomic::AtomicBool,
    // Only the reader owns strong senders: a dead transport must close event
    // subscriptions even while a BrowserManager or inspector holds this client.
    event_tx: broadcast::WeakSender<CdpEvent>,
    raw_tx: broadcast::WeakSender<RawCdpMessage>,
    _reader_handle: tokio::task::JoinHandle<()>,
    _keepalive_handle: tokio::task::JoinHandle<()>,
}

// Dropping a JoinHandle detaches the task. In a long-lived native host a
// passive inventory would otherwise keep both socket halves alive indefinitely.
impl Drop for CdpClient {
    fn drop(&mut self) {
        self._reader_handle.abort();
        self._keepalive_handle.abort();
    }
}

/// Flat budget for an ordinary CDP round trip.
pub(crate) const CDP_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Extra budget per byte of a size-proportional payload. `Input.insertText`
/// makes the renderer process the text character by character, so its cost
/// scales with size, not with round-trip health: 34 KB into a rich editor
/// measured ~0.45s/KB. A flat budget for a payload-sized command is a size
/// limit in disguise — it made the one-call `keyboard inserttext --file` path
/// fail at exactly the sizes it exists for. 4ms/byte is generous headroom over
/// the measured worst case; the ceiling keeps a pathological payload from
/// pinning a session.
const CDP_PAYLOAD_MICROS_PER_BYTE: u64 = 4_000;
/// Ceiling for a payload-scaled CDP command. Must stay above the extension's
/// own ceiling (`PAYLOAD_MAX_TIMEOUT_MS`, 300s) so the relay's more specific
/// error reaches the caller instead of the daemon cutting it off first. Raised
/// with the extension's in #315.
const CDP_PAYLOAD_MAX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(360);

/// `ABExt.sitePolicy` budget (see [`command_timeout`]).
const SITE_POLICY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// Extra headroom for `ABExt.downloadUrl` so the extension's own `timeoutMs`
/// expires before the daemon cuts off the CDP request.
const DOWNLOAD_URL_CDP_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// Budget for one CDP command. Pure so the scaling rule is testable without a
/// browser. Anything without a size-proportional payload keeps the flat budget,
/// so an ordinary hung command still fails as fast as it used to.
pub(crate) fn command_timeout(method: &str, params: Option<&Value>) -> std::time::Duration {
    // A read of the extension's own settings: it answers in milliseconds or
    // not at all, and every gated action waits for it.
    if method == "ABExt.sitePolicy" {
        return SITE_POLICY_TIMEOUT;
    }
    if method == "ABExt.downloadUrl" {
        let requested = params
            .and_then(|p| p.get("timeoutMs"))
            .and_then(|v| v.as_u64())
            .filter(|&ms| ms > 0)
            .map(std::time::Duration::from_millis)
            .unwrap_or(CDP_COMMAND_TIMEOUT);
        return requested
            .saturating_add(DOWNLOAD_URL_CDP_GRACE)
            .max(CDP_COMMAND_TIMEOUT);
    }
    if method != "Input.insertText" {
        return CDP_COMMAND_TIMEOUT;
    }
    let len = params
        .and_then(|p| p.get("text"))
        .and_then(|t| t.as_str())
        .map(|t| t.len() as u64)
        .unwrap_or(0);
    if len == 0 {
        return CDP_COMMAND_TIMEOUT;
    }
    // The daemon must outlast the extension's own (also payload-scaled) budget,
    // or the daemon cuts the command off first and the relay's more specific
    // error never reaches the caller.
    let scaled = CDP_COMMAND_TIMEOUT
        + std::time::Duration::from_micros(len.saturating_mul(CDP_PAYLOAD_MICROS_PER_BYTE));
    scaled.min(CDP_PAYLOAD_MAX_TIMEOUT)
}

/// The position marker's way onto this connection's socket: plain commands
/// with their own ids from the client's counter, no timing or isolation.
struct RawLink {
    ws_tx: WsSink,
    pending: PendingMap,
    next_id: Arc<AtomicU64>,
}

impl crate::native::position_marker::Link for RawLink {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        session: &'a str,
        timeout: std::time::Duration,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Value, crate::native::position_marker::LinkError>,
                > + Send
                + 'a,
        >,
    > {
        use crate::native::position_marker::LinkError;
        Box::pin(async move {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let cmd = CdpCommand {
                id,
                method: method.to_string(),
                params: Some(params),
                session_id: Some(session.to_string()).filter(|s| !s.is_empty()),
            };
            let json = serde_json::to_string(&cmd).map_err(|_| LinkError::Closed)?;
            let (tx, rx) = oneshot::channel();
            self.pending.lock().await.insert(id, tx);
            let sent = self.ws_tx.lock().await.send(Message::Text(json)).await;
            if sent.is_err() {
                self.pending.lock().await.remove(&id);
                return Err(LinkError::Closed);
            }
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(resp)) => match resp.error {
                    Some(e) => Err(LinkError::Protocol {
                        code: e.code,
                        message: e.message,
                    }),
                    None => Ok(resp.result.unwrap_or(Value::Null)),
                },
                Ok(Err(_)) => Err(LinkError::Closed),
                Err(_) => {
                    self.pending.lock().await.remove(&id);
                    Err(LinkError::Timeout)
                }
            }
        })
    }
}

impl CdpClient {
    pub fn child_frame_ids(&self, root: &str) -> Vec<String> {
        self.downloads.lock().unwrap().children_of(root)
    }

    pub fn subscribe_downloads(&self) -> (broadcast::Receiver<CdpEvent>, Vec<CdpEvent>) {
        // Snapshot and subscribe under the same lock as the CDP reader.
        let active = self.downloads.lock().unwrap();
        (self.subscribe(), active.begins.iter().cloned().collect())
    }

    pub async fn connect(url: &str) -> Result<Self, String> {
        Self::connect_with_headers(url, None).await
    }

    pub async fn connect_with_headers(
        url: &str,
        headers: Option<Vec<(String, String)>>,
    ) -> Result<Self, String> {
        let normalized_url = normalize_websocket_root_path(url);
        let mut request = normalized_url
            .as_str()
            .into_client_request()
            .map_err(|e| format!("Invalid WebSocket URL: {}", e))?;

        if let Some(hdrs) = headers {
            let req_headers = request.headers_mut();
            for (key, value) in hdrs {
                if let (Ok(name), Ok(val)) = (
                    key.parse::<tokio_tungstenite::tungstenite::http::header::HeaderName>(),
                    value.parse::<tokio_tungstenite::tungstenite::http::header::HeaderValue>(),
                ) {
                    req_headers.insert(name, val);
                }
            }
        }

        let ws_config = WebSocketConfig {
            max_message_size: None,
            max_frame_size: None,
            ..Default::default()
        };

        let (ws_stream, _) =
            tokio_tungstenite::connect_async_with_config(request, Some(ws_config), false)
                .await
                .map_err(|e| format!("CDP WebSocket connect failed: {}", e))?;

        enable_tcp_keepalive(ws_stream.get_ref());

        #[cfg(all(
            windows,
            target_arch = "x86_64",
            feature = "windows-tcp-owner-prototype"
        ))]
        let focus_transport = focus_transport::FocusTransport::capture(ws_stream.get_ref());

        let (ws_tx, mut ws_rx) = ws_stream.split();
        let ws_tx = Arc::new(Mutex::new(ws_tx));

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, _) = broadcast::channel(4096);
        let (raw_tx, _) = broadcast::channel(4096);

        let quiet_worlds = Arc::new(crate::native::quiet_dom::WorldCache::default());
        let reader_worlds = quiet_worlds.clone();
        let pending_clone = pending.clone();
        let event_tx_clone = event_tx.clone();
        let downloads = Arc::new(std::sync::Mutex::new(ActiveDownloads::default()));
        let reader_downloads = Arc::clone(&downloads);
        let raw_tx_clone = raw_tx.clone();

        // Notify used to stop the keepalive task when the reader loop exits.
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);

        #[cfg(all(
            windows,
            target_arch = "x86_64",
            feature = "windows-tcp-owner-prototype"
        ))]
        let focus_reader_lifetime = focus_transport
            .as_ref()
            .map(|transport| transport.reader_lifetime());

        let reader_handle = tokio::spawn(async move {
            while let Some(msg) = ws_rx.next().await {
                // Accept both Text and Binary frames — remote CDP proxies
                // (e.g. Browserless) may send responses as Binary frames.
                let msg = match msg {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Binary(data)) => match String::from_utf8(data) {
                        Ok(text) => text,
                        Err(_) => continue,
                    },
                    Ok(Message::Close(frame)) => {
                        if std::env::var("AGENT_BROWSER_DEBUG").is_ok() {
                            let reason = frame
                                .as_ref()
                                .map(|f| format!("code={}, reason={}", f.code, f.reason))
                                .unwrap_or_else(|| "no frame".to_string());
                            let _ =
                                writeln!(std::io::stderr(), "[cdp] WebSocket Close: {}", reason);
                        }
                        break;
                    }
                    Ok(Message::Pong(_)) => continue,
                    Ok(_) => continue,
                    Err(e) => {
                        if std::env::var("AGENT_BROWSER_DEBUG").is_ok() {
                            let _ = writeln!(std::io::stderr(), "[cdp] WebSocket Error: {}", e);
                        }
                        break;
                    }
                };

                // Broadcast raw message for inspect proxy subscribers before typed parse,
                // so messages with negative IDs (used by the inspect proxy) are still delivered.
                if raw_tx_clone.receiver_count() > 0 {
                    let session_id = serde_json::from_str::<serde_json::Value>(&msg)
                        .ok()
                        .and_then(|v| v.get("sessionId")?.as_str().map(String::from));
                    let _ = raw_tx_clone.send(RawCdpMessage {
                        text: msg.clone(),
                        session_id,
                    });
                }

                let parsed: CdpMessage = match serde_json::from_str(&msg) {
                    Ok(m) => m,
                    Err(e) => {
                        // A reply to one of our commands that does not fit the
                        // typed shape (an `error.data` object, say) used to be
                        // dropped, leaving that command to wait out its whole
                        // timeout. Fail it now with what went wrong. Anything
                        // else (inspect-proxy messages with negative ids) is
                        // handled by the raw broadcast above.
                        if let Some(id) = malformed_reply_id(&msg) {
                            if let Some(tx) = pending_clone.lock().await.remove(&id) {
                                let _ = tx.send(malformed_reply(id, &e));
                            }
                        }
                        continue;
                    }
                };

                if let Some(id) = parsed.id {
                    // Response to a command
                    let mut pending = pending_clone.lock().await;
                    if let Some(tx) = pending.remove(&id) {
                        let _ = tx.send(parsed);
                    }
                } else if let Some(ref method) = parsed.method {
                    // Event
                    let event = CdpEvent {
                        method: method.clone(),
                        params: parsed.params.clone().unwrap_or(Value::Null),
                        session_id: parsed.session_id.clone(),
                        received_at: std::time::Instant::now(),
                    };
                    reader_worlds.on_event(&event);
                    if matches!(
                        method.as_str(),
                        "Target.attachedToTarget"
                            | "Target.detachedFromTarget"
                            | "Browser.downloadWillBegin"
                            | "Page.downloadWillBegin"
                            | "Browser.downloadProgress"
                            | "Page.downloadProgress"
                    ) {
                        let mut active = reader_downloads.lock().unwrap();
                        active.observe(&event);
                        let _ = event_tx_clone.send(event);
                    } else {
                        let _ = event_tx_clone.send(event);
                    }
                }
            }

            #[cfg(all(
                windows,
                target_arch = "x86_64",
                feature = "windows-tcp-owner-prototype"
            ))]
            drop(focus_reader_lifetime);

            // Reader loop exited (connection closed or error). Drop all pending
            // command senders so callers get an immediate channel-closed error
            // instead of waiting for the 30-second timeout.
            pending_clone.lock().await.clear();

            // Stop the keepalive task — the connection is gone.
            let _ = cancel_tx.send(true);
        });

        // Spawn a keepalive task that sends WebSocket Ping frames at a regular
        // interval. This prevents intermediate proxies (Envoy, nginx, OpenResty,
        // cloud load balancers) from closing idle WebSocket connections. If the
        // send fails, the connection is dead and we stop pinging.
        let keepalive_tx = ws_tx.clone();
        let keepalive_handle = tokio::spawn(async move {
            let interval = std::time::Duration::from_secs(WS_KEEPALIVE_INTERVAL_SECS);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = cancel_rx.changed() => break,
                }
                let mut tx = keepalive_tx.lock().await;
                if tx.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
            }
        });

        let next_id = Arc::new(AtomicU64::new(1));
        let marker = crate::native::position_marker::Marker::start(
            Arc::new(RawLink {
                ws_tx: ws_tx.clone(),
                pending: pending.clone(),
                next_id: next_id.clone(),
            }),
            Some(event_tx.subscribe()),
            crate::native::position_marker::read_setting_from_environment,
        );
        Ok(Self {
            #[cfg(all(
                windows,
                target_arch = "x86_64",
                feature = "windows-tcp-owner-prototype"
            ))]
            focus_transport,
            ws_tx,
            next_id,
            pending,
            marker,
            quiet_worlds,
            fetch_sessions: Default::default(),
            frames_held: Default::default(),
            downloads,
            event_tx: event_tx.downgrade(),
            raw_tx: raw_tx.downgrade(),
            _reader_handle: reader_handle,
            _keepalive_handle: keepalive_handle,
        })
    }

    pub(crate) fn hold_frames(&self, held: bool) {
        self.frames_held.store(held, Ordering::SeqCst);
    }

    pub(crate) fn frames_held(&self) -> bool {
        self.frames_held.load(Ordering::SeqCst)
    }

    /// Captured endpoints and a reader generation, not kernel ownership proof.
    /// The browser owner verifies this is its selected client; the root callback
    /// independently attests actual socket rows, images and the Chrome parent.
    #[cfg(all(
        windows,
        target_arch = "x86_64",
        feature = "windows-tcp-owner-prototype"
    ))]
    #[allow(dead_code)]
    pub(crate) fn native_focus_transport(
        &self,
    ) -> Result<(crate::windows_tcp_owner::SelectedConnectionHint, u64), &'static str> {
        if self._reader_handle.is_finished() {
            return Err("the selected relay reader has ended");
        }
        self.focus_transport
            .as_ref()
            .ok_or("the selected transport has no captured local Plain socket")?
            .hint()
    }

    #[cfg(all(
        windows,
        target_arch = "x86_64",
        feature = "windows-tcp-owner-prototype"
    ))]
    #[allow(dead_code)]
    /// Checks this client's transport generation, not global browser selection.
    pub(crate) fn native_focus_transport_is_current(&self, generation: u64) -> bool {
        self.native_focus_transport()
            .is_ok_and(|(_, current)| current == generation)
    }

    /// Hold the writer: every command waits to be sent until the returned
    /// guard drops. For tests that cancel a command before it is on the wire.
    #[cfg(test)]
    pub(crate) async fn hold_writer(&self) -> impl Sized + '_ {
        self.ws_tx.lock().await
    }

    pub async fn send_command(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        // Charged to the command being served, for its `timing` summary.
        let started = std::time::Instant::now();
        // Queues the point of a press/release/wheel for the position marker
        // (a lock and a cached setting when it is off); never awaited.
        self.marker.note_input(method, params.as_ref(), session_id);
        let out = match method {
            "Runtime.evaluate" | "DOM.resolveNode" => {
                self.send_quietly(method, params, session_id).await
            }
            // Kept hidden (`AGENT_BROWSER_KEEP_HIDDEN=1`), the page draws
            // frames while a mouse event waits for its answer.
            "Input.dispatchMouseEvent"
                if session_id.is_some_and(|s| !s.is_empty())
                    && crate::native::interaction::keeps_pages_hidden() =>
            {
                Box::pin(crate::native::interaction::await_input_drawing_frames(
                    self,
                    session_id.unwrap_or_default(),
                    self.send_command_untimed(method, params, session_id),
                ))
                .await
            }
            _ => {
                // The main-world marker means nothing to other methods.
                let mut params = params;
                if let Some(o) = params.as_mut().and_then(|p| p.as_object_mut()) {
                    o.remove("__cuMain");
                }
                self.send_command_untimed(method, params, session_id).await
            }
        };
        crate::native::timing::record_span(method, started, std::time::Instant::now());
        out
    }

    /// chrome-use's own page reads run in an isolated world (see
    /// `quiet_dom`): a `Runtime.evaluate` or `DOM.resolveNode` that names no
    /// context gets the tab's isolated world, so the JS it runs (and every
    /// `callFunctionOn` on the objects it hands out) never calls a function
    /// the page could have wrapped. Code that has to see the page's own JS
    /// (the user's `eval`, site adapters, the passkey guard, React tools)
    /// marks its params `"__cuMain": true`. Required isolation failures are
    /// explicit errors, including nodes outside this frame context. They must
    /// never be retried without a context. Explicit contexts and the existing
    /// AGENT_BROWSER_MAIN_WORLD compatibility override remain intentional.
    async fn send_quietly(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        let Some(mut p) = params else {
            return self.send_command_untimed(method, None, session_id).await;
        };
        let main = p
            .as_object_mut()
            .and_then(|o| o.remove("__cuMain"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let ctx_key = if method == "Runtime.evaluate" {
            "contextId"
        } else {
            "executionContextId"
        };
        let named = p.get(ctx_key).is_some()
            || p.get("uniqueContextId").is_some()
            || p.get("replMode").and_then(|v| v.as_bool()) == Some(true);
        let Some(session) = session_id.filter(|s| !s.is_empty()) else {
            return self.send_command_untimed(method, Some(p), session_id).await;
        };
        if main || named || std::env::var("AGENT_BROWSER_MAIN_WORLD").as_deref() == Ok("1") {
            return self.send_command_untimed(method, Some(p), session_id).await;
        }
        let ctx = match Box::pin(crate::native::quiet_dom::world(self, session)).await {
            Ok(ctx) => ctx,
            Err(error) if error == crate::native::quiet_dom::WORLD_CHANGED => return Err(error),
            Err(error) => return Err(Self::isolation_unavailable(method, &error)),
        };
        let mut quiet = p.clone();
        quiet[ctx_key] = Value::from(ctx);
        let first = match self
            .send_command_untimed(method, Some(quiet.clone()), session_id)
            .await
        {
            Err(e) if crate::native::quiet_dom::context_gone(&e) => {
                // A navigation took the world: make it again, once.
                match Box::pin(crate::native::quiet_dom::recreate(self, session)).await {
                    Ok(ctx) => {
                        quiet[ctx_key] = Value::from(ctx);
                        match self
                            .send_command_untimed(method, Some(quiet), session_id)
                            .await
                        {
                            Err(e)
                                if method == "DOM.resolveNode"
                                    && crate::native::quiet_dom::other_frame(&e) =>
                            {
                                Err(Self::isolation_unavailable(method, &e))
                            }
                            other => other,
                        }
                    }
                    Err(error) if error == crate::native::quiet_dom::WORLD_CHANGED => Err(error),
                    Err(error) => Err(Self::isolation_unavailable(method, &error)),
                }
            }
            Err(e) if method == "DOM.resolveNode" && crate::native::quiet_dom::other_frame(&e) => {
                Err(Self::isolation_unavailable(method, &e))
            }
            other => other,
        };
        // Chrome answers a node in a cross-origin child frame of this same
        // process (a same-site iframe such as login.aliexpress.com inside
        // www.aliexpress.com) with a null object, not an error: the main
        // frame's isolated world cannot reach it. Resolve it in the same
        // world of the frame it lives in; still never the main world.
        match first {
            Ok(out)
                if method == "DOM.resolveNode" && crate::native::quiet_dom::resolved_null(&out) =>
            {
                // Bounded: a slow frame must not hold the session for a
                // 30 s CDP timeout per frame.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                let step = std::time::Duration::from_secs(2);
                let frames = Box::pin(tokio::time::timeout(
                    step,
                    crate::native::quiet_dom::child_frames(self, session),
                ))
                .await
                .unwrap_or_default();
                for frame in frames {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    let world = Box::pin(tokio::time::timeout(
                        step,
                        crate::native::quiet_dom::frame_world(self, session, &frame),
                    ))
                    .await;
                    let Ok(Ok(ctx)) = world else {
                        continue;
                    };
                    let mut in_frame = p.clone();
                    in_frame[ctx_key] = Value::from(ctx);
                    let resolved = Box::pin(tokio::time::timeout(
                        step,
                        self.send_command_untimed(method, Some(in_frame), session_id),
                    ))
                    .await;
                    if let Ok(Ok(found)) = resolved {
                        if found.pointer("/object/objectId").is_some() {
                            return Ok(found);
                        }
                    }
                }
                Ok(out)
            }
            other => other,
        }
    }

    fn isolation_unavailable(method: &str, error: &str) -> String {
        format!("isolation_unavailable: {method} requires an isolated execution context; no main-world fallback was attempted. Observe again after navigation settles, or use a supported frame target. Cause: {error}")
    }

    /// Remember which sessions this connection turned request interception on
    /// for. Noted before the command is sent: a request can pause before the
    /// reply arrives.
    fn note_fetch_domain(&self, method: &str, session_id: Option<&str>) {
        let Ok(mut sessions) = self.fetch_sessions.lock() else {
            return;
        };
        match method {
            "Fetch.enable" => {
                sessions.insert(session_id.unwrap_or_default().to_string());
            }
            "Fetch.disable" => {
                sessions.remove(session_id.unwrap_or_default());
            }
            _ => {}
        }
    }

    /// Whether this connection turned request interception on for `session_id`.
    /// The relay sends every tab's events to every daemon, so a paused request
    /// may be another session's to answer.
    pub fn intercepts_requests_of(&self, session_id: &str) -> bool {
        self.fetch_sessions
            .lock()
            .is_ok_and(|s| s.contains(session_id))
    }

    async fn send_command_untimed(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        self.note_fetch_domain(method, session_id);
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);

        // Computed before `params` moves into the command: the budget for a
        // payload-sized command depends on that payload.
        let budget = command_timeout(method, params.as_ref());

        let cmd = CdpCommand {
            id,
            method: method.to_string(),
            params,
            session_id: session_id.filter(|s| !s.is_empty()).map(|s| s.to_string()),
        };

        let json = serde_json::to_string(&cmd)
            .map_err(|e| format!("Failed to serialize CDP command: {}", e))?;

        let (tx, rx) = oneshot::channel();

        let registration = {
            let mut pending = self.pending.lock().await;
            pending.insert(id, tx);
            PendingRegistration {
                pending: self.pending.clone(),
                id,
                armed: true,
            }
        };

        let sent = {
            let mut ws_tx = self.ws_tx.lock().await;
            ws_tx.send(Message::Text(json)).await
        };
        if let Err(error) = sent {
            // The reader may already have exited before this request was
            // registered. A failed write must not leave an orphaned sender.
            self.pending.lock().await.remove(&id);
            return Err(format!("action_outcome_unknown: {SEND_FAILED} ({method}): {error}. The operation may have run in part; inspect the page before repeating it."));
        }

        let response = match tokio::time::timeout(budget, rx).await {
            Ok(Ok(resp)) => {
                registration.answered();
                resp
            }
            Ok(Err(_)) => return Err(format!("action_outcome_unknown: {REPLY_LOST} after {method}; no confirmed reply was received. The operation may have run in part; inspect the page before repeating it.")),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                return Err(crate::system_load::annotate_timeout(format!(
                    "CDP command timed out after {}s: {}",
                    budget.as_secs(),
                    method
                )));
            }
        };

        if let Some(error) = response.error {
            return Err(command_error(method, error));
        }

        Ok(response.result.unwrap_or(Value::Null))
    }

    /// The action-position marker on this connection.
    pub fn position_marker(&self) -> &crate::native::position_marker::Marker {
        &self.marker
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        subscribe_while_alive(&self.event_tx)
    }

    /// Subscribe to all raw incoming CDP messages (responses + events).
    /// Used by the inspect proxy to forward traffic to the DevTools frontend.
    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawCdpMessage> {
        subscribe_while_alive(&self.raw_tx)
    }

    /// Create a lightweight handle for the inspect WebSocket proxy.
    /// Contains only what's needed to forward messages bidirectionally.
    pub fn inspect_handle(&self) -> InspectProxyHandle {
        InspectProxyHandle {
            ws_tx: self.ws_tx.clone(),
            raw_tx: self.raw_tx.clone(),
        }
    }

    pub async fn send_command_typed<P: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        session_id: Option<&str>,
    ) -> Result<R, String> {
        let params_value = serde_json::to_value(params)
            .map_err(|e| format!("Failed to serialize params: {}", e))?;
        let result = self
            .send_command(method, Some(params_value), session_id)
            .await?;
        serde_json::from_value(result)
            .map_err(|e| format!("Failed to deserialize CDP response for {}: {}", method, e))
    }

    pub async fn send_command_no_params(
        &self,
        method: &str,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        self.send_command(method, None, session_id).await
    }

    /// Send raw JSON through the WebSocket without tracking a response.
    /// Used by the inspect proxy to forward DevTools frontend messages.
    pub async fn send_raw(&self, json: String) -> Result<(), String> {
        let mut ws_tx = self.ws_tx.lock().await;
        ws_tx
            .send(Message::Text(json))
            .await
            .map_err(|e| format!("Failed to send raw CDP message: {}", e))
    }
}

type WsTx = Arc<
    Mutex<
        futures_util::stream::SplitSink<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            Message,
        >,
    >,
>;

/// Lightweight handle for the inspect WebSocket proxy, holding only
/// the cloneable parts of CdpClient needed for bidirectional message forwarding.
pub struct InspectProxyHandle {
    ws_tx: WsTx,
    raw_tx: broadcast::WeakSender<RawCdpMessage>,
}

impl InspectProxyHandle {
    pub async fn send_raw(&self, json: String) -> Result<(), String> {
        let mut ws_tx = self.ws_tx.lock().await;
        ws_tx
            .send(Message::Text(json))
            .await
            .map_err(|e| format!("Failed to send raw CDP message: {}", e))
    }

    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawCdpMessage> {
        subscribe_while_alive(&self.raw_tx)
    }
}

fn subscribe_while_alive<T: Clone>(sender: &broadcast::WeakSender<T>) -> broadcast::Receiver<T> {
    if let Some(sender) = sender.upgrade() {
        return sender.subscribe();
    }
    let (sender, receiver) = broadcast::channel(1);
    drop(sender);
    receiver
}

/// Enable TCP SO_KEEPALIVE on the underlying socket of a WebSocket connection.
/// This is best-effort: failures are silently ignored since the WebSocket-level
/// Ping keepalive provides the primary connection liveness mechanism.
fn enable_tcp_keepalive(stream: &tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>) {
    let tcp_stream = match stream {
        tokio_tungstenite::MaybeTlsStream::Plain(s) => s,
        tokio_tungstenite::MaybeTlsStream::Rustls(s) => s.get_ref().0,
        _ => return,
    };

    // SockRef borrows the fd without taking ownership.
    let sock = socket2::SockRef::from(tcp_stream);
    let keepalive = socket2::TcpKeepalive::new().with_time(std::time::Duration::from_secs(30));

    // with_interval sets TCP_KEEPINTVL — the time between probes after the
    // first keepalive probe goes unanswered. Available on most platforms
    // (Linux, macOS, Windows, FreeBSD, etc.) but not OpenBSD or Haiku.
    #[cfg(not(any(target_os = "openbsd", target_os = "haiku")))]
    let keepalive = keepalive.with_interval(std::time::Duration::from_secs(10));

    let _ = sock.set_tcp_keepalive(&keepalive);
}

#[cfg(test)]
mod timeout_tests {
    use super::command_timeout;
    use serde_json::json;

    #[test]
    fn only_payload_sized_commands_get_a_scaled_budget() {
        // An ordinary command keeps the flat 30s — scaling must never slow the
        // failure of a genuinely hung round trip.
        assert_eq!(command_timeout("Runtime.evaluate", None).as_secs(), 30);
        // The extension's settings read fails fast instead of holding a click.
        assert_eq!(command_timeout("ABExt.sitePolicy", None).as_secs(), 2);
        let big_eval = json!({ "expression": "x".repeat(50_000) });
        assert_eq!(
            command_timeout("Runtime.evaluate", Some(&big_eval)).as_secs(),
            30
        );
        // insertText without text, or with empty text, is still a flat command.
        assert_eq!(command_timeout("Input.insertText", None).as_secs(), 30);
        let empty = json!({ "text": "" });
        assert_eq!(
            command_timeout("Input.insertText", Some(&empty)).as_secs(),
            30
        );
    }

    #[test]
    fn insert_text_budget_grows_with_the_payload_and_is_capped() {
        // 20KB is where the flat relay budget used to cut the one-call
        // `keyboard inserttext --file` path off (#301).
        let twenty_kb = json!({ "text": "a".repeat(20_000) });
        assert_eq!(
            command_timeout("Input.insertText", Some(&twenty_kb)).as_secs(),
            30 + 80
        );
        // 34KB — the payload that motivated the flag.
        let thirty_four_kb = json!({ "text": "a".repeat(34_000) });
        assert_eq!(
            command_timeout("Input.insertText", Some(&thirty_four_kb)).as_secs(),
            30 + 136
        );
        // 80KB still scales at the full 4ms/byte: the old 180s ceiling cut in
        // at 37.5KB, which is what made the budgets deliver far less than they
        // implied (#309, #315).
        let eighty_kb = json!({ "text": "a".repeat(80_000) });
        assert_eq!(
            command_timeout("Input.insertText", Some(&eighty_kb)).as_secs(),
            30 + 320
        );
        // 150KB — the size #309 measured failing while the renderer was working
        // correctly. Capped now, but at a ceiling that still outlasts the
        // extension's own 300s, which is the invariant that matters.
        let one_fifty_kb = json!({ "text": "a".repeat(150_000) });
        assert_eq!(
            command_timeout("Input.insertText", Some(&one_fifty_kb)).as_secs(),
            360
        );
        // Still capped, so a pathological payload cannot pin a session
        // indefinitely — just not so low that an ordinary large insert reaches
        // it (#315).
        let huge = json!({ "text": "a".repeat(10_000_000) });
        assert_eq!(
            command_timeout("Input.insertText", Some(&huge)).as_secs(),
            360
        );
    }

    #[test]
    fn the_daemon_budget_outlasts_the_extension_budget() {
        // The extension scales at 2ms/byte on top of its own 8s flat budget and
        // caps at 300s. The daemon must always be the looser of the two, or it
        // cuts the command off first and the relay's more specific error never
        // reaches the caller.
        //
        // The sizes span both ceilings: the daemon's binds at 82.5KB and the
        // extension's at 146KB, so the invariant is checked while each is
        // scaling and while each is capped.
        for len in [
            1_000u64, 20_000, 34_000, 80_000, 100_000, 150_000, 300_000, 10_000_000,
        ] {
            let params = json!({ "text": "a".repeat(len as usize) });
            let daemon = command_timeout("Input.insertText", Some(&params)).as_millis() as u64;
            let extension = std::cmp::min(8_000 + len * 2, 300_000);
            assert!(
                daemon > extension,
                "daemon budget {daemon}ms must outlast extension {extension}ms for {len} bytes"
            );
        }
    }

    #[test]
    fn download_url_cdp_budget_outlasts_requested_timeout_ms() {
        assert_eq!(command_timeout("ABExt.downloadUrl", None).as_secs(), 45);
        assert_eq!(
            command_timeout("ABExt.downloadUrl", Some(&json!({ "timeoutMs": 5_000 }))).as_secs(),
            30
        );
        assert_eq!(
            command_timeout("ABExt.downloadUrl", Some(&json!({ "timeoutMs": 300_000 }))).as_secs(),
            315
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    #[test]
    fn normalizes_only_root_websocket_queries() {
        assert_eq!(
            normalize_websocket_root_path("wss://browser.example?token=a%2Fb"),
            "wss://browser.example/?token=a%2Fb"
        );
        assert_eq!(
            normalize_websocket_root_path("ws://[::1]:9222?token=test"),
            "ws://[::1]:9222/?token=test"
        );
        assert_eq!(
            normalize_websocket_root_path("wss://user:pass@browser.example?token=test"),
            "wss://user:pass@browser.example/?token=test"
        );
        assert_eq!(
            normalize_websocket_root_path("wss://browser.example?"),
            "wss://browser.example/?"
        );
        assert_eq!(
            normalize_websocket_root_path("wss://browser.example/?token=a%2Fb"),
            "wss://browser.example/?token=a%2Fb"
        );
        assert_eq!(
            normalize_websocket_root_path("wss://browser.example/cdp?token=a%2Fb"),
            "wss://browser.example/cdp?token=a%2Fb"
        );
    }

    // tungstenite's handshake callback signature returns its own large Err.
    #[allow(clippy::result_large_err)]
    #[tokio::test]
    async fn root_websocket_url_with_query_sends_slash_request_target() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (path_tx, path_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut path_tx = Some(path_tx);
            let _ = tokio_tungstenite::accept_hdr_async(
                stream,
                move |
                    request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                    response: tokio_tungstenite::tungstenite::handshake::server::Response,
                | {
                    if let Some(tx) = path_tx.take() {
                        let path = request
                            .uri()
                            .path_and_query()
                            .map(|value| value.as_str().to_string())
                            .unwrap_or_default();
                        let _ = tx.send(path);
                    }
                    Ok(response)
                },
            )
            .await
            .unwrap();
        });

        let url = format!("ws://127.0.0.1:{}?token=a%2Fb&scope=browser%20test", port);
        let _client = CdpClient::connect(&url).await.unwrap();

        assert_eq!(path_rx.await.unwrap(), "/?token=a%2Fb&scope=browser%20test");
        server.await.unwrap();
    }
}

#[cfg(test)]
mod malformed_reply_tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn dropping_passive_client_releases_connection_without_peer_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(frame)) = ws.next().await {
                if frame.is_close() {
                    break;
                }
            }
        });
        let client = CdpClient::connect(&url).await.unwrap();
        let sink = Arc::downgrade(&client.ws_tx);
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(2), peer)
            .await
            .expect("idle client kept its socket alive")
            .unwrap();
        assert!(sink.upgrade().is_none());
    }

    #[tokio::test]
    async fn disconnected_commands_fail_promptly_and_failed_writes_leave_no_pending_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let received = Arc::new(AtomicU64::new(0));
        let count = received.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                count.fetch_add(1, Ordering::SeqCst);
                ws.close(None).await.unwrap();
            }
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let mut events = client.subscribe();
        let inspector = client.inspect_handle();
        let mut raw = inspector.subscribe_raw();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.send_command(
                "Runtime.evaluate",
                Some(serde_json::json!({"expression":"window.counter++"})),
                None,
            ),
        )
        .await
        .expect("disconnect waited for the command timeout");
        let error = result.unwrap_err();
        assert_eq!(
            crate::error_envelope::classify_error(&error).code,
            "action_outcome_unknown"
        );
        assert!(!crate::error_envelope::classify_error(&error).retryable);
        assert_eq!(received.load(Ordering::SeqCst), 1);
        server.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !client._reader_handle.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(
                events.try_recv(),
                Err(broadcast::error::TryRecvError::Closed)
            ),
            "event waiter survived a dead transport"
        );
        while raw.try_recv().is_ok() {}
        assert!(
            matches!(raw.try_recv(), Err(broadcast::error::TryRecvError::Closed)),
            "inspector kept the dead stream alive"
        );
        assert!(matches!(
            client.subscribe().try_recv(),
            Err(broadcast::error::TryRecvError::Closed)
        ));
        for _ in 0..5 {
            assert!(client
                .send_command("Browser.getVersion", None, None)
                .await
                .is_err());
            assert!(
                client.pending.lock().await.is_empty(),
                "failed write leaked an in-flight request"
            );
        }
    }

    /// A request whose future is dropped before its answer (a caller's own
    /// timeout, a `select!` that finished on another branch) leaves no
    /// pending sender behind.
    #[tokio::test]
    async fn a_dropped_request_leaves_no_pending_entry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (received_tx, received_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut received_tx = Some(received_tx);
            // Reads every command and answers none.
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Text(_)) {
                    if let Some(tx) = received_tx.take() {
                        let _ = tx.send(());
                    }
                }
            }
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        {
            let request = client.send_command("Page.captureScreenshot", None, Some("S1"));
            tokio::pin!(request);
            tokio::select! {
                _ = &mut request => panic!("the server answers nothing"),
                _ = received_rx => {}
            }
            assert_eq!(client.pending.lock().await.len(), 1);
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !client.pending.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the dropped request left its sender in the pending map");
        server.abort();
    }

    #[test]
    fn only_positive_integer_ids_are_replies() {
        assert_eq!(
            malformed_reply_id(r#"{"id":7,"error":{"message":1}}"#),
            Some(7)
        );
        assert_eq!(malformed_reply_id(r#"{"id":-3,"result":{}}"#), None);
        assert_eq!(malformed_reply_id(r#"{"method":"X"}"#), None);
        assert_eq!(malformed_reply_id("not json"), None);
    }

    #[test]
    fn an_error_with_object_data_still_parses() {
        let m: CdpMessage = serde_json::from_str(
            r#"{"id":1,"error":{"code":-32000,"message":"boom","data":{"detail":"x"}}}"#,
        )
        .unwrap();
        assert_eq!(m.error.unwrap().message, "boom");
    }

    #[test]
    fn done_keep_preserves_the_missing_method_code_only_for_handoff() {
        let reply = |code| {
            serde_json::from_value(serde_json::json!({"code":code,"message":"Method not found"}))
                .unwrap()
        };
        for method in ["ABExt.releaseOwnedTab", "ABExt.ungroupTab"] {
            assert_eq!(
                command_error(method, reply(-32601)),
                format!("CDP error ({method}): Method not found: {method}")
            );
            assert_eq!(
                command_error(method, reply(-32000)),
                format!("CDP error ({method}): Method not found")
            );
        }
        assert_eq!(
            command_error("DOM.enable", reply(-32601)),
            "CDP error (DOM.enable): Method not found"
        );
    }

    /// A reply our types cannot parse fails its command at once instead of
    /// leaving it to the command timeout (after upstream #1739).
    #[tokio::test]
    async fn a_malformed_reply_fails_its_command_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(text) = msg {
                    let id = serde_json::from_str::<Value>(&text).unwrap()["id"]
                        .as_u64()
                        .unwrap();
                    // `message` must be a string: this cannot be parsed.
                    let reply = format!(r#"{{"id":{id},"error":{{"message":42}}}}"#);
                    ws.send(Message::Text(reply)).await.unwrap();
                }
            }
        });
        let client = CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let err = client
            .send_command("Runtime.evaluate", None, None)
            .await
            .unwrap_err();
        assert!(err.contains("malformed CDP reply"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        server.abort();
    }
}

#[cfg(test)]
#[path = "quiet_world_tests.rs"]
mod quiet_world_tests;

#[cfg(test)]
#[path = "isolation_policy_tests.rs"]
mod isolation_policy_tests;

#[cfg(all(
    test,
    windows,
    target_arch = "x86_64",
    feature = "windows-tcp-owner-prototype"
))]
mod focus_transport_tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::net::TcpListener;

    async fn fixture() -> (
        CdpClient,
        (SocketAddr, SocketAddr),
        oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (observed_tx, observed_rx) = oneshot::channel();
        let (close_tx, close_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let endpoints = (socket.local_addr().unwrap(), socket.peer_addr().unwrap());
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            observed_tx.send(endpoints).unwrap();
            let _ = close_rx.await;
            tokio::time::timeout(std::time::Duration::from_secs(2), ws.close(None))
                .await
                .unwrap()
                .unwrap();
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        (client, observed_rx.await.unwrap(), close_tx, server)
    }

    #[tokio::test]
    async fn captured_socket_matches_the_actual_peer_and_expires_with_its_reader() {
        // Two owned local WebSockets, no Chrome or browser command. The server
        // independently observes each actual socket's endpoints after handshake.
        let (first, observed, close_first, server_first) = fixture().await;
        let (hint, generation) = first.native_focus_transport().unwrap();
        let (local, peer) = hint.endpoints();
        assert_eq!(SocketAddr::V4(local), observed.1);
        assert_eq!(SocketAddr::V4(peer), observed.0);
        assert!(first.native_focus_transport_is_current(generation));
        let (second, _, close_second, server_second) = fixture().await;
        let (_, second_generation) = second.native_focus_transport().unwrap();
        assert_ne!(generation, second_generation);
        assert!(!second.native_focus_transport_is_current(generation));
        // Delay pending cleanup. The descriptor must expire as soon as the
        // WebSocket reader ends, before acquiring that cleanup mutex.
        let pending_guard = first.pending.lock().await;
        close_first.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while first.native_focus_transport().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!first._reader_handle.is_finished());
        drop(pending_guard);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !first._reader_handle.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(first.native_focus_transport().is_err());
        assert!(!first.native_focus_transport_is_current(generation));
        assert!(second.native_focus_transport_is_current(second_generation));
        close_second.send(()).unwrap();
        server_first.await.unwrap();
        server_second.await.unwrap();
    }
}

#[cfg(test)]
mod download_tracking_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn child_ownership_and_in_flight_guids_follow_their_lifetimes() {
        let ev = |method: &str, parent: &str, params| CdpEvent {
            method: method.into(),
            session_id: Some(parent.into()),
            params,
            received_at: std::time::Instant::now(),
        };
        let mut active = ActiveDownloads::default();
        for (parent, child) in [("page", "child"), ("child", "nested"), ("other", "foreign")] {
            active.observe(&ev(
                "Target.attachedToTarget",
                parent,
                json!({"sessionId":child,"targetInfo":{"targetId":child,"type":"iframe"}}),
            ));
        }
        let mut ids = active.children_of("page");
        ids.sort();
        assert_eq!(ids, ["child", "nested"]);
        active.observe(&ev(
            "Target.detachedFromTarget",
            "page",
            json!({"sessionId":"child"}),
        ));
        assert!(active.children_of("page").is_empty());
        for guid in ["a", "b"] {
            active.observe(&ev(
                "Browser.downloadWillBegin",
                "page",
                json!({"frameId":"page","guid":guid}),
            ));
        }
        active.observe(&ev(
            "Browser.downloadProgress",
            "page",
            json!({"guid":"b","state":"completed"}),
        ));
        assert_eq!(active.begins.len(), 1);
        assert_eq!(active.begins[0].params["guid"], "a");
        active.observe(&ev(
            "Browser.downloadProgress",
            "page",
            json!({"guid":"a","state":"canceled"}),
        ));
        assert!(active.begins.is_empty());
    }
}
