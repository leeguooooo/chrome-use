//! Real-time, stealth-safe WebSocket and HTTP SSE (`text/event-stream`) capture
//! over CDP `Network.*` events (`network ws` and `network sse`).
//!
//! Design invariants:
//! - Zero page-visible footprint: never calls `Runtime.enable`, never injects
//!   JavaScript, and never patches `window.WebSocket` or `window.fetch`.
//! - Session-scoped: only captures events from the armed tab session and its
//!   attached cross-origin iframe sessions.
//! - Bounded memory: caps both event count ([`MAX_STREAM_EVENTS`]) and total
//!   buffered bytes ([`MAX_STREAM_BYTES`]), plus per-event payload size
//!   ([`MAX_CHUNK_BYTES`]). Evictions are counted in `dropped` and per-cursor
//!   `missed`; truncated payloads carry `truncated: true`.
//! - Loud failure for SSE: if `Network.streamResourceContent` fails or a stream
//!   aborts (`Network.loadingFailed`), an explicit `error` event is recorded so
//!   consumers never mistake a broken or unsupported capture for an empty stream.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};

use super::cdp::client::CdpClient;
use super::cdp::types::CdpEvent;

/// Maximum events retained in one capture buffer before the oldest is evicted.
pub const MAX_STREAM_EVENTS: usize = 2000;
/// Maximum total payload bytes retained across one capture buffer.
pub const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
/// Maximum bytes retained for a single WebSocket frame or SSE chunk payload.
pub const MAX_CHUNK_BYTES: usize = 512 * 1024;
/// Maximum queued `Network.dataReceived` chunks while `Network.streamResourceContent` is in flight.
const MAX_ARM_QUEUE_CHUNKS: usize = 256;
/// Timeout waiting for `Network.streamResourceContent` to arm one SSE stream.
const SSE_ARM_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct StreamEvent {
    pub seq: u64,
    pub kind: &'static str,
    pub request_id: String,
    pub url: String,
    pub timestamp: u64,
    pub opcode: Option<i64>,
    pub status: Option<i64>,
    pub status_text: Option<String>,
    pub payload: Option<String>,
    pub data_base64: Option<String>,
    pub truncated: bool,
    pub error_code: Option<&'static str>,
    pub error: Option<String>,
}

impl StreamEvent {
    fn byte_weight(&self) -> usize {
        self.payload.as_ref().map_or(0, String::len)
            + self.data_base64.as_ref().map_or(0, String::len)
            + self.error.as_ref().map_or(0, String::len)
            + self.url.len()
    }

    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("seq".into(), json!(self.seq));
        obj.insert("kind".into(), json!(self.kind));
        obj.insert("requestId".into(), json!(self.request_id));
        obj.insert("url".into(), json!(self.url));
        obj.insert("timestamp".into(), json!(self.timestamp));
        if let Some(op) = self.opcode {
            obj.insert("opcode".into(), json!(op));
        }
        if let Some(st) = self.status {
            obj.insert("status".into(), json!(st));
        }
        if let Some(ref st_text) = self.status_text {
            if !st_text.is_empty() {
                obj.insert("statusText".into(), json!(st_text));
            }
        }
        if let Some(ref payload) = self.payload {
            obj.insert("payload".into(), json!(payload));
        }
        if let Some(ref b64) = self.data_base64 {
            obj.insert("dataBase64".into(), json!(b64));
        }
        if self.truncated {
            obj.insert("truncated".into(), json!(true));
        }
        if let Some(code) = self.error_code {
            obj.insert("errorCode".into(), json!(code));
        }
        if let Some(ref err) = self.error {
            obj.insert("error".into(), json!(err));
        }
        Value::Object(obj)
    }
}

#[derive(Debug)]
pub struct StreamBuffer {
    entries: VecDeque<StreamEvent>,
    /// Sequence number of `entries[0]` (or the next sequence number when empty).
    start: u64,
    /// Next sequence number to assign.
    next_seq: u64,
    retained_bytes: usize,
    dropped: u64,
    max_events: usize,
    max_bytes: usize,
}

impl Default for StreamBuffer {
    fn default() -> Self {
        Self::with_limits(MAX_STREAM_EVENTS, MAX_STREAM_BYTES)
    }
}

impl StreamBuffer {
    pub fn with_limits(max_events: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            start: 1,
            next_seq: 1,
            retained_bytes: 0,
            dropped: 0,
            max_events: max_events.max(1),
            max_bytes: max_bytes.max(1024),
        }
    }

    /// Reset sequence numbering for a brand-new capture run so callers reading
    /// from the default cursor (`1`) never observe phantom `missed` counts from
    /// an earlier capture in the same session.
    pub fn reset(&mut self) {
        self.entries.clear();
        self.start = 1;
        self.next_seq = 1;
        self.retained_bytes = 0;
        self.dropped = 0;
    }

    /// Evict oldest entries so `self.retained_bytes + reserved_bytes <= self.max_bytes`.
    fn evict_for_reserved(&mut self, reserved_bytes: usize) {
        while !self.entries.is_empty()
            && self.retained_bytes.saturating_add(reserved_bytes) > self.max_bytes
        {
            if let Some(old) = self.entries.pop_front() {
                self.retained_bytes = self.retained_bytes.saturating_sub(old.byte_weight());
                self.start = old.seq + 1;
                self.dropped += 1;
            }
        }
    }

    pub fn push(&mut self, mut ev: StreamEvent) {
        ev.seq = self.next_seq;
        self.next_seq += 1;
        let weight = ev.byte_weight();

        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_events
                || self.retained_bytes.saturating_add(weight) > self.max_bytes)
        {
            if let Some(old) = self.entries.pop_front() {
                self.retained_bytes = self.retained_bytes.saturating_sub(old.byte_weight());
                self.start = old.seq + 1;
                self.dropped += 1;
            }
        }

        self.retained_bytes = self.retained_bytes.saturating_add(weight);
        self.entries.push_back(ev);
    }

    pub fn read(
        &self,
        cursor: Option<u64>,
        limit: Option<usize>,
        url_filter: Option<&str>,
    ) -> Value {
        let from_seq = cursor.unwrap_or(1).max(1);
        let missed = self.start.saturating_sub(from_seq);
        let filter_patterns = parse_url_patterns(url_filter);

        let mut events = Vec::new();
        let mut last_seq = from_seq.saturating_sub(1);
        let cap = limit.unwrap_or(usize::MAX);

        for ev in &self.entries {
            if ev.seq < from_seq {
                continue;
            }
            if !url_matches(&ev.url, &filter_patterns) {
                continue;
            }
            if events.len() >= cap {
                break;
            }
            last_seq = ev.seq;
            events.push(ev.to_json());
        }

        // Advance nextCursor past everything scanned when not truncated by limit,
        // or right after the last returned event when capped by limit.
        let next_cursor = if events.len() >= cap && limit.is_some() {
            last_seq + 1
        } else {
            self.next_seq.max(from_seq)
        };

        json!({
            "events": events,
            "nextCursor": next_cursor,
            "dropped": self.dropped,
            "missed": missed,
            "totalCaptured": self.next_seq.saturating_sub(1),
        })
    }
}

/// Parse optional `|`-separated URL patterns.
pub fn parse_url_patterns(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Match `url` against optional patterns (empty matches all; `*` acts as a
/// wildcard glob; patterns without `*` perform substring matching).
pub fn url_matches(url: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    patterns.iter().any(|p| {
        if p.contains('*') {
            glob_match(p, url)
        } else {
            url.contains(p.as_str())
        }
    })
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return text == pattern;
    }
    let mut pos = 0;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            if !text.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if idx == parts.len() - 1 {
            if !text[pos..].ends_with(part) {
                return false;
            }
            return true;
        } else if let Some(found) = text[pos..].find(part) {
            pos += found + part.len();
        } else {
            return false;
        }
    }
    true
}

fn truncate_utf8(mut s: String, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    (s, true)
}

fn truncate_base64_and_decode(raw_b64: &str, max_bytes: usize) -> (String, Option<String>, bool) {
    let truncated = raw_b64.len() > max_bytes;
    let kept_b64 = if truncated {
        // Keep a multiple of 4 base64 chars so decoding stays well-formed.
        let aligned = (max_bytes / 4) * 4;
        raw_b64[..aligned].to_string()
    } else {
        raw_b64.to_string()
    };

    let decoded_text = base64::engine::general_purpose::STANDARD
        .decode(kept_b64.as_bytes())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok());

    (kept_b64, decoded_text, truncated)
}

pub fn classify_sse_arm_error(err: &str) -> &'static str {
    let low = err.to_lowercase();
    if low.contains("wasn't found") || low.contains("not found") && low.contains("method") {
        "method-not-found"
    } else if low.contains("timeout") || low.contains("timed out") {
        "arm-timeout"
    } else if low.contains("no resource") || low.contains("evicted") || low.contains("gone") {
        "resource-gone"
    } else if low.contains("detached") || low.contains("closed") || low.contains("target") {
        "target-detached"
    } else {
        "unknown"
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// WebSocket Capture
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WsCaptureInner {
    active: bool,
    patterns: Vec<String>,
    allowed_sessions: HashSet<String>,
    sockets: HashMap<String, String>, // requestId -> url
    buffer: StreamBuffer,
}

#[derive(Default)]
pub struct WsCaptureController {
    inner: Arc<Mutex<WsCaptureInner>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for WsCaptureController {
    fn drop(&mut self) {
        self.abort_task();
    }
}

impl WsCaptureController {
    pub fn abort_task(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        if let Ok(mut g) = self.inner.lock() {
            g.active = false;
        }
    }

    pub fn start(
        &mut self,
        client: Arc<CdpClient>,
        allowed_sessions: HashSet<String>,
        url_pattern: Option<&str>,
    ) {
        self.abort_task();

        let patterns = parse_url_patterns(url_pattern);
        {
            let mut g = self.inner.lock().unwrap();
            g.active = true;
            g.patterns = patterns;
            g.allowed_sessions = allowed_sessions;
            g.sockets.clear();
            g.buffer.reset();
        }

        let inner = self.inner.clone();
        let mut rx = client.subscribe();
        self.task = Some(tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        if let Ok(mut g) = inner.lock() {
                            if !g.active {
                                break;
                            }
                            process_ws_event(&mut g, &event);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        if let Ok(mut g) = inner.lock() {
                            g.buffer.dropped += n;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
    }

    pub fn read(
        &self,
        cursor: Option<u64>,
        limit: Option<usize>,
        url_filter: Option<&str>,
    ) -> Value {
        let g = self.inner.lock().unwrap();
        let mut out = g.buffer.read(cursor, limit, url_filter);
        out["active"] = json!(g.active);
        out
    }

    pub fn stop(&mut self, cursor: Option<u64>) -> Value {
        self.abort_task();
        let g = self.inner.lock().unwrap();
        let mut out = g.buffer.read(cursor, None, None);
        out["stopped"] = json!(true);
        out["active"] = json!(false);
        out
    }
}

fn session_allowed(allowed: &HashSet<String>, event_sid: Option<&str>) -> bool {
    if allowed.is_empty() {
        return true;
    }
    match event_sid {
        Some(sid) => allowed.contains(sid),
        None => true,
    }
}

fn process_ws_event(state: &mut WsCaptureInner, event: &CdpEvent) {
    if !session_allowed(&state.allowed_sessions, event.session_id.as_deref()) {
        return;
    }
    let request_id = event
        .params
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if request_id.is_empty() {
        return;
    }

    match event.method.as_str() {
        "Network.webSocketCreated" => {
            let url = event
                .params
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !url_matches(&url, &state.patterns) {
                return;
            }
            state.sockets.insert(request_id.clone(), url.clone());
            state.buffer.push(StreamEvent {
                seq: 0,
                kind: "created",
                request_id,
                url,
                timestamp: now_millis(),
                opcode: None,
                status: None,
                status_text: None,
                payload: None,
                data_base64: None,
                truncated: false,
                error_code: None,
                error: None,
            });
        }
        "Network.webSocketHandshakeResponseReceived" => {
            let Some(url) = state.sockets.get(&request_id).cloned() else {
                return;
            };
            let resp = event.params.get("response");
            let status = resp.and_then(|r| r.get("status")).and_then(Value::as_i64);
            let status_text = resp
                .and_then(|r| r.get("statusText"))
                .and_then(Value::as_str)
                .map(String::from);
            state.buffer.push(StreamEvent {
                seq: 0,
                kind: "handshake",
                request_id,
                url,
                timestamp: now_millis(),
                opcode: None,
                status,
                status_text,
                payload: None,
                data_base64: None,
                truncated: false,
                error_code: None,
                error: None,
            });
        }
        "Network.webSocketFrameSent" | "Network.webSocketFrameReceived" => {
            let Some(url) = state.sockets.get(&request_id).cloned() else {
                return;
            };
            let kind = if event.method == "Network.webSocketFrameSent" {
                "sent"
            } else {
                "received"
            };
            let frame = event.params.get("response");
            let opcode = frame.and_then(|f| f.get("opcode")).and_then(Value::as_i64);
            let raw_payload = frame
                .and_then(|f| f.get("payloadData"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let (payload, truncated) = truncate_utf8(raw_payload, MAX_CHUNK_BYTES);
            state.buffer.push(StreamEvent {
                seq: 0,
                kind,
                request_id,
                url,
                timestamp: now_millis(),
                opcode,
                status: None,
                status_text: None,
                payload: Some(payload),
                data_base64: None,
                truncated,
                error_code: None,
                error: None,
            });
        }
        "Network.webSocketFrameError" => {
            let Some(url) = state.sockets.get(&request_id).cloned() else {
                return;
            };
            let err_msg = event
                .params
                .get("errorMessage")
                .and_then(Value::as_str)
                .unwrap_or("WebSocket frame error")
                .to_string();
            state.buffer.push(StreamEvent {
                seq: 0,
                kind: "error",
                request_id,
                url,
                timestamp: now_millis(),
                opcode: None,
                status: None,
                status_text: None,
                payload: None,
                data_base64: None,
                truncated: false,
                error_code: Some("ws-frame-error"),
                error: Some(err_msg),
            });
        }
        "Network.webSocketClosed" => {
            let Some(url) = state.sockets.remove(&request_id) else {
                return;
            };
            state.buffer.push(StreamEvent {
                seq: 0,
                kind: "closed",
                request_id,
                url,
                timestamp: now_millis(),
                opcode: None,
                status: None,
                status_text: None,
                payload: None,
                data_base64: None,
                truncated: false,
                error_code: None,
                error: None,
            });
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// HTTP SSE (`text/event-stream`) Capture
// ---------------------------------------------------------------------------

struct SseRequestState {
    url: String,
    live: bool,
    finished: bool,
    failure: Option<String>,
    queued: Vec<StreamEvent>,
}

#[derive(Default)]
struct SseCaptureInner {
    active: bool,
    generation: u64,
    patterns: Vec<String>,
    allowed_sessions: HashSet<String>,
    requests: HashMap<String, SseRequestState>,
    queued_bytes: usize,
    buffer: StreamBuffer,
}

#[derive(Default)]
pub struct SseCaptureController {
    inner: Arc<Mutex<SseCaptureInner>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for SseCaptureController {
    fn drop(&mut self) {
        self.abort_task();
    }
}

impl SseCaptureController {
    pub fn abort_task(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        if let Ok(mut g) = self.inner.lock() {
            g.active = false;
            g.generation = g.generation.wrapping_add(1);
            g.requests.clear();
            g.queued_bytes = 0;
        }
    }

    pub fn start(
        &mut self,
        client: Arc<CdpClient>,
        allowed_sessions: HashSet<String>,
        url_pattern: Option<&str>,
    ) {
        self.abort_task();

        let patterns = parse_url_patterns(url_pattern);
        let gen = {
            let mut g = self.inner.lock().unwrap();
            g.active = true;
            g.generation = g.generation.wrapping_add(1);
            g.patterns = patterns;
            g.allowed_sessions = allowed_sessions;
            g.requests.clear();
            g.queued_bytes = 0;
            g.buffer.reset();
            g.generation
        };

        let inner = self.inner.clone();
        let mut rx = client.subscribe();
        self.task = Some(tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let arm_target = {
                            let Ok(mut g) = inner.lock() else {
                                break;
                            };
                            if !g.active || g.generation != gen {
                                break;
                            }
                            process_sse_event(&mut g, &event)
                        };

                        if let Some((request_id, url, session_id)) = arm_target {
                            let arm_client = Arc::clone(&client);
                            let arm_inner = inner.clone();
                            tokio::spawn(async move {
                                let res = tokio::time::timeout(
                                    SSE_ARM_TIMEOUT,
                                    arm_client.send_command(
                                        "Network.streamResourceContent",
                                        Some(json!({ "requestId": request_id })),
                                        session_id.as_deref(),
                                    ),
                                )
                                .await;

                                let arm_outcome = match res {
                                    Ok(Ok(val)) => {
                                        let buffered = val
                                            .get("bufferedData")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .to_string();
                                        Ok(buffered)
                                    }
                                    Ok(Err(e)) => Err(e),
                                    Err(_) => {
                                        Err("Network.streamResourceContent timed out".to_string())
                                    }
                                };

                                if let Ok(mut g) = arm_inner.lock() {
                                    complete_sse_arm(&mut g, gen, &request_id, &url, arm_outcome);
                                }
                            });
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        if let Ok(mut g) = inner.lock() {
                            g.buffer.dropped += n;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
    }

    pub fn read(
        &self,
        cursor: Option<u64>,
        limit: Option<usize>,
        url_filter: Option<&str>,
    ) -> Value {
        let g = self.inner.lock().unwrap();
        let mut out = g.buffer.read(cursor, limit, url_filter);
        out["active"] = json!(g.active);
        out
    }

    pub fn stop(&mut self, cursor: Option<u64>) -> Value {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        let mut g = self.inner.lock().unwrap();
        g.active = false;
        g.generation = g.generation.wrapping_add(1);
        let incomplete_arms = flush_pending_sse_requests_on_stop(&mut g);
        let mut out = g.buffer.read(cursor, None, None);
        out["stopped"] = json!(true);
        out["active"] = json!(false);
        if incomplete_arms > 0 {
            out["incompleteArms"] = json!(incomplete_arms);
        }
        out
    }
}

/// Process one CDP event for SSE capture. When a new `text/event-stream`
/// response is seen, returns `(request_id, url, session_id)` so the caller
/// invokes `Network.streamResourceContent` asynchronously.
fn process_sse_event(
    state: &mut SseCaptureInner,
    event: &CdpEvent,
) -> Option<(String, String, Option<String>)> {
    if !session_allowed(&state.allowed_sessions, event.session_id.as_deref()) {
        return None;
    }
    let request_id = event
        .params
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if request_id.is_empty() {
        return None;
    }

    match event.method.as_str() {
        "Network.responseReceived" => {
            if state.requests.contains_key(&request_id) {
                return None;
            }
            let response = event.params.get("response")?;
            let mime = response
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !mime.to_ascii_lowercase().contains("text/event-stream") {
                return None;
            }
            let url = response
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !url_matches(&url, &state.patterns) {
                return None;
            }
            state.requests.insert(
                request_id.clone(),
                SseRequestState {
                    url: url.clone(),
                    live: false,
                    finished: false,
                    failure: None,
                    queued: Vec::new(),
                },
            );
            Some((request_id, url, event.session_id.clone()))
        }
        "Network.dataReceived" => {
            let req = state.requests.get_mut(&request_id)?;
            let raw_b64 = event.params.get("data").and_then(Value::as_str)?;
            if raw_b64.is_empty() {
                return None;
            }
            let (kept_b64, text, truncated) = truncate_base64_and_decode(raw_b64, MAX_CHUNK_BYTES);
            let ev = StreamEvent {
                seq: 0,
                kind: "chunk",
                request_id: request_id.clone(),
                url: req.url.clone(),
                timestamp: now_millis(),
                opcode: None,
                status: None,
                status_text: None,
                payload: text,
                data_base64: Some(kept_b64),
                truncated,
                error_code: None,
                error: None,
            };
            let is_live = req.live;
            if is_live {
                state.buffer.push(ev);
            } else if req.queued.len() < MAX_ARM_QUEUE_CHUNKS {
                let weight = ev.byte_weight();
                let next_queued = state.queued_bytes.saturating_add(weight);
                if next_queued <= state.buffer.max_bytes {
                    state.buffer.evict_for_reserved(next_queued);
                    state.queued_bytes = next_queued;
                    if let Some(req) = state.requests.get_mut(&request_id) {
                        req.queued.push(ev);
                    }
                } else {
                    state.buffer.dropped += 1;
                }
            } else {
                state.buffer.dropped += 1;
            }
            None
        }
        "Network.loadingFinished" => {
            let req = state.requests.get_mut(&request_id)?;
            if req.live {
                let url = req.url.clone();
                state.requests.remove(&request_id);
                state.buffer.push(StreamEvent {
                    seq: 0,
                    kind: "finished",
                    request_id,
                    url,
                    timestamp: now_millis(),
                    opcode: None,
                    status: None,
                    status_text: None,
                    payload: None,
                    data_base64: None,
                    truncated: false,
                    error_code: None,
                    error: None,
                });
            } else {
                req.finished = true;
            }
            None
        }
        "Network.loadingFailed" => {
            let req = state.requests.get_mut(&request_id)?;
            let reason = if event
                .params
                .get("canceled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "ERR_ABORTED".to_string()
            } else {
                event
                    .params
                    .get("errorText")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Network.loadingFailed")
                    .to_string()
            };
            if req.live {
                let url = req.url.clone();
                state.requests.remove(&request_id);
                state.buffer.push(StreamEvent {
                    seq: 0,
                    kind: "error",
                    request_id,
                    url,
                    timestamp: now_millis(),
                    opcode: None,
                    status: None,
                    status_text: None,
                    payload: None,
                    data_base64: None,
                    truncated: false,
                    error_code: Some("loading-failed"),
                    error: Some(reason),
                });
            } else {
                req.failure = Some(reason);
            }
            None
        }
        _ => None,
    }
}

fn drain_request_queue(state: &mut SseCaptureInner, queued: &mut Vec<StreamEvent>) {
    for ev in queued.drain(..) {
        state.queued_bytes = state.queued_bytes.saturating_sub(ev.byte_weight());
        state.buffer.push(ev);
    }
}

/// Drain any SSE requests whose `Network.streamResourceContent` arm had not
/// resolved before `stop` was called, preserving queued chunks and surfacing an
/// explicit `stopped-before-arm` error so callers know initial buffered bytes
/// may be missing.
fn flush_pending_sse_requests_on_stop(state: &mut SseCaptureInner) -> usize {
    let mut keys: Vec<String> = state.requests.keys().cloned().collect();
    keys.sort();
    let mut incomplete_arms = 0usize;
    for request_id in keys {
        let Some(mut req) = state.requests.remove(&request_id) else {
            continue;
        };
        if req.live {
            continue;
        }
        incomplete_arms += 1;
        drain_request_queue(state, &mut req.queued);
        if let Some(reason) = req.failure.take() {
            state.buffer.push(StreamEvent {
                seq: 0,
                kind: "error",
                request_id: request_id.clone(),
                url: req.url.clone(),
                timestamp: now_millis(),
                opcode: None,
                status: None,
                status_text: None,
                payload: None,
                data_base64: None,
                truncated: false,
                error_code: Some("loading-failed"),
                error: Some(reason),
            });
        } else {
            state.buffer.push(StreamEvent {
                seq: 0,
                kind: "error",
                request_id: request_id.clone(),
                url: req.url.clone(),
                timestamp: now_millis(),
                opcode: None,
                status: None,
                status_text: None,
                payload: None,
                data_base64: None,
                truncated: false,
                error_code: Some("stopped-before-arm"),
                error: Some(
                    "SSE capture stopped before Network.streamResourceContent completed; initial buffered data may be incomplete"
                        .to_string(),
                ),
            });
            if req.finished {
                state.buffer.push(StreamEvent {
                    seq: 0,
                    kind: "finished",
                    request_id,
                    url: req.url,
                    timestamp: now_millis(),
                    opcode: None,
                    status: None,
                    status_text: None,
                    payload: None,
                    data_base64: None,
                    truncated: false,
                    error_code: None,
                    error: None,
                });
            }
        }
    }
    state.queued_bytes = 0;
    incomplete_arms
}

fn complete_sse_arm(
    state: &mut SseCaptureInner,
    gen: u64,
    request_id: &str,
    url: &str,
    outcome: Result<String, String>,
) {
    if !state.active || state.generation != gen {
        return;
    }
    let Some(mut req) = state.requests.remove(request_id) else {
        return;
    };

    match outcome {
        Ok(buffered_b64) => {
            if !buffered_b64.is_empty() {
                let (kept_b64, text, truncated) =
                    truncate_base64_and_decode(&buffered_b64, MAX_CHUNK_BYTES);
                state.buffer.push(StreamEvent {
                    seq: 0,
                    kind: "chunk",
                    request_id: request_id.to_string(),
                    url: url.to_string(),
                    timestamp: now_millis(),
                    opcode: None,
                    status: None,
                    status_text: None,
                    payload: text,
                    data_base64: Some(kept_b64),
                    truncated,
                    error_code: None,
                    error: None,
                });
            }
            drain_request_queue(state, &mut req.queued);
            if let Some(reason) = req.failure.take() {
                state.buffer.push(StreamEvent {
                    seq: 0,
                    kind: "error",
                    request_id: request_id.to_string(),
                    url: url.to_string(),
                    timestamp: now_millis(),
                    opcode: None,
                    status: None,
                    status_text: None,
                    payload: None,
                    data_base64: None,
                    truncated: false,
                    error_code: Some("loading-failed"),
                    error: Some(reason),
                });
                return;
            }
            if req.finished {
                state.buffer.push(StreamEvent {
                    seq: 0,
                    kind: "finished",
                    request_id: request_id.to_string(),
                    url: url.to_string(),
                    timestamp: now_millis(),
                    opcode: None,
                    status: None,
                    status_text: None,
                    payload: None,
                    data_base64: None,
                    truncated: false,
                    error_code: None,
                    error: None,
                });
                return;
            }
            req.live = true;
            state.requests.insert(request_id.to_string(), req);
        }
        Err(err) => {
            // Deliver any chunks that raced in before arm failure, then surface
            // an explicit arm error so the consumer never sees silent empty output.
            drain_request_queue(state, &mut req.queued);
            state.buffer.push(StreamEvent {
                seq: 0,
                kind: "error",
                request_id: request_id.to_string(),
                url: url.to_string(),
                timestamp: now_millis(),
                opcode: None,
                status: None,
                status_text: None,
                payload: None,
                data_base64: None,
                truncated: false,
                error_code: Some(classify_sse_arm_error(&err)),
                error: Some(err),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cdp_ev(method: &str, params: Value, session_id: Option<&str>) -> CdpEvent {
        CdpEvent {
            method: method.to_string(),
            params,
            session_id: session_id.map(String::from),
            received_at: std::time::Instant::now(),
        }
    }

    #[test]
    fn ws_capture_tracks_frames_filters_url_and_sessions_with_cursor() {
        let mut st = WsCaptureInner {
            active: true,
            patterns: parse_url_patterns(Some("chatgpt.com/ws")),
            allowed_sessions: HashSet::from(["sid-1".to_string()]),
            sockets: HashMap::new(),
            buffer: StreamBuffer::default(),
        };

        // Unrelated session is ignored
        process_ws_event(
            &mut st,
            &cdp_ev(
                "Network.webSocketCreated",
                json!({"requestId":"r0","url":"wss://chatgpt.com/ws/a"}),
                Some("sid-other"),
            ),
        );
        // Non-matching URL is ignored
        process_ws_event(
            &mut st,
            &cdp_ev(
                "Network.webSocketCreated",
                json!({"requestId":"r1","url":"wss://analytics.example/ws"}),
                Some("sid-1"),
            ),
        );
        // Matching socket lifecycle
        process_ws_event(
            &mut st,
            &cdp_ev(
                "Network.webSocketCreated",
                json!({"requestId":"r2","url":"wss://chatgpt.com/ws/live"}),
                Some("sid-1"),
            ),
        );
        process_ws_event(
            &mut st,
            &cdp_ev(
                "Network.webSocketFrameSent",
                json!({"requestId":"r2","response":{"opcode":1,"payloadData":"ping"}}),
                Some("sid-1"),
            ),
        );
        process_ws_event(
            &mut st,
            &cdp_ev(
                "Network.webSocketFrameReceived",
                json!({"requestId":"r2","response":{"opcode":1,"payloadData":"pong"}}),
                Some("sid-1"),
            ),
        );
        process_ws_event(
            &mut st,
            &cdp_ev(
                "Network.webSocketClosed",
                json!({"requestId":"r2"}),
                Some("sid-1"),
            ),
        );

        let page1 = st.buffer.read(Some(1), Some(2), None);
        assert_eq!(page1["events"].as_array().unwrap().len(), 2);
        assert_eq!(page1["events"][0]["kind"], "created");
        assert_eq!(page1["events"][1]["kind"], "sent");
        assert_eq!(page1["events"][1]["payload"], "ping");
        assert_eq!(page1["nextCursor"], 3);

        let page2 = st.buffer.read(Some(3), None, None);
        assert_eq!(page2["events"].as_array().unwrap().len(), 2);
        assert_eq!(page2["events"][0]["kind"], "received");
        assert_eq!(page2["events"][0]["payload"], "pong");
        assert_eq!(page2["events"][1]["kind"], "closed");
        assert_eq!(page2["nextCursor"], 5);
    }

    #[test]
    fn sse_capture_orders_buffered_prefix_before_queued_chunks_and_surfaces_errors() {
        let mut st = SseCaptureInner {
            active: true,
            generation: 1,
            patterns: parse_url_patterns(Some("backend-api/f/conversation")),
            allowed_sessions: HashSet::from(["sid-1".to_string()]),
            requests: HashMap::new(),
            queued_bytes: 0,
            buffer: StreamBuffer::default(),
        };

        // Non-SSE response ignored
        assert!(process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.responseReceived",
                json!({"requestId":"j1","response":{"url":"https://chatgpt.com/backend-api/f/conversation","mimeType":"application/json"}}),
                Some("sid-1"),
            ),
        )
        .is_none());

        // Matching SSE response returns arm target
        let arm = process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.responseReceived",
                json!({"requestId":"s1","response":{"url":"https://chatgpt.com/backend-api/f/conversation","mimeType":"text/event-stream; charset=utf-8"}}),
                Some("sid-1"),
            ),
        );
        assert!(arm.is_some());

        // Chunk arrives while arm is still in flight -> queued
        let second_b64 = base64::engine::general_purpose::STANDARD.encode("data: second\n\n");
        process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.dataReceived",
                json!({"requestId":"s1","data": second_b64}),
                Some("sid-1"),
            ),
        );
        assert_eq!(
            st.buffer.read(None, None, None)["events"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // Arm resolves with buffered prefix -> prefix flushed BEFORE queued chunk
        let first_b64 = base64::engine::general_purpose::STANDARD.encode("data: first\n\n");
        complete_sse_arm(
            &mut st,
            1,
            "s1",
            "https://chatgpt.com/backend-api/f/conversation",
            Ok(first_b64),
        );

        // Live chunk + finish
        let done_b64 = base64::engine::general_purpose::STANDARD.encode("data: [DONE]\n\n");
        process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.dataReceived",
                json!({"requestId":"s1","data": done_b64}),
                Some("sid-1"),
            ),
        );
        process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.loadingFinished",
                json!({"requestId":"s1"}),
                Some("sid-1"),
            ),
        );

        let out = st.buffer.read(Some(1), None, None);
        let evs = out["events"].as_array().unwrap();
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0]["payload"], "data: first\n\n");
        assert_eq!(evs[1]["payload"], "data: second\n\n");
        assert_eq!(evs[2]["payload"], "data: [DONE]\n\n");
        assert_eq!(evs[3]["kind"], "finished");

        // Arm error must emit loud classified error event
        let arm2 = process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.responseReceived",
                json!({"requestId":"s2","response":{"url":"https://chatgpt.com/backend-api/f/conversation","mimeType":"text/event-stream"}}),
                Some("sid-1"),
            ),
        );
        assert!(arm2.is_some());
        complete_sse_arm(
            &mut st,
            1,
            "s2",
            "https://chatgpt.com/backend-api/f/conversation",
            Err("'Network.streamResourceContent' wasn't found".to_string()),
        );
        let out2 = st.buffer.read(Some(5), None, None);
        let evs2 = out2["events"].as_array().unwrap();
        assert_eq!(evs2.len(), 1);
        assert_eq!(evs2[0]["kind"], "error");
        assert_eq!(evs2[0]["errorCode"], "method-not-found");
    }

    #[test]
    fn buffer_eviction_reports_dropped_and_missed() {
        let mut buf = StreamBuffer::with_limits(3, 1024 * 1024);
        for i in 0..5 {
            buf.push(StreamEvent {
                seq: 0,
                kind: "received",
                request_id: "r1".into(),
                url: "wss://example.com".into(),
                timestamp: i,
                opcode: Some(1),
                status: None,
                status_text: None,
                payload: Some(format!("msg-{i}")),
                data_base64: None,
                truncated: false,
                error_code: None,
                error: None,
            });
        }
        let out = buf.read(Some(1), None, None);
        assert_eq!(out["dropped"], 2);
        assert_eq!(out["missed"], 2);
        assert_eq!(out["events"].as_array().unwrap().len(), 3);
        assert_eq!(out["events"][0]["seq"], 3);
    }

    #[test]
    fn buffer_reset_restarts_sequence_without_phantom_missed_count() {
        let mut buf = StreamBuffer::with_limits(10, 1024 * 1024);
        for i in 0..4 {
            buf.push(StreamEvent {
                seq: 0,
                kind: "received",
                request_id: "r1".into(),
                url: "wss://example.com".into(),
                timestamp: i,
                opcode: Some(1),
                status: None,
                status_text: None,
                payload: Some(format!("old-{i}")),
                data_base64: None,
                truncated: false,
                error_code: None,
                error: None,
            });
        }
        buf.reset();
        buf.push(StreamEvent {
            seq: 0,
            kind: "received",
            request_id: "r2".into(),
            url: "wss://example.com".into(),
            timestamp: 10,
            opcode: Some(1),
            status: None,
            status_text: None,
            payload: Some("fresh".into()),
            data_base64: None,
            truncated: false,
            error_code: None,
            error: None,
        });
        let out = buf.read(Some(1), None, None);
        assert_eq!(out["missed"], 0);
        assert_eq!(out["dropped"], 0);
        assert_eq!(out["events"].as_array().unwrap().len(), 1);
        assert_eq!(out["events"][0]["seq"], 1);
        assert_eq!(out["events"][0]["payload"], "fresh");
    }

    #[test]
    fn sse_pre_arm_queue_enforces_shared_byte_budget() {
        let mut st = SseCaptureInner {
            active: true,
            generation: 1,
            patterns: vec![],
            allowed_sessions: HashSet::from(["sid-1".to_string()]),
            requests: HashMap::new(),
            queued_bytes: 0,
            buffer: StreamBuffer::with_limits(100, 1024),
        };
        assert!(process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.responseReceived",
                json!({"requestId":"s1","response":{"url":"https://example.com/sse","mimeType":"text/event-stream"}}),
                Some("sid-1"),
            ),
        )
        .is_some());

        // Each chunk is ~700 bytes (base64 + decoded + url); first fits in 1024 B budget, second exceeds it and is dropped.
        let chunk_b64 = base64::engine::general_purpose::STANDARD.encode("a".repeat(300));
        process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.dataReceived",
                json!({"requestId":"s1","data": chunk_b64}),
                Some("sid-1"),
            ),
        );
        process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.dataReceived",
                json!({"requestId":"s1","data": chunk_b64}),
                Some("sid-1"),
            ),
        );

        assert!(st.queued_bytes <= st.buffer.max_bytes);
        assert_eq!(st.requests.get("s1").unwrap().queued.len(), 1);
        assert_eq!(st.buffer.dropped, 1);
    }

    #[test]
    fn sse_stop_drains_pending_unarmed_requests_and_surfaces_incomplete_arm() {
        let mut st = SseCaptureInner {
            active: true,
            generation: 1,
            patterns: vec![],
            allowed_sessions: HashSet::from(["sid-1".to_string()]),
            requests: HashMap::new(),
            queued_bytes: 0,
            buffer: StreamBuffer::default(),
        };
        assert!(process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.responseReceived",
                json!({"requestId":"s1","response":{"url":"https://example.com/sse","mimeType":"text/event-stream"}}),
                Some("sid-1"),
            ),
        )
        .is_some());
        let chunk_b64 = base64::engine::general_purpose::STANDARD.encode("data: partial\n\n");
        process_sse_event(
            &mut st,
            &cdp_ev(
                "Network.dataReceived",
                json!({"requestId":"s1","data": chunk_b64}),
                Some("sid-1"),
            ),
        );

        let incomplete = flush_pending_sse_requests_on_stop(&mut st);
        assert_eq!(incomplete, 1);
        assert_eq!(st.queued_bytes, 0);
        assert!(st.requests.is_empty());

        let out = st.buffer.read(Some(1), None, None);
        let evs = out["events"].as_array().unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0]["kind"], "chunk");
        assert_eq!(evs[0]["payload"], "data: partial\n\n");
        assert_eq!(evs[1]["kind"], "error");
        assert_eq!(evs[1]["errorCode"], "stopped-before-arm");
    }
}
