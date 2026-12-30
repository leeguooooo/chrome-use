use rust_embed::Embed;
use serde_json::{json, Value};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::RwLock;

#[cfg(windows)]
#[cfg(windows)]
use crate::connection::announced_port;
#[cfg(unix)]
use crate::connection::get_socket_dir;

use super::chat::{chat_status_json, handle_chat_request, handle_models_request};
use super::dashboard::spawn_session;
use super::discovery::discover_sessions;
use crate::native::local_auth::{
    header_value, host_authority, split_target, url_authority, AccessToken,
};

#[derive(Embed)]
#[folder = "../packages/dashboard/out/"]
struct DashboardAssets;

fn authority_host(authority: &str) -> &str {
    if let Some(stripped) = authority.strip_prefix('[') {
        if let Some(bracket_end) = stripped.find(']') {
            return &authority[..=bracket_end + 1];
        }
    }

    if let Some((host, _port)) = authority.rsplit_once(':') {
        if !host.contains(':') {
            return host;
        }
    }

    authority
}

fn is_loopback_authority(authority: &str) -> bool {
    matches!(
        authority_host(authority),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    )
}

fn header_authority_matches_host(request: &str, header_name: &str) -> bool {
    let Some(authority) = header_value(request, header_name).and_then(url_authority) else {
        return false;
    };
    let Some(host) = header_value(request, "host").map(host_authority) else {
        return false;
    };
    authority == host && is_loopback_authority(&authority) && is_loopback_authority(&host)
}

/// Protects the command relay by requiring same-origin browser metadata.
fn is_same_origin_command_request(request: &str) -> bool {
    if header_value(request, "origin").is_some() {
        header_authority_matches_host(request, "origin")
    } else {
        header_authority_matches_host(request, "referer")
    }
}

/// Allow requests without browser metadata, while rejecting browser requests
/// whose Origin/Referer or Host could cross the loopback boundary.
fn is_loopback_request(request: &str) -> bool {
    let Some(host) = header_value(request, "host").map(host_authority) else {
        return false;
    };
    if !is_loopback_authority(&host) {
        return false;
    }
    if header_value(request, "origin").is_some() {
        return header_authority_matches_host(request, "origin");
    }
    if header_value(request, "referer").is_some() {
        return header_authority_matches_host(request, "referer");
    }
    true
}

fn command_cors_headers(request: &str) -> String {
    match header_value(request, "origin") {
        Some(origin) if is_same_origin_command_request(request) => format!(
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: POST, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization, Content-Type\r\nVary: Origin\r\n"
        ),
        _ => String::new(),
    }
}

pub(super) async fn write_json_error_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    error: &str,
) {
    let body = crate::error_envelope::error_value(error).to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
}

/// The answer to a request without the right token. It names where the token
/// is, not its path: whoever asks may be another OS user.
pub(super) async fn write_unauthorized(stream: &mut tokio::net::TcpStream) {
    let mut payload = crate::error_envelope::error_value(
        "Missing or wrong access token. Send `Authorization: Bearer <token>` with the token \
         from the `tokenFile` that `chrome-use stream status --json` or `chrome-use dashboard \
         start --json` reports; a WebSocket upgrade may pass `?token=<token>` instead.",
    );
    payload["code"] = json!("unauthorized");
    let body = payload.to_string();
    let response = format!(
        "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
}

pub(super) async fn handle_http_request(
    mut stream: tokio::net::TcpStream,
    peeked: &[u8],
    last_tabs: &Arc<RwLock<Vec<Value>>>,
    last_engine: &Arc<RwLock<String>>,
    session_name: &str,
    token: &AccessToken,
) {
    let peeked_len = peeked.len();
    let mut discard = vec![0u8; peeked_len];
    let _ = stream.read_exact(&mut discard).await;

    let request = String::from_utf8_lossy(peeked);
    let first_line = request.lines().next().unwrap_or("");
    let method = first_line.split_whitespace().next().unwrap_or("GET");
    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
    let (path, _) = split_target(target);
    let command_path = path == "/api/command" || path == "/api/v1/command";
    let api_path = path.starts_with("/api/");

    // Browser metadata first, so a page is told what is wrong with where it
    // comes from; then the token, which is what decides. The static files
    // hold nothing private and need neither.
    let refused = if command_path && (method == "POST" || method == "OPTIONS") {
        (!is_same_origin_command_request(&request))
            .then_some("Origin or Referer does not match Host header.")
    } else {
        (api_path && !is_loopback_request(&request))
            .then_some("Origin or Referer does not match loopback Host header.")
    };
    if let Some(reason) = refused {
        write_json_error_response(&mut stream, "403 Forbidden", reason).await;
        return;
    }

    // A preflight carries no Authorization header. It reveals nothing, and
    // only the command relay's same-origin one gets CORS headers back.
    if method == "OPTIONS" {
        let cors_headers = if command_path {
            command_cors_headers(&request)
        } else {
            String::new()
        };
        let response = format!(
            "HTTP/1.1 204 No Content\r\n{cors_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(response.as_bytes()).await;
        return;
    }

    if api_path && !token.authorizes(header_value(&request, "authorization"), None) {
        write_unauthorized(&mut stream).await;
        return;
    }

    if method == "POST" {
        let full_body = read_full_body(&mut stream, peeked).await;
        if full_body.is_none() && (path == "/api/chat" || path == "/api/sessions" || command_path) {
            let mut payload = crate::error_envelope::error_value("Request body too large");
            payload["code"] = serde_json::json!("payload_too_large");
            let body = payload.to_string();
            let cors_headers = if command_path {
                command_cors_headers(&request)
            } else {
                String::new()
            };
            let response = format!(
                "HTTP/1.1 413 Payload Too Large\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{cors_headers}\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.write_all(body.as_bytes()).await;
            return;
        }
        let body_str = full_body.as_deref().unwrap_or("");

        if path == "/api/sessions" {
            let result = spawn_session(body_str).await;
            let (status, resp_body) = match result {
                Ok(msg) => ("200 OK", msg),
                Err(e) => (
                    "400 Bad Request",
                    crate::error_envelope::error_value(&e).to_string(),
                ),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.write_all(resp_body.as_bytes()).await;
            return;
        }

        if command_path {
            let result = relay_command_to_daemon(session_name, body_str).await;
            let (status, resp_body) = match result {
                Ok(resp) => match serde_json::from_str::<serde_json::Value>(&resp) {
                    Ok(mut value) => {
                        crate::error_envelope::enrich_error_value(&mut value);
                        ("200 OK", value.to_string())
                    }
                    Err(e) => (
                        "502 Bad Gateway",
                        crate::error_envelope::error_value(&format!(
                            "Daemon connection returned malformed JSON: {}",
                            e
                        ))
                        .to_string(),
                    ),
                },
                Err(e) => (
                    "502 Bad Gateway",
                    crate::error_envelope::error_value(&e).to_string(),
                ),
            };
            let cors_headers = command_cors_headers(&request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n{cors_headers}\r\n",
                resp_body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.write_all(resp_body.as_bytes()).await;
            return;
        }

        if path == "/api/chat" {
            handle_chat_request(&mut stream, body_str).await;
            return;
        }
    }

    if method == "GET" && path == "/api/models" {
        handle_models_request(&mut stream).await;
        return;
    }

    let (status, content_type, body): (&str, &str, Vec<u8>) =
        if path == "/api/sessions" || path == "/api/v1/sessions" {
            (
                "200 OK",
                "application/json; charset=utf-8",
                discover_sessions().into_bytes(),
            )
        } else if path == "/api/tabs" || path == "/api/v1/tabs" {
            let tabs = last_tabs.read().await;
            (
                "200 OK",
                "application/json; charset=utf-8",
                serde_json::to_string(&*tabs)
                    .unwrap_or_else(|_| "[]".to_string())
                    .into_bytes(),
            )
        } else if path == "/api/status" || path == "/api/v1/status" {
            let engine = last_engine.read().await;
            (
                "200 OK",
                "application/json; charset=utf-8",
                format!(r#"{{"engine":"{}"}}"#, *engine).into_bytes(),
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

    let response = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        content_type,
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(&body).await;
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|p| p + 2))
}

fn parse_content_length_bytes(headers: &[u8]) -> Option<usize> {
    let header_str = std::str::from_utf8(headers).ok()?;
    for line in header_str.lines() {
        if line.len() > 16 && line[..16].eq_ignore_ascii_case("content-length: ") {
            return line[16..].trim().parse().ok();
        }
    }
    None
}

const MAX_BODY_SIZE: usize = 10 * 1024 * 1024;

async fn read_full_body(stream: &mut tokio::net::TcpStream, peeked: &[u8]) -> Option<String> {
    let body_offset = find_header_end(peeked)?;
    let content_length = parse_content_length_bytes(&peeked[..body_offset])?;
    if content_length == 0 {
        return Some(String::new());
    }
    if content_length > MAX_BODY_SIZE {
        return None;
    }

    let peeked_body = &peeked[body_offset..];
    let peeked_body_len = peeked_body.len().min(content_length);

    let mut body = Vec::with_capacity(content_length);
    body.extend_from_slice(&peeked_body[..peeked_body_len]);

    let remaining = content_length - peeked_body_len;
    if remaining > 0 {
        let mut rest = vec![0u8; remaining];
        if stream.read_exact(&mut rest).await.is_err() {
            return String::from_utf8(body).ok();
        }
        body.extend_from_slice(&rest);
    }

    String::from_utf8(body).ok()
}

pub(super) async fn relay_command_to_daemon(
    session_name: &str,
    body: &str,
) -> Result<String, String> {
    let mut cmd: Value = serde_json::from_str(body).map_err(|e| format!("Invalid JSON: {}", e))?;

    if cmd.get("id").is_none() {
        let id = format!(
            "dash-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        cmd["id"] = json!(id);
    }

    let mut json_str = serde_json::to_string(&cmd).map_err(|e| e.to_string())?;
    json_str.push('\n');

    #[cfg(unix)]
    let stream = {
        let socket_path = get_socket_dir().join(format!("{}.sock", session_name));
        tokio::net::UnixStream::connect(&socket_path)
            .await
            .map_err(|e| format!("Failed to connect to daemon: {}", e))?
    };

    #[cfg(windows)]
    let stream = {
        // Only a port the daemon announced. The derived port is a guess in a
        // range the OS also hands to unrelated programs, and connecting to one
        // of those succeeds and then never answers (#327).
        let port = announced_port(session_name).ok_or_else(|| {
            format!("Failed to connect to daemon: no daemon endpoint for session '{session_name}' (os error 2)")
        })?;
        tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port))
            .await
            .map_err(|e| format!("Failed to connect to daemon: {}", e))?
    };

    let (reader, mut writer) = tokio::io::split(stream);

    writer
        .write_all(json_str.as_bytes())
        .await
        .map_err(|e| format!("Failed to send command: {}", e))?;

    let mut buf_reader = tokio::io::BufReader::new(reader);
    let mut response_line = String::new();
    tokio::io::AsyncBufReadExt::read_line(&mut buf_reader, &mut response_line)
        .await
        .map_err(|e| format!("Failed to read response: {}", e))?;

    Ok(response_line.trim().to_string())
}

pub(super) fn serve_embedded_file(url_path: &str) -> (&'static str, &'static str, Vec<u8>) {
    let clean = url_path.trim_start_matches('/');
    let key = if clean.is_empty() {
        "index.html"
    } else {
        clean
    };

    let file = DashboardAssets::get(key).or_else(|| DashboardAssets::get("index.html"));

    match file {
        Some(content) => {
            let ext = key.rsplit('.').next().unwrap_or("");
            let ct = match ext {
                "html" => "text/html; charset=utf-8",
                "js" => "application/javascript; charset=utf-8",
                "css" => "text/css; charset=utf-8",
                "json" => "application/json; charset=utf-8",
                "svg" => "image/svg+xml",
                "png" => "image/png",
                "ico" => "image/x-icon",
                "woff2" => "font/woff2",
                "woff" => "font/woff",
                "txt" => "text/plain; charset=utf-8",
                _ => "application/octet-stream",
            };
            ("200 OK", ct, content.data.to_vec())
        }
        None => (
            "404 Not Found",
            "text/html; charset=utf-8",
            b"<html><body><p>404 Not Found</p></body></html>".to_vec(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    /// Sends `request` as written, with the session's token added.
    async fn send_request_to_handler(request: &str, session_name: &str) -> String {
        send_with(request, session_name, |token| Some(token.to_string())).await
    }

    async fn send_with(
        request: &str,
        session_name: &str,
        present: impl Fn(&str) -> Option<String>,
    ) -> String {
        let token = AccessToken::generate().unwrap();
        let request = &match present(token.as_str()) {
            Some(value) => {
                request.replacen("\r\n", &format!("\r\nAuthorization: Bearer {value}\r\n"), 1)
            }
            None => request.to_string(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peeked = request.as_bytes().to_vec();
        let last_tabs = Arc::new(RwLock::new(Vec::new()));
        let last_engine = Arc::new(RwLock::new("chrome".to_string()));
        let session_name = session_name.to_string();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http_request(
                stream,
                &peeked,
                &last_tabs,
                &last_engine,
                &session_name,
                &token,
            )
            .await;
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();

        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        server.await.unwrap();

        String::from_utf8(response).unwrap()
    }

    #[cfg(unix)]
    async fn spawn_fake_daemon(
        socket_dir: &std::path::Path,
        session_name: &str,
        response: &'static str,
    ) -> oneshot::Receiver<String> {
        let socket_path = socket_dir.join(format!("{session_name}.sock"));
        let _ = std::fs::remove_file(&socket_path);
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let (tx, rx) = oneshot::channel();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();

            let mut stream = reader.into_inner();
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(b"\n").await.unwrap();
            let _ = tx.send(line);
        });

        rx
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn cross_origin_command_post_is_rejected_without_relaying_to_daemon() {
        let temp_parent = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("t");
        std::fs::create_dir_all(&temp_parent).unwrap();
        let socket_dir = tempfile::Builder::new()
            .prefix("ab-")
            .tempdir_in(temp_parent)
            .unwrap();
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            socket_dir.path().to_str().unwrap(),
        );
        guard.remove("XDG_RUNTIME_DIR");

        let session_name = "x";
        let daemon_command = spawn_fake_daemon(
            socket_dir.path(),
            session_name,
            r#"{"success":true,"data":{"ok":true}}"#,
        )
        .await;
        let body = r#"{"action":"tabs"}"#;
        let request = format!(
            "POST /api/command HTTP/1.1\r\nHost: localhost:7777\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );

        let response = send_request_to_handler(&request, session_name).await;

        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "unexpected response: {response}"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), daemon_command)
                .await
                .is_err(),
            "cross-origin request reached daemon command relay"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cross_origin_command_preflight_is_rejected_without_wildcard_cors() {
        let request = concat!(
            "OPTIONS /api/command HTTP/1.1\r\n",
            "Host: localhost:7777\r\n",
            "Origin: https://evil.example\r\n",
            "Access-Control-Request-Method: POST\r\n",
            "Access-Control-Request-Headers: content-type\r\n",
            "\r\n"
        );

        let response = send_request_to_handler(request, "x").await;

        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "unexpected response: {response}"
        );
        assert!(
            !response.contains("Access-Control-Allow-Origin: *"),
            "forbidden command preflight exposed wildcard CORS: {response}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn command_post_without_origin_or_referer_is_rejected() {
        let body = r#"{"action":"tabs"}"#;
        let request = format!(
            "POST /api/command HTTP/1.1\r\nHost: localhost:7777\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );

        let response = send_request_to_handler(&request, "x").await;

        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "unexpected response: {response}"
        );
        assert!(
            !response.contains("Access-Control-Allow-Origin: *"),
            "forbidden command response exposed wildcard CORS: {response}"
        );
        assert!(
            response.contains(r#""code":"command_failed""#),
            "{response}"
        );
        assert!(response.contains(r#""retryable":false"#), "{response}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn versioned_status_alias_returns_the_existing_status_payload() {
        let request = "GET /api/v1/status HTTP/1.1\r\nHost: localhost:7777\r\n\r\n";
        let response = send_request_to_handler(request, "x").await;

        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response}"
        );
        assert!(response.contains(r#""engine":"chrome""#), "{response}");
    }

    /// Every API route, old and new, needs the token; loopback alone and
    /// forged headers are not enough.
    #[tokio::test(flavor = "current_thread")]
    async fn api_routes_need_the_token() {
        let same_origin = "Host: localhost:7777\r\nOrigin: http://localhost:7777\r\n";
        for (method, path) in [
            ("GET", "/api/tabs"),
            ("GET", "/api/v1/tabs"),
            ("GET", "/api/status"),
            ("GET", "/api/v1/status"),
            ("GET", "/api/sessions"),
            ("GET", "/api/v1/sessions"),
            ("GET", "/api/models"),
            ("GET", "/api/chat/status"),
            ("GET", "/api/unknown"),
            ("POST", "/api/sessions"),
            ("POST", "/api/chat"),
            ("POST", "/api/command"),
            ("POST", "/api/v1/command"),
        ] {
            let request =
                format!("{method} {path} HTTP/1.1\r\n{same_origin}Content-Length: 2\r\n\r\n{{}}");
            for guess in [None, Some("0".repeat(64))] {
                let response = send_with(&request, "x", |_| guess.clone()).await;
                assert!(
                    response.starts_with("HTTP/1.1 401 "),
                    "{method} {path}: {response}"
                );
            }
            // A URL is logged and remembered, so it does not count there.
            let in_url = send_with(
                &request.replacen(path, &format!("{path}?token=T"), 1),
                "x",
                |_| None,
            )
            .await;
            assert!(in_url.starts_with("HTTP/1.1 401 "), "{path}: {in_url}");
        }
        let request = format!("GET /api/tabs?x=1 HTTP/1.1\r\n{same_origin}\r\n");
        let response = send_request_to_handler(&request, "x").await;
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.ends_with("[]"), "{response}");
    }

    /// No route hands its answer to another origin, and none accepts a
    /// request from one, token or not.
    #[tokio::test(flavor = "current_thread")]
    async fn other_origins_are_refused_and_get_no_cors_headers() {
        for origin in [
            "https://evil.example",
            "http://localhost:3000",
            "http://127.0.0.1:7777",
            "null",
        ] {
            for (method, path) in [
                ("GET", "/api/tabs"),
                ("GET", "/api/models"),
                ("OPTIONS", "/api/tabs"),
                ("POST", "/api/sessions"),
                ("POST", "/api/chat"),
                ("OPTIONS", "/api/chat"),
            ] {
                let response = send_request_to_handler(
                    &format!("{method} {path} HTTP/1.1\r\nHost: localhost:7777\r\nOrigin: {origin}\r\nContent-Length: 2\r\n\r\n{{}}"),
                    "x",
                )
                .await;
                assert!(
                    response.starts_with("HTTP/1.1 403 "),
                    "{method} {path} from {origin}: {response}"
                );
                assert!(!response.contains("Access-Control-"), "{response}");
            }
        }
        for path in ["/", "/api/tabs"] {
            let response = send_request_to_handler(
                &format!("GET {path} HTTP/1.1\r\nHost: localhost:7777\r\n\r\n"),
                "x",
            )
            .await;
            assert!(!response.contains("Access-Control-"), "{path}: {response}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn versioned_reads_reject_cross_origin_and_dns_rebinding_requests() {
        for request in [
            "GET /api/v1/tabs HTTP/1.1\r\nHost: localhost:7777\r\nOrigin: https://evil.example\r\n\r\n",
            "GET /api/v1/sessions HTTP/1.1\r\nHost: attacker.example:7777\r\n\r\n",
        ] {
            let response = send_request_to_handler(request, "x").await;
            assert!(
                response.starts_with("HTTP/1.1 403 Forbidden"),
                "unexpected response: {response}"
            );
            assert!(
                !response.contains("Access-Control-Allow-Origin: *"),
                "forbidden read exposed wildcard CORS: {response}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn command_post_with_dns_rebinding_host_is_rejected() {
        let body = r#"{"action":"tabs"}"#;
        let request = format!(
            "POST /api/command HTTP/1.1\r\nHost: attacker.example:7777\r\nOrigin: http://attacker.example:7777\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );

        let response = send_request_to_handler(&request, "x").await;

        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "unexpected response: {response}"
        );
        assert!(
            !response.contains("Access-Control-Allow-Origin: *"),
            "forbidden command response exposed wildcard CORS: {response}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn command_post_ignores_header_like_body_lines() {
        let body = "Referer: http://localhost:7777\r\n{\"action\":\"tabs\"}";
        let request = format!(
            "POST /api/command HTTP/1.1\r\nHost: localhost:7777\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );

        let response = send_request_to_handler(&request, "x").await;

        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "unexpected response: {response}"
        );
        assert!(
            !response.contains("Access-Control-Allow-Origin: *"),
            "forbidden command response exposed wildcard CORS: {response}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn same_origin_command_post_relays_without_wildcard_cors() {
        let temp_parent = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("t");
        std::fs::create_dir_all(&temp_parent).unwrap();
        let socket_dir = tempfile::Builder::new()
            .prefix("ab-")
            .tempdir_in(temp_parent)
            .unwrap();
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            socket_dir.path().to_str().unwrap(),
        );
        guard.remove("XDG_RUNTIME_DIR");

        let session_name = "x";
        let daemon_command = spawn_fake_daemon(
            socket_dir.path(),
            session_name,
            r#"{"success":true,"data":{"ok":true}}"#,
        )
        .await;
        let body = r#"{"action":"tabs"}"#;
        let request = format!(
            "POST /api/v1/command HTTP/1.1\r\nHost: localhost:7777\r\nOrigin: http://localhost:7777\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );

        let response = send_request_to_handler(&request, session_name).await;

        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response}"
        );
        assert!(
            response.contains("Access-Control-Allow-Origin: http://localhost:7777"),
            "same-origin command response did not reflect origin: {response}"
        );
        assert!(
            !response.contains("Access-Control-Allow-Origin: *"),
            "same-origin command response exposed wildcard CORS: {response}"
        );

        let relayed = tokio::time::timeout(std::time::Duration::from_secs(1), daemon_command)
            .await
            .unwrap()
            .unwrap();
        assert!(relayed.contains(r#""action":"tabs""#), "{relayed}");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn malformed_daemon_response_is_a_retryable_bad_gateway() {
        let temp_parent = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("t");
        std::fs::create_dir_all(&temp_parent).unwrap();
        let socket_dir = tempfile::Builder::new()
            .prefix("ab-")
            .tempdir_in(temp_parent)
            .unwrap();
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            socket_dir.path().to_str().unwrap(),
        );
        guard.remove("XDG_RUNTIME_DIR");

        let session_name = "malformed";
        let daemon_command = spawn_fake_daemon(socket_dir.path(), session_name, "not-json").await;
        let body = r#"{"action":"tabs"}"#;
        let request = format!(
            "POST /api/v1/command HTTP/1.1\r\nHost: localhost:7777\r\nOrigin: http://localhost:7777\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );

        let response = send_request_to_handler(&request, session_name).await;

        assert!(
            response.starts_with("HTTP/1.1 502 Bad Gateway"),
            "unexpected response: {response}"
        );
        assert!(response.contains(r#""success":false"#), "{response}");
        assert!(
            response.contains(r#""code":"connection_failed""#),
            "{response}"
        );
        assert!(response.contains(r#""retryable":true"#), "{response}");
        let relayed = tokio::time::timeout(std::time::Duration::from_secs(1), daemon_command)
            .await
            .unwrap()
            .unwrap();
        assert!(relayed.contains(r#""action":"tabs""#), "{relayed}");
    }
}
