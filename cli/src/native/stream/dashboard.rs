use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use crate::connection::get_socket_dir;

use super::chat::{chat_status_json, handle_chat_request, handle_models_request};
use super::discovery::{discover_sessions, session_on_port};
use super::http::{serve_embedded_file, write_unauthorized};
use crate::native::local_auth::{
    dashboard_token_path, header_value, host_authority, is_websocket_upgrade, peek_request_headers,
    session_token_path, split_target, url_authority, AccessToken, MAX_HEADER_BYTES,
};
use crate::validation::{is_valid_session_name, session_name_error};

/// Dashboard same-origin proxy endpoints for session metadata and streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionProxyEndpoint {
    Tabs,
    Status,
    Stream,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DashboardProxyError {
    status: &'static str,
    message: String,
}

impl DashboardProxyError {
    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: "404 Not Found",
            message: message.into(),
        }
    }

    fn bad_gateway(message: impl Into<String>) -> Self {
        Self {
            status: "502 Bad Gateway",
            message: message.into(),
        }
    }
}

const PROXY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const PROXY_MAX_RESPONSE_SIZE: u64 = 16 * 1024 * 1024;

fn build_json_error_body(error: &str) -> String {
    let escaped = serde_json::to_string(error).unwrap_or_else(|_| format!("\"{}\"", error));
    format!(r#"{{"success":false,"error":{escaped}}}"#)
}

/// No CORS headers on any answer: only the dashboard's own pages may read them.
async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(body).await;
}

async fn write_json_error_response(
    stream: &mut tokio::net::TcpStream,
    status: &'static str,
    error: &str,
) {
    let body = build_json_error_body(error);
    write_http_response(
        stream,
        status,
        "application/json; charset=utf-8",
        body.as_bytes(),
    )
    .await;
}

fn parse_request_method_and_path(request: &str) -> (&str, &str) {
    let first_line = request.lines().next().unwrap_or("");
    let method = first_line.split_whitespace().next().unwrap_or("GET");
    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
    (method, path)
}

/// Hostnames that always reach the dashboard: loopback names a remote page
/// cannot make its own.
fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h == "localhost"
        || h.ends_with(".localhost")
        || h == "::1"
        || h.parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The request's Host, without port, is loopback or explicitly allowed via
/// `AGENT_BROWSER_DASHBOARD_ALLOWED_HOSTS` (comma-separated exact hostnames,
/// for a reverse proxy such as a Coder workspace). A missing Host is refused.
fn host_allowed(request: &str, allowed: &str) -> bool {
    let Some(host) = header_value(request, "host").map(host_authority) else {
        return false;
    };
    let name = host_without_port(&host);
    is_loopback_host(&name) || is_listed_host(&name, allowed)
}

fn is_listed_host(name: &str, allowed: &str) -> bool {
    allowed
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .any(|h| !h.is_empty() && h == name)
}

fn host_without_port(host: &str) -> String {
    if let Some(end) = host.rfind(']') {
        return host[..=end].to_string();
    }
    match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name.to_string(),
        _ => host.to_string(),
    }
}

/// Whether the page that sent the request, if a page did, is the dashboard's
/// own. `Origin` decides, or `Referer` when there is none; either has to name
/// the request's Host. A reverse proxy may rewrite Host and leave Origin
/// alone, so a hostname the user listed for it passes as well.
///
/// No metadata at all means no browser page, or one hiding where it comes
/// from; the token settles that case.
fn is_own_origin(request: &str, allowed: &str) -> bool {
    let source = match header_value(request, "origin") {
        Some(origin) => origin,
        None => match header_value(request, "referer") {
            Some(referer) => referer,
            None => return true,
        },
    };
    let Some(authority) = url_authority(source) else {
        return false;
    };
    header_value(request, "host").map(host_authority).as_ref() == Some(&authority)
        || is_listed_host(&host_without_port(&authority), allowed)
}

/// Parse a dashboard route of the form `/api/session/<port>/<endpoint>`.
fn parse_session_proxy_route(path: &str) -> Result<(u16, SessionProxyEndpoint), &'static str> {
    if !path.starts_with("/api/session/") {
        return Err("Invalid session proxy route.");
    }

    let mut parts = path.split('/');
    if parts.next() != Some("") || parts.next() != Some("api") || parts.next() != Some("session") {
        return Err("Invalid session proxy route.");
    }

    let port_str = parts.next().ok_or("Missing session proxy port.")?;
    if port_str.is_empty() {
        return Err("Missing session proxy port.");
    }

    let endpoint = match parts.next().ok_or("Missing session proxy endpoint.")? {
        "tabs" => SessionProxyEndpoint::Tabs,
        "status" => SessionProxyEndpoint::Status,
        "stream" => SessionProxyEndpoint::Stream,
        _ => return Err("Unknown session proxy endpoint."),
    };

    if parts.next().is_some() {
        return Err("Unexpected path segments in session proxy route.");
    }

    let port = port_str
        .parse::<u16>()
        .map_err(|_| "Session proxy port must be a valid TCP port.")?;
    if port == 0 {
        return Err("Session proxy port must be a valid TCP port.");
    }

    Ok((port, endpoint))
}

/// The token of the live session on this port, to present on the caller's
/// behalf. `None` inside for a daemon from before tokens, which asks for none.
fn active_session_token(port: u16) -> Result<Option<AccessToken>, DashboardProxyError> {
    let session = session_on_port(port).ok_or_else(|| {
        DashboardProxyError::not_found(format!("No active session is listening on port {port}."))
    })?;
    Ok(AccessToken::read(&session_token_path(
        &get_socket_dir(),
        &session,
    )))
}

fn split_http_response(response: &[u8]) -> Result<(&[u8], &[u8]), String> {
    if let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") {
        let body_start = header_end + 4;
        return Ok((&response[..header_end], &response[body_start..]));
    }

    if let Some(header_end) = response.windows(2).position(|window| window == b"\n\n") {
        let body_start = header_end + 2;
        return Ok((&response[..header_end], &response[body_start..]));
    }

    Err("Upstream response was missing an HTTP header terminator.".to_string())
}

fn parse_upstream_http_response(response: &[u8]) -> Result<(String, String, Vec<u8>), String> {
    let (header_bytes, body) = split_http_response(response)?;
    let header_str = std::str::from_utf8(header_bytes)
        .map_err(|e| format!("Upstream response headers were not valid UTF-8: {e}"))?;

    let mut lines = header_str.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| "Upstream response was missing a status line.".to_string())?;
    let status = status_line
        .split_once(' ')
        .map(|(_, status)| status.trim().to_string())
        .filter(|status| !status.is_empty())
        .ok_or_else(|| "Upstream response status line was malformed.".to_string())?;
    let content_type = lines
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-type") {
                Some(value.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "application/json; charset=utf-8".to_string());

    Ok((status, content_type, body.to_vec()))
}

/// Proxy dashboard-origin HTTP requests for session tabs or status to the loopback session server.
async fn proxy_session_http_route(
    port: u16,
    endpoint: SessionProxyEndpoint,
) -> Result<(String, String, Vec<u8>), DashboardProxyError> {
    debug_assert!(matches!(
        endpoint,
        SessionProxyEndpoint::Tabs | SessionProxyEndpoint::Status
    ));

    let authorization = match active_session_token(port)? {
        Some(token) => format!("Authorization: Bearer {}\r\n", token.as_str()),
        None => String::new(),
    };

    let upstream_path = match endpoint {
        SessionProxyEndpoint::Tabs => "/api/tabs",
        SessionProxyEndpoint::Status => "/api/status",
        SessionProxyEndpoint::Stream => unreachable!("stream routes use the WebSocket proxy"),
    };
    let request = format!(
        "GET {upstream_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{authorization}Connection: close\r\n\r\n"
    );

    tokio::time::timeout(PROXY_TIMEOUT, async {
        let mut upstream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| {
                DashboardProxyError::bad_gateway(format!(
                    "Failed to connect to session {port}: {e}"
                ))
            })?;
        upstream.write_all(request.as_bytes()).await.map_err(|e| {
            DashboardProxyError::bad_gateway(format!(
                "Failed to proxy request to session {port}: {e}"
            ))
        })?;

        let mut response = Vec::new();
        (&mut upstream)
            .take(PROXY_MAX_RESPONSE_SIZE + 1)
            .read_to_end(&mut response)
            .await
            .map_err(|e| {
                DashboardProxyError::bad_gateway(format!(
                    "Failed to read session {port} response: {e}"
                ))
            })?;
        if response.len() as u64 > PROXY_MAX_RESPONSE_SIZE {
            return Err(DashboardProxyError::bad_gateway(format!(
                "Session {port} response exceeded {PROXY_MAX_RESPONSE_SIZE} bytes."
            )));
        }

        parse_upstream_http_response(&response).map_err(DashboardProxyError::bad_gateway)
    })
    .await
    .map_err(|_| {
        DashboardProxyError::bad_gateway(format!(
            "Session {port} proxy request timed out after {}s.",
            PROXY_TIMEOUT.as_secs()
        ))
    })?
}

/// Bridge a dashboard-origin WebSocket upgrade to the loopback session stream.
async fn proxy_session_stream(
    mut stream: tokio::net::TcpStream,
    port: u16,
    token: Option<AccessToken>,
) {
    let mut upstream_url = format!("ws://127.0.0.1:{port}/");
    if let Some(token) = token {
        upstream_url.push_str("?token=");
        upstream_url.push_str(token.as_str());
    }
    let (upstream_ws, _) = match tokio_tungstenite::connect_async(&upstream_url).await {
        Ok(ws) => ws,
        Err(error) => {
            write_json_error_response(
                &mut stream,
                "502 Bad Gateway",
                &format!("Failed to connect to session {port}: {error}"),
            )
            .await;
            return;
        }
    };
    let client_ws = match tokio_tungstenite::accept_async(stream).await {
        Ok(ws) => ws,
        Err(_) => return,
    };

    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut upstream_tx, mut upstream_rx) = upstream_ws.split();

    loop {
        tokio::select! {
            message = client_rx.next() => {
                match message {
                    Some(Ok(message)) => {
                        let is_close = matches!(message, Message::Close(_));
                        if upstream_tx.send(message).await.is_err() {
                            break;
                        }
                        if is_close {
                            break;
                        }
                    }
                    Some(Err(_)) | None => {
                        let _ = upstream_tx.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            message = upstream_rx.next() => {
                match message {
                    Some(Ok(message)) => {
                        let is_close = matches!(message, Message::Close(_));
                        if client_tx.send(message).await.is_err() {
                            break;
                        }
                        if is_close {
                            break;
                        }
                    }
                    Some(Err(_)) | None => {
                        let _ = client_tx.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
        }
    }
}

pub async fn run_dashboard_server(port: u16) {
    let addr = format!("127.0.0.1:{}", port);
    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Failed to bind dashboard server on {}: {}", addr, e);
            return;
        }
    };

    // After the bind, so a second server that lost the port does not replace
    // the running one's token. `dashboard start` waits for this file.
    let token_path = dashboard_token_path(&get_socket_dir());
    let token = match AccessToken::generate().and_then(|token| {
        token
            .write(&token_path)
            .map(|()| token)
            .map_err(|e| e.to_string())
    }) {
        Ok(token) => std::sync::Arc::new(token),
        Err(e) => {
            eprintln!("Failed to write {}: {}", token_path.display(), e);
            return;
        }
    };

    loop {
        let Ok((stream, _addr)) = listener.accept().await else {
            break;
        };
        let token = token.clone();
        tokio::spawn(async move {
            handle_dashboard_connection(stream, &token).await;
        });
    }
}

async fn handle_dashboard_connection(mut stream: tokio::net::TcpStream, token: &AccessToken) {
    let mut buf = vec![0u8; MAX_HEADER_BYTES];
    let n = peek_request_headers(&stream, &mut buf).await;
    if n == 0 {
        return;
    }
    let request = String::from_utf8_lossy(&buf[..n]).to_string();
    let (method, target) = parse_request_method_and_path(&request);
    let (path, query) = split_target(target);
    let upgrade = path.starts_with("/api/session/")
        && path.ends_with("/stream")
        && is_websocket_upgrade(&request);
    let allowed = std::env::var("AGENT_BROWSER_DASHBOARD_ALLOWED_HOSTS").unwrap_or_default();

    // An upgrade is left unread for the WebSocket handshake; anything else is
    // consumed here, so what was checked is what gets served.
    if !upgrade && stream.read_exact(&mut buf[..n]).await.is_err() {
        return;
    }

    let refused = if !host_allowed(&request, &allowed) {
        // DNS rebinding: a web page whose own hostname resolves to 127.0.0.1
        // sends `Host: evil.example` and a matching Origin, so "Origin equals
        // Host" passes and the page could watch and drive the user's real
        // Chrome. Only loopback names, or hosts the user explicitly allowed
        // for a reverse proxy, may talk to the dashboard at all.
        Some(
            "Host is not a loopback name. To reach the dashboard through a reverse proxy, \
             list its hostname in AGENT_BROWSER_DASHBOARD_ALLOWED_HOSTS.",
        )
    } else if path.starts_with("/api/") && !is_own_origin(&request, &allowed) {
        Some("Origin or Referer does not match Host header.")
    } else {
        None
    };
    // A preflight cannot carry the token, and its answer grants nothing.
    let authorized = !path.starts_with("/api/")
        || method == "OPTIONS"
        || token.authorizes(
            header_value(&request, "authorization"),
            query.filter(|_| upgrade),
        );
    if refused.is_some() || !authorized {
        // Closing with the request unread would reset the connection before
        // the client has the answer.
        if upgrade {
            let _ = stream.read_exact(&mut buf[..n]).await;
        }
        match refused {
            Some(reason) => write_json_error_response(&mut stream, "403 Forbidden", reason).await,
            None => write_unauthorized(&mut stream).await,
        }
        return;
    }

    if method == "OPTIONS" {
        let response = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(response.as_bytes()).await;
        return;
    }

    if path.starts_with("/api/session/") {
        let (port, endpoint) = match parse_session_proxy_route(path) {
            Ok(route) => route,
            Err(error) => {
                write_json_error_response(&mut stream, "400 Bad Request", error).await;
                return;
            }
        };
        if method != "GET" {
            write_json_error_response(
                &mut stream,
                "400 Bad Request",
                "Session proxy routes only support GET requests.",
            )
            .await;
            return;
        }
        let result = match endpoint {
            SessionProxyEndpoint::Stream if upgrade => match active_session_token(port) {
                Ok(session_token) => {
                    proxy_session_stream(stream, port, session_token).await;
                    return;
                }
                Err(error) => {
                    let _ = stream.read_exact(&mut buf[..n]).await;
                    Err(error)
                }
            },
            SessionProxyEndpoint::Stream => {
                write_json_error_response(
                    &mut stream,
                    "400 Bad Request",
                    "Session stream proxy requires a WebSocket upgrade request.",
                )
                .await;
                return;
            }
            SessionProxyEndpoint::Tabs | SessionProxyEndpoint::Status => {
                proxy_session_http_route(port, endpoint).await
            }
        };
        match result {
            Ok((status, content_type, body)) => {
                write_http_response(&mut stream, &status, &content_type, &body).await;
            }
            Err(error) => {
                write_json_error_response(&mut stream, error.status, &error.message).await;
            }
        }
        return;
    }

    if method == "POST" && path == "/api/chat" {
        let body_str = read_post_body(&mut stream, &buf, n).await;
        handle_chat_request(&mut stream, &body_str).await;
        return;
    }

    if method == "GET" && path == "/api/models" {
        handle_models_request(&mut stream).await;
        return;
    }

    if method == "POST" && (path == "/api/sessions" || path == "/api/exec" || path == "/api/kill") {
        let body_str = read_post_body(&mut stream, &buf, n).await;
        let result = if path == "/api/exec" {
            exec_cli(&body_str).await
        } else if path == "/api/kill" {
            kill_session(&body_str).await
        } else {
            spawn_session(&body_str).await
        };
        let (status, resp_body) = match result {
            Ok(msg) => ("200 OK", msg),
            Err(e) => ("400 Bad Request", build_json_error_body(&e)),
        };
        write_http_response(
            &mut stream,
            status,
            "application/json; charset=utf-8",
            resp_body.as_bytes(),
        )
        .await;
        return;
    }

    let (status, content_type, body): (&str, &str, Vec<u8>) = if path == "/api/sessions" {
        (
            "200 OK",
            "application/json; charset=utf-8",
            discover_sessions().into_bytes(),
        )
    } else if path == "/api/chat/status" {
        (
            "200 OK",
            "application/json; charset=utf-8",
            chat_status_json().into_bytes(),
        )
    } else {
        serve_embedded_file(path)
    };

    write_http_response(&mut stream, status, content_type, &body).await;
}

async fn read_post_body(stream: &mut tokio::net::TcpStream, initial: &[u8], n: usize) -> String {
    let header_end = initial[..n]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .or_else(|| {
            initial[..n]
                .windows(2)
                .position(|w| w == b"\n\n")
                .map(|p| p + 2)
        });
    let Some(header_end) = header_end else {
        return String::new();
    };

    let header_str = String::from_utf8_lossy(&initial[..header_end]);
    let content_length: usize = header_value(&header_str, "content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    if content_length == 0 {
        return String::new();
    }

    let read_body = &initial[header_end..n];
    let already_read = read_body.len().min(content_length);

    let mut body = Vec::with_capacity(content_length);
    body.extend_from_slice(&read_body[..already_read]);

    let remaining = content_length - already_read;
    if remaining > 0 {
        let mut rest = vec![0u8; remaining];
        if stream.read_exact(&mut rest).await.is_ok() {
            body.extend_from_slice(&rest);
        }
    }

    String::from_utf8(body).unwrap_or_default()
}

async fn exec_cli(body: &str) -> Result<String, String> {
    let parsed: Value = serde_json::from_str(body).map_err(|e| format!("Invalid JSON: {}", e))?;
    let args: Vec<String> = parsed
        .get("args")
        .and_then(|v| v.as_array())
        .ok_or("Missing \"args\" array")?
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.to_string()))
        .collect();

    if args.is_empty() {
        return Err("Empty args array".to_string());
    }

    let exe = std::env::current_exe().map_err(|e| format!("Cannot resolve executable: {}", e))?;

    let mut cmd = tokio::process::Command::new(&exe);
    cmd.args(&args)
        .arg("--json")
        .env_remove("AGENT_BROWSER_DASHBOARD")
        .env_remove("AGENT_BROWSER_DASHBOARD_PORT")
        .env_remove("AGENT_BROWSER_STREAM_PORT");

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("Failed to execute: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    Ok(json!({
        "success": output.status.success(),
        "exit_code": output.status.code(),
        "stdout": stdout,
        "stderr": stderr,
    })
    .to_string())
}

/// The name becomes part of file paths and an argument of the CLI.
fn check_session_name(session: &str) -> Result<(), String> {
    if session.is_empty() || session.len() > 64 {
        return Err("Session name must be 1-64 characters".to_string());
    }
    if !is_valid_session_name(session) || session.starts_with('-') {
        return Err(session_name_error(session));
    }
    Ok(())
}

async fn kill_session(body: &str) -> Result<String, String> {
    let parsed: Value = serde_json::from_str(body).map_err(|e| format!("Invalid JSON: {}", e))?;
    let session = parsed
        .get("session")
        .and_then(|v| v.as_str())
        .ok_or("Missing \"session\" field")?;

    check_session_name(session)?;

    let dir = get_socket_dir();
    let pid_path = dir.join(format!("{}.pid", session));

    let pid_str = std::fs::read_to_string(&pid_path)
        .map_err(|_| format!("No PID file for session '{}'", session))?;
    let pid: u32 = pid_str
        .trim()
        .parse()
        .map_err(|_| format!("Invalid PID in file: {}", pid_str.trim()))?;

    #[cfg(unix)]
    {
        // SAFETY: The PID came from the daemon-managed pidfile and is only used
        // to send standard termination signals to that process.
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        // SAFETY: A signal value of 0 performs an existence check on the same pid.
        if unsafe { libc::kill(pid as i32, 0) } == 0 {
            // SAFETY: The process still exists after SIGTERM, so escalate to SIGKILL.
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
    }

    for ext in &[
        "pid",
        "sock",
        "stream",
        "stream-token",
        "engine",
        "extensions",
    ] {
        let _ = std::fs::remove_file(dir.join(format!("{}.{}", session, ext)));
    }

    Ok(json!({ "success": true, "killed_pid": pid }).to_string())
}

pub(super) async fn spawn_session(body: &str) -> Result<String, String> {
    let parsed: Value = serde_json::from_str(body).map_err(|e| format!("Invalid JSON: {}", e))?;
    let session = parsed
        .get("session")
        .and_then(|v| v.as_str())
        .ok_or("Missing \"session\" field")?;

    check_session_name(session)?;

    let exe = std::env::current_exe().map_err(|e| format!("Cannot resolve executable: {}", e))?;

    let mut cmd = tokio::process::Command::new(&exe);
    cmd.arg("open")
        .arg("about:blank")
        .arg("--session")
        .arg(session);

    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::null());

    let status = cmd
        .status()
        .await
        .map_err(|e| format!("Failed to spawn session: {}", e))?;

    if status.success() {
        Ok(format!(
            r#"{{"success":true,"session":{}}}"#,
            serde_json::to_string(session).unwrap_or_default()
        ))
    } else {
        Err(format!("Session process exited with {}", status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_headers(headers: &str) -> String {
        format!("GET /api/sessions HTTP/1.1\r\n{headers}\r\n")
    }

    #[test]
    fn only_the_dashboards_own_pages_pass_the_origin_check() {
        for own in [
            "Host: localhost:4848\r\nOrigin: http://localhost:4848\r\n",
            "Host: [::1]:4848\r\nOrigin: http://[::1]:4848\r\n",
            "Host: dashboard.chrome-use.localhost\r\nOrigin: https://dashboard.chrome-use.localhost\r\n",
            "Host: dashboard.chrome-use.localhost:443\r\nReferer: https://dashboard.chrome-use.localhost/sessions\r\n",
            "Host: workspace.coder.com\r\nOrigin: https://workspace.coder.com\r\n",
            // No page sent this one.
            "Host: localhost:4848\r\n",
        ] {
            assert!(is_own_origin(&with_headers(own), ""), "{own}");
        }
        for other in [
            "Host: localhost:4848\r\nOrigin: https://evil.com\r\n",
            "Host: localhost:4848\r\nOrigin: http://localhost:3000\r\n",
            "Host: localhost:4848\r\nOrigin: null\r\n",
            "Host: localhost:4848\r\nReferer: https://evil.com/path\r\n",
            // Origin decides when both are there.
            "Host: localhost:4848\r\nOrigin: null\r\nReferer: http://localhost:4848/\r\n",
        ] {
            assert!(!is_own_origin(&with_headers(other), ""), "{other}");
        }
    }

    /// A reverse proxy that rewrites Host keeps working for the hostname the
    /// user listed, and only for that one.
    #[test]
    fn a_listed_proxy_host_may_be_the_origin() {
        let proxied =
            |origin: &str| with_headers(&format!("Host: localhost:4848\r\nOrigin: {origin}\r\n"));
        let listed = "workspace.coder.com, other.example";
        assert!(is_own_origin(
            &proxied("https://workspace.coder.com"),
            listed
        ));
        assert!(is_own_origin(
            &proxied("https://other.example:8443"),
            listed
        ));
        assert!(!is_own_origin(&proxied("https://workspace.coder.com"), ""));
        assert!(!is_own_origin(&proxied("https://evil.example"), listed));
    }

    /// Sends one request to a dashboard connection and returns the answer.
    async fn ask(token: &AccessToken, request: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token = token.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_dashboard_connection(stream, &token).await;
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        server.await.unwrap();
        String::from_utf8_lossy(&response).to_string()
    }

    const API_ROUTES: [(&str, &str); 9] = [
        ("POST", "/api/exec"),
        ("POST", "/api/kill"),
        ("POST", "/api/sessions"),
        ("POST", "/api/chat"),
        ("GET", "/api/sessions"),
        ("GET", "/api/models"),
        ("GET", "/api/chat/status"),
        ("GET", "/api/session/9/tabs"),
        ("GET", "/api/session/9/stream"),
    ];

    /// The bodies here are invalid, so a request that got through answers 400
    /// and nothing runs.
    fn api_request(method: &str, path: &str, headers: &str) -> String {
        let upgrade = if path.ends_with("/stream") {
            "Connection: Upgrade\r\nUpgrade: websocket\r\n"
        } else {
            ""
        };
        format!("{method} {path} HTTP/1.1\r\nHost: localhost:4848\r\n{headers}{upgrade}Content-Length: 2\r\n\r\n{{}}")
    }

    #[tokio::test]
    async fn api_routes_refuse_pages_from_elsewhere() {
        let token = AccessToken::generate().unwrap();
        let bearer = format!("Authorization: Bearer {}\r\n", token.as_str());
        for (method, path) in API_ROUTES {
            for origin in ["https://evil.example", "http://localhost:3000", "null"] {
                // Even with the token: a page that got hold of it is still
                // not the dashboard.
                let headers = format!("Origin: {origin}\r\n{bearer}");
                let response = ask(&token, api_request(method, path, &headers)).await;
                assert!(
                    response.starts_with("HTTP/1.1 403 "),
                    "{method} {path} from {origin}: {response}"
                );
                assert!(!response.contains("Access-Control-"), "{response}");
            }
        }
    }

    #[tokio::test]
    async fn a_header_in_another_script_does_not_drop_the_request() {
        let token = AccessToken::generate().unwrap();
        // The accent sits where a prefix of 16 bytes would cut it in two.
        let headers = format!(
            "X-Fifteen-Bytes\u{e9}: 1\r\nAuthorization: Bearer {}\r\n",
            token.as_str()
        );
        let response = ask(&token, api_request("POST", "/api/exec", &headers)).await;
        assert!(response.contains("Missing \\\"args\\\""), "{response}");
    }

    #[tokio::test]
    async fn api_routes_need_the_token() {
        let token = AccessToken::generate().unwrap();
        let own = "Origin: http://localhost:4848\r\n";
        for (method, path) in API_ROUTES {
            let wrong = format!("{own}Authorization: Bearer {}\r\n", "0".repeat(64));
            for headers in ["", own, &wrong] {
                let response = ask(&token, api_request(method, path, headers)).await;
                assert!(
                    response.starts_with("HTTP/1.1 401 "),
                    "{method} {path}: {response}"
                );
                assert!(!response.contains("Access-Control-"), "{response}");
            }
        }
        let right = format!("{own}Authorization: Bearer {}\r\n", token.as_str());
        for path in ["/api/exec", "/api/kill", "/api/sessions"] {
            let response = ask(&token, api_request("POST", path, &right)).await;
            assert!(response.starts_with("HTTP/1.1 400 "), "{path}: {response}");
            assert!(response.contains("Missing"), "{path}: {response}");
        }
        // In a URL it counts for a WebSocket upgrade only.
        let query = format!("?token={}", token.as_str());
        let get = api_request("GET", &format!("/api/chat/status{query}"), "");
        assert!(ask(&token, get).await.starts_with("HTTP/1.1 401 "));
        let upgrade = format!("GET /api/session/9/stream{query} HTTP/1.1\r\nHost: localhost:4848\r\nUpgrade: websocket\r\n\r\n");
        let response = ask(&token, upgrade).await;
        assert!(response.starts_with("HTTP/1.1 404 "), "{response}");
    }

    #[test]
    fn session_names_cannot_leave_the_directory_or_become_flags() {
        for bad in ["", "../x", "a/b", "a.b", "--force", &"x".repeat(65)] {
            assert!(check_session_name(bad).is_err(), "{bad}");
        }
        assert!(check_session_name("work-1_b").is_ok());
    }

    /// The Host header arriving in a second packet is still read (review of
    /// the DNS-rebinding fix): the request is not refused as Host-less.
    #[tokio::test]
    async fn a_host_header_in_a_later_packet_is_still_seen() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_dashboard_connection(stream, &AccessToken::generate().unwrap()).await;
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /api/sessions HTTP/1.1\r\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        client
            .write_all(b"Host: localhost:4848\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_to_end(&mut response),
        )
        .await;
        let head = String::from_utf8_lossy(&response);
        assert!(!head.starts_with("HTTP/1.1 403"), "{head}");
        server.abort();
    }

    #[test]
    fn dns_rebinding_hosts_are_refused() {
        let rebinding = "GET /api/session/9222/stream HTTP/1.1\r\nHost: evil.example:4848\r\nOrigin: http://evil.example:4848\r\nUpgrade: websocket\r\n\r\n";
        // Same-origin on its face, which is why the old check let it through.
        assert!(is_own_origin(rebinding, ""));
        assert!(!host_allowed(rebinding, ""));
        // Loopback names pass; an explicit reverse-proxy host passes only when listed.
        for host in [
            "localhost:4848",
            "127.0.0.1:4848",
            "[::1]:4848",
            "dashboard.chrome-use.localhost",
        ] {
            let req = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
            assert!(host_allowed(&req, ""), "{host}");
        }
        let coder = "GET / HTTP/1.1\r\nHost: workspace.coder.com\r\n\r\n";
        assert!(!host_allowed(coder, ""));
        assert!(host_allowed(coder, "workspace.coder.com, other.example"));
        assert!(!host_allowed(
            "GET / HTTP/1.1\r\n\r\n",
            "workspace.coder.com"
        ));
        assert!(!host_allowed(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1.evil.example\r\n\r\n",
            ""
        ));
    }

    #[test]
    fn test_parse_session_proxy_route_valid() {
        assert_eq!(
            parse_session_proxy_route("/api/session/9222/tabs"),
            Ok((9222, SessionProxyEndpoint::Tabs))
        );
        assert_eq!(
            parse_session_proxy_route("/api/session/1337/status"),
            Ok((1337, SessionProxyEndpoint::Status))
        );
        assert_eq!(
            parse_session_proxy_route("/api/session/65535/stream"),
            Ok((65535, SessionProxyEndpoint::Stream))
        );
    }

    #[test]
    fn test_parse_session_proxy_route_invalid() {
        assert!(parse_session_proxy_route("/api/session/0/tabs").is_err());
        assert!(parse_session_proxy_route("/api/session/not-a-port/tabs").is_err());
        assert!(parse_session_proxy_route("/api/session/70000/tabs").is_err());
        assert!(parse_session_proxy_route("/api/session/9222").is_err());
        assert!(parse_session_proxy_route("/api/session/9222/unknown").is_err());
        assert!(parse_session_proxy_route("/api/session/9222/tabs/extra").is_err());
    }

    #[test]
    fn test_parse_session_proxy_route_path_traversal() {
        assert!(parse_session_proxy_route("/api/session/9222/tabs/..").is_err());
        assert!(parse_session_proxy_route("/api/session/9222/tabs/../status").is_err());
        assert!(parse_session_proxy_route("/api/session/9222/../../etc/passwd").is_err());
        assert!(parse_session_proxy_route("/api/session/../session/9222/tabs").is_err());
    }

    #[test]
    fn test_parse_session_proxy_route_double_slashes() {
        assert!(parse_session_proxy_route("/api/session//9222/tabs").is_err());
        assert!(parse_session_proxy_route("/api//session/9222/tabs").is_err());
        assert!(parse_session_proxy_route("//api/session/9222/tabs").is_err());
    }

    #[test]
    fn test_parse_session_proxy_route_trailing_slash() {
        assert!(parse_session_proxy_route("/api/session/9222/tabs/").is_err());
        assert!(parse_session_proxy_route("/api/session/9222/status/").is_err());
        assert!(parse_session_proxy_route("/api/session/9222/stream/").is_err());
    }

    #[test]
    fn test_parse_session_proxy_route_encoded_paths() {
        assert!(parse_session_proxy_route("/api/session/9222/tabs%20extra").is_err());
        assert!(parse_session_proxy_route("/api/session/%39%32%32%32/tabs").is_err());
    }

    #[test]
    fn test_parse_upstream_http_response() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nConnection: close\r\n\r\n{\"ok\":true}";
        let parsed = parse_upstream_http_response(response).expect("response should parse");

        assert_eq!(parsed.0, "200 OK");
        assert_eq!(parsed.1, "application/json; charset=utf-8");
        assert_eq!(parsed.2, b"{\"ok\":true}".to_vec());
    }
}
