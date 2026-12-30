use std::io::Write;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

use super::cdp::client::InspectProxyHandle;
use super::local_auth::{
    header_value, host_authority, is_websocket_upgrade, peek_request_headers, url_authority,
    AccessToken, MAX_HEADER_BYTES,
};

/// Counter for unique attach IDs so concurrent connections don't collide.
static ATTACH_ID: AtomicI64 = AtomicI64::new(-1000);

/// Lightweight HTTP + WebSocket server for `chrome-use inspect`.
///
/// Serves two purposes:
/// - The page link redirects to Chrome's built-in DevTools frontend with `ws=` pointing to this server
/// - WebSocket connections create a dedicated CDP session via `Target.attachToTarget` and proxy
///   CDP messages through the daemon's existing browser-level connection, injecting/stripping
///   `sessionId` so the DevTools frontend sees a page-level view
///
/// The proxy is raw CDP, so both need a secret from the URL. The one in the
/// page URL works once: opening it puts it on the command line of `open` or
/// `xdg-open`, where other OS users can read it. The WebSocket's own secret
/// only ever appears in the redirect.
pub struct InspectServer {
    port: u16,
    ticket: AccessToken,
    _handle: tokio::task::JoinHandle<()>,
}

impl InspectServer {
    /// Start the inspect proxy server.
    ///
    /// - `proxy_handle`: lightweight handle for sending/receiving raw CDP messages
    /// - `target_id`: the CDP target ID of the page to inspect
    /// - `chrome_host_port`: the Chrome debug server address (e.g. "127.0.0.1:9222")
    pub async fn start(
        proxy_handle: InspectProxyHandle,
        target_id: String,
        chrome_host_port: String,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("Failed to bind inspect server: {}", e))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed to get local addr: {}", e))?
            .port();

        let proxy = Arc::new(proxy_handle);
        let ticket = AccessToken::generate()?;
        let gate = Arc::new(Gate {
            ticket: std::sync::Mutex::new(Some(ticket.clone())),
            socket: AccessToken::generate()?,
            chrome_host_port,
            port,
        });

        let handle = tokio::spawn(accept_loop(listener, proxy, target_id, gate));

        Ok(Self {
            port,
            ticket,
            _handle: handle,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The page to open. It works once.
    pub fn url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/?token={}",
            self.port,
            self.ticket.as_str()
        )
    }

    pub fn shutdown(self) {
        self._handle.abort();
    }
}

/// What a request to the proxy is checked against.
struct Gate {
    ticket: std::sync::Mutex<Option<AccessToken>>,
    socket: AccessToken,
    chrome_host_port: String,
    port: u16,
}

#[derive(Debug, PartialEq, Eq)]
enum Route {
    /// Bridge this connection to the page.
    Proxy,
    /// Send the browser to DevTools at this address.
    Redirect(String),
    Refuse(&'static str, &'static str),
}

impl Gate {
    fn route(&self, request: &str) -> Route {
        let forbidden = Route::Refuse(
            "403 Forbidden",
            "This DevTools link is not valid, or was already used. Run `chrome-use inspect` again.",
        );
        let mut line = request.split_whitespace();
        let (method, target) = (line.next(), line.next().unwrap_or("/"));
        if method != Some("GET") {
            return Route::Refuse("404 Not Found", "Not found.");
        }
        // Our own address only: a name that resolves here is DNS rebinding.
        let host = header_value(request, "host").map(host_authority);
        let own = [
            format!("127.0.0.1:{}", self.port),
            format!("localhost:{}", self.port),
        ];
        if !host.is_some_and(|host| own.contains(&host)) {
            return forbidden;
        }

        if let Some(candidate) = target.strip_prefix("/ws/") {
            // The only page with a reason to connect is the DevTools frontend
            // the redirect leads to, which Chrome's debug server hosts.
            let origin_ok = match header_value(request, "origin") {
                Some(origin) => {
                    url_authority(origin) == Some(host_authority(&self.chrome_host_port))
                }
                None => true,
            };
            return if origin_ok && is_websocket_upgrade(request) && self.socket.matches(candidate) {
                Route::Proxy
            } else {
                forbidden
            };
        }

        if let Some(candidate) = target.strip_prefix("/?token=") {
            let mut ticket = self.ticket.lock().unwrap_or_else(|e| e.into_inner());
            if !ticket.as_ref().is_some_and(|t| t.matches(candidate)) {
                return forbidden;
            }
            *ticket = None;
            return Route::Redirect(format!(
                "http://{}/devtools/devtools_app.html?ws=127.0.0.1:{}/ws/{}",
                self.chrome_host_port,
                self.port,
                self.socket.as_str()
            ));
        }
        if target == "/" || target.starts_with("/ws") {
            return forbidden;
        }
        Route::Refuse("404 Not Found", "Not found.")
    }
}

async fn accept_loop(
    listener: TcpListener,
    proxy: Arc<InspectProxyHandle>,
    target_id: String,
    gate: Arc<Gate>,
) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(s) => s,
            Err(_) => continue,
        };

        let proxy = proxy.clone();
        let tid = target_id.clone();
        let gate = gate.clone();

        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream, proxy, tid, &gate).await {
                let _ = writeln!(std::io::stderr(), "[inspect] connection error: {}", e);
            }
        });
    }
}

async fn handle_connection(
    mut stream: tokio::net::TcpStream,
    proxy: Arc<InspectProxyHandle>,
    target_id: String,
    gate: &Gate,
) -> Result<(), String> {
    // Peek at the request to determine routing WITHOUT consuming bytes.
    // This is critical: tokio_tungstenite::accept_async needs to read the full
    // HTTP upgrade request itself, so we must not consume anything for WS paths.
    let mut buf = vec![0u8; MAX_HEADER_BYTES];
    let n = peek_request_headers(&stream, &mut buf).await;
    if n == 0 {
        return Ok(());
    }
    let (status, extra, body) = match gate.route(&String::from_utf8_lossy(&buf[..n])) {
        Route::Proxy => return handle_ws_proxy(stream, proxy, target_id).await,
        Route::Redirect(location) => (
            "302 Found",
            // Neither this answer nor its address belongs in a cache or in
            // another page's Referer.
            format!("Location: {location}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n"),
            String::new(),
        ),
        Route::Refuse(status, reason) => (status, String::new(), reason.to_string()),
    };
    stream
        .read_exact(&mut buf[..n])
        .await
        .map_err(|e| e.to_string())?;
    let resp = format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(resp.as_bytes())
        .await
        .map_err(|e| e.to_string())
}

async fn handle_ws_proxy(
    stream: tokio::net::TcpStream,
    proxy: Arc<InspectProxyHandle>,
    target_id: String,
) -> Result<(), String> {
    let ws_stream = tokio_tungstenite::accept_async(stream)
        .await
        .map_err(|e| format!("WebSocket handshake failed: {}", e))?;

    // Create a dedicated CDP session for this DevTools connection.
    // Each connection gets its own session so domain enablements (DOM.enable, etc.)
    // always trigger fresh initial state dumps from Chrome.
    let attach_id = ATTACH_ID.fetch_sub(1, Ordering::SeqCst);
    let attach_cmd = format!(
        r#"{{"id":{},"method":"Target.attachToTarget","params":{{"targetId":"{}","flatten":true}}}}"#,
        attach_id, target_id
    );

    // Subscribe BEFORE sending so we don't miss the response (tokio broadcast
    // receivers only deliver messages to receivers that already exist).
    let mut raw_rx = proxy.subscribe_raw();

    proxy
        .send_raw(attach_cmd)
        .await
        .map_err(|e| format!("Failed to send attachToTarget: {}", e))?;

    // Wait for the attachToTarget response to extract the session ID
    let session_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Ok(raw_msg) = raw_rx.recv().await {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_msg.text) {
                if val.get("id").and_then(|v| v.as_i64()) == Some(attach_id) {
                    if let Some(sid) = val
                        .get("result")
                        .and_then(|r| r.get("sessionId"))
                        .and_then(|s| s.as_str())
                    {
                        return Ok(sid.to_string());
                    }
                    return Err("attachToTarget failed".to_string());
                }
            }
        }
        Err("raw message channel closed".to_string())
    })
    .await
    .map_err(|_| "Timed out waiting for attachToTarget response".to_string())?
    .map_err(|e| format!("Failed to create DevTools session: {}", e))?;

    let (ws_tx, mut ws_rx) = ws_stream.split();
    let ws_tx = Arc::new(Mutex::new(ws_tx));

    let mut raw_rx = proxy.subscribe_raw();
    let ws_tx_clone = ws_tx.clone();
    let session_id_clone = session_id.clone();

    // Chrome -> DevTools: forward messages matching our session, strip sessionId
    let mut chrome_to_devtools = tokio::spawn(async move {
        loop {
            let raw_msg = match raw_rx.recv().await {
                Ok(msg) => msg,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "[inspect] warning: dropped {} CDP messages (channel lag)",
                        n
                    );
                    continue;
                }
                Err(_) => break,
            };

            if raw_msg.session_id.as_deref() != Some(&session_id_clone) {
                continue;
            }

            let stripped = strip_session_id(&raw_msg.text);

            let mut tx = ws_tx_clone.lock().await;
            if tx.send(Message::Text(stripped)).await.is_err() {
                break;
            }
        }
    });

    // DevTools -> Chrome: inject sessionId and forward
    let proxy_for_send = proxy.clone();
    let session_id_for_send = session_id.clone();
    let mut devtools_to_chrome = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_rx.next().await {
            let text = match msg {
                Message::Text(t) => t,
                Message::Close(_) => break,
                _ => continue,
            };

            let injected = inject_session_id(&text, &session_id_for_send);
            if proxy_for_send.send_raw(injected).await.is_err() {
                break;
            }
        }
    });

    tokio::select! {
        _ = &mut chrome_to_devtools => {
            devtools_to_chrome.abort();
        },
        _ = &mut devtools_to_chrome => {
            chrome_to_devtools.abort();
        },
    }

    // Clean up the CDP session so Chrome doesn't leak attached targets
    let detach_cmd = format!(
        r#"{{"id":{},"method":"Target.detachFromTarget","params":{{"sessionId":"{}"}}}}"#,
        ATTACH_ID.fetch_sub(1, Ordering::SeqCst),
        session_id
    );
    let _ = proxy.send_raw(detach_cmd).await;

    Ok(())
}

fn inject_session_id(json: &str, session_id: &str) -> String {
    if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(json) {
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "sessionId".to_string(),
                serde_json::Value::String(session_id.to_string()),
            );
        }
        serde_json::to_string(&val).unwrap_or_else(|_| json.to_string())
    } else {
        json.to_string()
    }
}

fn strip_session_id(json: &str) -> String {
    if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(json) {
        if let Some(obj) = val.as_object_mut() {
            obj.remove("sessionId");
        }
        serde_json::to_string(&val).unwrap_or_else(|_| json.to_string())
    } else {
        json.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate() -> (Gate, String, String) {
        let gate = Gate {
            ticket: std::sync::Mutex::new(Some(AccessToken::generate().unwrap())),
            socket: AccessToken::generate().unwrap(),
            chrome_host_port: "127.0.0.1:9222".into(),
            port: 5000,
        };
        let ticket = gate.ticket.lock().unwrap().clone().unwrap();
        let (ticket, socket) = (ticket.as_str().into(), gate.socket.as_str().into());
        (gate, ticket, socket)
    }

    fn request(target: &str, headers: &str) -> String {
        format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n{headers}\r\n")
    }

    fn refused(route: Route) -> bool {
        matches!(route, Route::Refuse("403 Forbidden", _))
    }

    #[test]
    fn the_page_link_works_once_and_leads_to_the_socket() {
        let (gate, ticket, socket) = gate();
        assert!(refused(gate.route(&request("/", ""))));
        assert!(refused(
            gate.route(&request(&format!("/?token={socket}"), ""))
        ));
        let link = request(&format!("/?token={ticket}"), "");
        assert_eq!(
            gate.route(&link),
            Route::Redirect(format!(
                "http://127.0.0.1:9222/devtools/devtools_app.html?ws=127.0.0.1:5000/ws/{socket}"
            ))
        );
        assert!(refused(gate.route(&link)));
    }

    #[test]
    fn the_raw_socket_needs_its_secret_and_the_devtools_origin() {
        let (gate, ticket, socket) = gate();
        let up = "Upgrade: websocket\r\n";
        let devtools = format!("{up}Origin: http://127.0.0.1:9222\r\n");
        let path = format!("/ws/{socket}");
        assert_eq!(gate.route(&request(&path, up)), Route::Proxy);
        assert_eq!(gate.route(&request(&path, &devtools)), Route::Proxy);
        for target in ["/ws", "/ws/", &format!("/ws/{ticket}")] {
            assert!(refused(gate.route(&request(target, &devtools))), "{target}");
        }
        for origin in ["https://evil.example", "http://localhost:3000", "null"] {
            let headers = format!("{up}Origin: {origin}\r\n");
            assert!(refused(gate.route(&request(&path, &headers))), "{origin}");
        }
        let rebinding = request(&path, &devtools).replace("127.0.0.1:5000", "evil.example:5000");
        assert!(refused(gate.route(&rebinding)));
    }

    #[test]
    fn test_inject_session_id() {
        let input = r#"{"id":1,"method":"DOM.getDocument"}"#;
        let result = inject_session_id(input, "abc123");
        let parsed: serde_json::Value = serde_json::from_str(&result).expect("valid JSON");
        assert_eq!(parsed["sessionId"], "abc123");
        assert_eq!(parsed["method"], "DOM.getDocument");
        assert_eq!(parsed["id"], 1);
    }

    #[test]
    fn test_inject_session_id_empty_object() {
        let result = inject_session_id("{}", "abc");
        let parsed: serde_json::Value = serde_json::from_str(&result).expect("valid JSON");
        assert_eq!(parsed["sessionId"], "abc");
    }

    #[test]
    fn test_strip_session_id() {
        let input = r#"{"id":1,"result":{},"sessionId":"abc123"}"#;
        let result = strip_session_id(input);
        let parsed: serde_json::Value = serde_json::from_str(&result).expect("valid JSON");
        assert!(parsed.get("sessionId").is_none());
        assert_eq!(parsed["id"], 1);
    }

    #[test]
    fn test_inject_then_strip_roundtrip() {
        let input = r#"{"id":42,"method":"Runtime.evaluate"}"#;
        let injected = inject_session_id(input, "sess1");
        let stripped = strip_session_id(&injected);
        let original: serde_json::Value = serde_json::from_str(input).unwrap();
        let result: serde_json::Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(original, result);
    }
}
