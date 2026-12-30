//! Access tokens for the loopback HTTP and WebSocket servers (session stream,
//! dashboard, DevTools proxy).
//!
//! Loopback is not a trust boundary: every web page and every OS user on the
//! machine can reach a port on 127.0.0.1, and `Host`, `Origin` and `Referer`
//! are only as honest as the client that sends them. Each server therefore
//! makes a random token at start and writes it to an owner-only file beside
//! its other runtime files; a request has to present it. The header checks
//! stay as a second layer.
//!
//! The token travels in `Authorization: Bearer`. A browser cannot set headers
//! on a WebSocket upgrade, so upgrades may carry `?token=` instead; ordinary
//! requests may not, because URLs end up in histories and logs. It is never a
//! cookie: browsers send localhost cookies to every port.

use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct AccessToken(String);

// Never print the value, not even through a derived Debug of a holder.
impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccessToken(..)")
    }
}

impl AccessToken {
    pub(crate) fn generate() -> Result<Self, String> {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes)
            .map_err(|e| format!("Failed to generate an access token: {e}"))?;
        Ok(Self(bytes.iter().map(|b| format!("{b:02x}")).collect()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Compares every byte, so the time taken says nothing about how much of
    /// a guess was right.
    pub(crate) fn matches(&self, candidate: &str) -> bool {
        let (ours, theirs) = (self.0.as_bytes(), candidate.as_bytes());
        ours.len() == theirs.len()
            && ours
                .iter()
                .zip(theirs)
                .fold(0u8, |diff, (a, b)| diff | (a ^ b))
                == 0
    }

    /// Whether the request presents this token. `query` is the target's query
    /// string for a WebSocket upgrade and `None` for anything else.
    pub(crate) fn authorizes(&self, authorization: Option<&str>, query: Option<&str>) -> bool {
        authorization
            .and_then(bearer)
            .or_else(|| query.and_then(query_token))
            .is_some_and(|candidate| self.matches(candidate))
    }

    /// Write the token owner-only. A new file is created and renamed into
    /// place, so an existing file's looser mode is never inherited and a
    /// reader never sees half a token.
    pub(crate) fn write(&self, path: &Path) -> io::Result<()> {
        use std::io::Write;
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".tmp.{}", std::process::id()));
        let tmp = PathBuf::from(name);
        let _ = std::fs::remove_file(&tmp);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let written = options
            .open(&tmp)
            .and_then(|mut file| file.write_all(self.0.as_bytes()))
            .and_then(|()| std::fs::rename(&tmp, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// The token a running server wrote, if it is there and well formed.
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let value = std::fs::read_to_string(path).ok()?.trim().to_string();
        (value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())).then_some(Self(value))
    }
}

/// Where the session's stream server keeps its token.
pub(crate) fn session_token_path(dir: &Path, session: &str) -> PathBuf {
    dir.join(format!("{session}.stream-token"))
}

/// Where the dashboard server keeps its token.
pub(crate) fn dashboard_token_path(dir: &Path) -> PathBuf {
    dir.join("dashboard.server-token")
}

fn bearer(authorization: &str) -> Option<&str> {
    let (scheme, value) = authorization.trim().split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(value.trim())
}

fn query_token(query: &str) -> Option<&str> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
}

/// Split a request target into its path and query string.
pub(crate) fn split_target(target: &str) -> (&str, Option<&str>) {
    match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    }
}

/// A request header's value. Only the header block is searched: a body can
/// hold lines that look like headers.
pub(crate) fn header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    let end = request
        .find("\r\n\r\n")
        .or_else(|| request.find("\n\n"))
        .unwrap_or(request.len());
    request[..end].lines().find_map(|line| {
        let (header, value) = line.split_once(':')?;
        header
            .trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

pub(crate) fn is_websocket_upgrade(request: &str) -> bool {
    header_value(request, "upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

/// The host and port a URL names, without a default port.
pub(crate) fn url_authority(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    // `Url` already drops the scheme's own default port.
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// A `Host` header in the form [`url_authority`] gives, so the two compare.
pub(crate) fn host_authority(host: &str) -> String {
    let host = host.trim().to_ascii_lowercase();
    for default_port in [":80", ":443"] {
        if let Some(name) = host.strip_suffix(default_port) {
            // Not the tail of a bare IPv6 address.
            if name.ends_with(']') || !name.contains(':') {
                return name.to_string();
            }
        }
    }
    host
}

/// Large enough for the cookies a browser sends to every localhost port.
pub(crate) const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Peek until the request's header block is complete (`\r\n\r\n`), the
/// buffer is full, or a short deadline passes. One `peek` returns whatever
/// bytes have arrived, which may be just the request line; the Host, Origin
/// and token checks need the whole header block. Nothing is consumed, so
/// routing and the WebSocket handshake still see every byte.
pub(crate) async fn peek_request_headers(stream: &tokio::net::TcpStream, buf: &mut [u8]) -> usize {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let n = match stream.peek(buf).await {
            Ok(n) => n,
            Err(_) => return 0,
        };
        if n == 0
            || n == buf.len()
            || buf[..n].windows(4).any(|w| w == b"\r\n\r\n")
            || tokio::time::Instant::now() >= deadline
        {
            return n;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_and_compare_whole() {
        let (a, b) = (
            AccessToken::generate().unwrap(),
            AccessToken::generate().unwrap(),
        );
        assert_eq!(a.as_str().len(), 64);
        assert_ne!(a.as_str(), b.as_str());
        assert!(a.matches(a.as_str()));
        assert!(!a.matches(b.as_str()));
        assert!(!a.matches(""));
        assert!(!a.matches(&a.as_str()[..63]));
        assert!(!format!("{a:?}").contains(a.as_str()));
    }

    #[test]
    fn a_token_counts_only_where_it_may_be_sent() {
        let token = AccessToken::generate().unwrap();
        let (header, query) = (
            format!("Bearer {}", token.as_str()),
            format!("x=1&token={}", token.as_str()),
        );
        assert!(token.authorizes(Some(&header), None));
        assert!(token.authorizes(None, Some(&query)));
        assert!(!token.authorizes(None, None));
        assert!(!token.authorizes(Some(token.as_str()), None));
        assert!(!token.authorizes(Some("Bearer "), Some("token=")));
        // A wrong header is not rescued by the query.
        assert!(!token.authorizes(Some("Bearer nope"), Some(&query)));
    }

    #[test]
    fn the_token_file_is_owner_only_even_over_an_open_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = session_token_path(dir.path(), "s");
        std::fs::write(&path, "old").unwrap();
        assert!(AccessToken::read(&path).is_none());
        let token = AccessToken::generate().unwrap();
        token.write(&path).unwrap();
        assert_eq!(AccessToken::read(&path).unwrap().as_str(), token.as_str());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn origins_and_hosts_compare_in_one_form() {
        for (origin, host) in [
            ("http://localhost:4848", "LOCALHOST:4848"),
            ("http://[::1]:4848", "[::1]:4848"),
            ("https://a.example", "a.example:443"),
            ("http://[::1]", "[::1]:80"),
        ] {
            assert_eq!(url_authority(origin), Some(host_authority(host)), "{host}");
        }
        assert_eq!(url_authority("null"), None);
    }

    #[test]
    fn headers_are_read_from_the_header_block_only() {
        let request = "POST / HTTP/1.1\r\nHost: a\r\n\r\nAuthorization: Bearer x\r\n";
        assert_eq!(header_value(request, "HOST"), Some("a"));
        assert_eq!(header_value(request, "authorization"), None);
    }
}
