use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch, Mutex, Notify, RwLock};
use tokio_tungstenite::tungstenite::Message;

use crate::native::cdp::client::CdpClient;
use crate::native::local_auth::{
    header_value, is_websocket_upgrade, peek_request_headers, split_target, AccessToken,
    MAX_HEADER_BYTES,
};

use super::http::{handle_http_request, write_unauthorized};
use super::{is_allowed_origin, timestamp_ms};

#[allow(clippy::too_many_arguments)]
pub(super) async fn accept_loop(
    listener: TcpListener,
    frame_tx: broadcast::Sender<String>,
    client_count: Arc<Mutex<usize>>,
    client_slot: Arc<RwLock<Option<Arc<CdpClient>>>>,
    client_notify: Arc<Notify>,
    screencasting: Arc<Mutex<bool>>,
    cdp_session_id: Arc<RwLock<Option<String>>>,
    viewport_width: Arc<Mutex<u32>>,
    viewport_height: Arc<Mutex<u32>>,
    last_tabs: Arc<RwLock<Vec<Value>>>,
    last_engine: Arc<RwLock<String>>,
    last_frame: Arc<RwLock<Option<String>>>,
    recording: Arc<Mutex<bool>>,
    mut shutdown_rx: watch::Receiver<bool>,
    session_name: String,
    token: Arc<AccessToken>,
) {
    let session_name: Arc<str> = Arc::from(session_name);
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accept_result = listener.accept() => {
                let Ok((stream, addr)) = accept_result else {
                    break;
                };
                let frame_tx = frame_tx.clone();
                let client_count = client_count.clone();
                let client_slot = client_slot.clone();
                let client_notify = client_notify.clone();
                let screencasting = screencasting.clone();
                let cdp_session_id = cdp_session_id.clone();
                let vw = viewport_width.clone();
                let vh = viewport_height.clone();
                let lt = last_tabs.clone();
                let le = last_engine.clone();
                let lf = last_frame.clone();
                let rec = recording.clone();
                let shutdown_rx = shutdown_rx.clone();
                let sn = session_name.clone();
                let token = token.clone();

                tokio::spawn(async move {
                    handle_connection(
                        stream,
                        addr,
                        frame_tx,
                        client_count,
                        client_slot,
                        client_notify,
                        screencasting,
                        cdp_session_id,
                        vw,
                        vh,
                        lt,
                        le,
                        lf,
                        rec,
                        shutdown_rx,
                        sn,
                        token,
                    )
                    .await;
                });
            }
        }
    }
}

/// Peek at the TCP stream to dispatch between WebSocket upgrade and plain HTTP.
#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    stream: tokio::net::TcpStream,
    addr: SocketAddr,
    frame_tx: broadcast::Sender<String>,
    client_count: Arc<Mutex<usize>>,
    client_slot: Arc<RwLock<Option<Arc<CdpClient>>>>,
    client_notify: Arc<Notify>,
    screencasting: Arc<Mutex<bool>>,
    cdp_session_id: Arc<RwLock<Option<String>>>,
    viewport_width: Arc<Mutex<u32>>,
    viewport_height: Arc<Mutex<u32>>,
    last_tabs: Arc<RwLock<Vec<Value>>>,
    last_engine: Arc<RwLock<String>>,
    last_frame: Arc<RwLock<Option<String>>>,
    recording: Arc<Mutex<bool>>,
    shutdown_rx: watch::Receiver<bool>,
    session_name: Arc<str>,
    token: Arc<AccessToken>,
) {
    let mut stream = stream;
    let mut buf = vec![0u8; MAX_HEADER_BYTES];
    let n = peek_request_headers(&stream, &mut buf).await;
    if n == 0 {
        return;
    }
    let request = String::from_utf8_lossy(&buf[..n]);

    if is_websocket_upgrade(&request) {
        let target = request.split_whitespace().nth(1).unwrap_or("/");
        let (_, query) = split_target(target);
        // A page from elsewhere is turned away for its origin in the handshake.
        if is_allowed_origin(header_value(&request, "origin"))
            && !token.authorizes(header_value(&request, "authorization"), query)
        {
            // Consume the request, or closing would reset the connection
            // before the client has read the answer.
            use tokio::io::AsyncReadExt;
            let _ = stream.read_exact(&mut buf[..n]).await;
            write_unauthorized(&mut stream).await;
            return;
        }
        handle_ws_client(
            stream,
            addr,
            frame_tx,
            client_count,
            client_slot,
            client_notify,
            screencasting,
            cdp_session_id,
            viewport_width,
            viewport_height,
            last_tabs,
            last_engine,
            last_frame,
            recording,
            shutdown_rx,
        )
        .await;
    } else {
        handle_http_request(
            stream,
            &buf[..n],
            &last_tabs,
            &last_engine,
            &session_name,
            &token,
        )
        .await;
    }
}

#[allow(clippy::result_large_err, clippy::too_many_arguments)]
async fn handle_ws_client(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    _addr: SocketAddr,
    frame_tx: broadcast::Sender<String>,
    client_count: Arc<Mutex<usize>>,
    client_slot: Arc<RwLock<Option<Arc<CdpClient>>>>,
    client_notify: Arc<Notify>,
    screencasting: Arc<Mutex<bool>>,
    cdp_session_id: Arc<RwLock<Option<String>>>,
    viewport_width: Arc<Mutex<u32>>,
    viewport_height: Arc<Mutex<u32>>,
    last_tabs: Arc<RwLock<Vec<Value>>>,
    last_engine: Arc<RwLock<String>>,
    last_frame: Arc<RwLock<Option<String>>>,
    recording: Arc<Mutex<bool>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let callback =
        |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
         resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
            let origin = req
                .headers()
                .get("origin")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            if !is_allowed_origin(origin.as_deref()) {
                let mut reject =
                    tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(Some(
                        "Origin not allowed".to_string(),
                    ));
                *reject.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                return Err(reject);
            }
            Ok(resp)
        };

    let ws_stream = match tokio_tungstenite::accept_hdr_async(stream, callback).await {
        Ok(ws) => ws,
        Err(_) => return,
    };

    {
        let mut count = client_count.lock().await;
        *count += 1;
    }

    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    // Snapshot the subscription and its initial messages together. A slow
    // viewer must never hold the browser or cache locks during socket I/O.
    let (mut frame_rx, status, tabs, cached, snapshot_client) = {
        let guard = client_slot.read().await;
        // Subscribe to the same browser we report below. A previous browser
        // could have sent frames during the WebSocket handshake.
        let frame_rx = frame_tx.subscribe();
        let connected = guard.is_some();
        let sc = *screencasting.lock().await;
        let vw = *viewport_width.lock().await;
        let vh = *viewport_height.lock().await;
        let eng = last_engine.read().await.clone();
        let rec = *recording.lock().await;
        let status = json!({
            "type": "status",
            "connected": connected,
            "screencasting": sc,
            "viewportWidth": vw,
            "viewportHeight": vh,
            "engine": eng,
            "recording": rec,
        });
        let tabs = last_tabs.read().await.clone();
        let cached = last_frame.read().await.clone();
        (
            frame_rx,
            status,
            tabs,
            cached,
            guard.as_ref().map(Arc::downgrade),
        )
    };

    client_notify.notify_one();
    let _ = ws_tx.send(Message::Text(status.to_string())).await;
    if !tabs.is_empty() {
        let tabs_msg = json!({
            "type": "tabs",
            "tabs": tabs,
            "timestamp": timestamp_ms(),
        });
        let _ = ws_tx.send(Message::Text(tabs_msg.to_string())).await;
    }
    if let Some(cached) = cached {
        let _ = ws_tx.send(Message::Text(cached)).await;
    }

    // A stalled initial write may have outlived the browser it described.
    // Reject queued input in that case. No slot lock is held across socket I/O.
    let snapshot_current = {
        let current = client_slot.read().await;
        match (&snapshot_client, current.as_ref()) {
            (None, None) => true,
            (Some(old), Some(now)) => old.ptr_eq(&Arc::downgrade(now)),
            _ => false,
        }
    };
    loop {
        if !snapshot_current {
            let _ = ws_tx.send(Message::Close(None)).await;
            break;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
            }
            frame = frame_rx.recv() => {
                match frame {
                    Ok(data) => {
                        if ws_tx.send(Message::Text(data)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let guard = client_slot.read().await;
                        if let Some(ref client) = *guard {
                            let sid = cdp_session_id.read().await;
                            handle_client_message(&text, client.as_ref(), sid.as_deref()).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }

    {
        let mut count = client_count.lock().await;
        *count = count.saturating_sub(1);
    }

    client_notify.notify_one();
}

async fn handle_client_message(msg: &str, client: &CdpClient, session_id: Option<&str>) {
    let parsed: Value = match serde_json::from_str(msg) {
        Ok(v) => v,
        Err(_) => return,
    };

    let msg_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match msg_type {
        "input_mouse" => {
            let _ = client
                .send_command(
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": parsed.get("eventType").and_then(|v| v.as_str()).unwrap_or("mouseMoved"),
                        "x": parsed.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "y": parsed.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "button": parsed.get("button").and_then(|v| v.as_str()).unwrap_or("none"),
                        "clickCount": parsed.get("clickCount").and_then(|v| v.as_i64()).unwrap_or(0),
                        "deltaX": parsed.get("deltaX").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "deltaY": parsed.get("deltaY").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "modifiers": parsed.get("modifiers").and_then(|v| v.as_i64()).unwrap_or(0),
                    })),
                    session_id,
                )
                .await;
        }
        "input_keyboard" => {
            let _ = client
                .send_command(
                    "Input.dispatchKeyEvent",
                    Some(json!({
                        "type": parsed.get("eventType").and_then(|v| v.as_str()).unwrap_or("keyDown"),
                        "key": parsed.get("key"),
                        "code": parsed.get("code"),
                        "text": parsed.get("text"),
                        "windowsVirtualKeyCode": parsed.get("windowsVirtualKeyCode").and_then(|v| v.as_i64()).unwrap_or(0),
                        "modifiers": parsed.get("modifiers").and_then(|v| v.as_i64()).unwrap_or(0),
                    })),
                    session_id,
                )
                .await;
        }
        "input_touch" => {
            let _ = client
                .send_command(
                    "Input.dispatchTouchEvent",
                    Some(json!({
                        "type": parsed.get("eventType").and_then(|v| v.as_str()).unwrap_or("touchStart"),
                        "touchPoints": parsed.get("touchPoints").unwrap_or(&json!([])),
                        "modifiers": parsed.get("modifiers").and_then(|v| v.as_i64()).unwrap_or(0),
                    })),
                    session_id,
                )
                .await;
        }
        "status" => {}
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stalled_initial_frame_does_not_block_browser_replacement() {
        // The status fits, but the cached frame cannot drain until we read it.
        let (viewer, socket) = tokio::io::duplex(512);
        let slot = Arc::new(RwLock::new(None));
        let tabs = Arc::new(RwLock::new(Vec::new()));
        let cached = Arc::new(RwLock::new(Some("x".repeat(4096))));
        let (_shutdown, rx) = watch::channel(false);
        let task = tokio::spawn(handle_ws_client(
            socket,
            "127.0.0.1:1".parse().unwrap(),
            broadcast::channel(4).0,
            Arc::new(Mutex::new(0)),
            slot.clone(),
            Arc::new(Notify::new()),
            Arc::new(Mutex::new(false)),
            Arc::new(RwLock::new(None)),
            Arc::new(Mutex::new(800)),
            Arc::new(Mutex::new(600)),
            tabs.clone(),
            Arc::new(RwLock::new("chrome".into())),
            cached.clone(),
            Arc::new(Mutex::new(false)),
            rx,
        ));
        let (mut viewer, _) = tokio_tungstenite::client_async("ws://localhost/", viewer)
            .await
            .unwrap();
        let status = viewer.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&status).unwrap()["type"],
            "status"
        );
        assert!(!task.is_finished());
        assert!(
            slot.try_write().is_ok(),
            "a stalled viewer holds the browser slot"
        );
        assert!(tabs.try_write().is_ok());
        assert!(cached.try_write().is_ok());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (client, _peer) = tokio::join!(CdpClient::connect(&url), async {
            tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap()
        });
        *slot.write().await = Some(Arc::new(client.unwrap()));
        // Input buffered while the initial image drains belongs to the old view.
        viewer
            .send(Message::Text(r#"{"type":"input_mouse"}"#.into()))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            assert!(viewer.next().await.unwrap().unwrap().is_text());
            assert!(viewer.next().await.unwrap().unwrap().is_close());
            task.await.unwrap();
        })
        .await
        .unwrap();
    }
}
