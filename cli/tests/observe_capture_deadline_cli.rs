//! `--observe` reads the page before and after the action, and a page stuck
//! in a long task never answers those reads. Through the real daemon and CLI
//! against a fake CDP page (no Chrome runs):
//!
//! - a page that stops answering right after the click fails the command
//!   with `observe_timeout` within the capture deadline, says the click was
//!   performed, and the click was sent once;
//! - a page that does not answer before the click fails the command with
//!   `observe_timeout` and the click is never sent;
//! - a server-sent-events stream the click opens, which never finishes,
//!   does not hold the settle to its ceiling, while a plain fetch that never
//!   finishes still does.
#![cfg(unix)]
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_chrome-use");
/// The "Send" button: backend id and box.
const SEND: (i64, f64, f64, f64, f64) = (55, 10.0, 10.0, 100.0, 30.0);
/// The daemon's `--observe` capture deadline in these tests.
const CAPTURE_MS: u64 = 1500;

#[derive(Clone, Copy, PartialEq)]
enum Behaviour {
    /// Stops answering page reads once the click is pressed.
    StallAfterClick,
    /// Stops answering page reads when told to, before the click.
    StallBeforeClick,
    /// The click opens an event stream that never finishes; the page
    /// itself goes quiet at once.
    OpenStream,
    /// The control: the click starts a plain fetch that never finishes.
    OpenFetch,
    /// The click starts a `/poll` fetch that redirects to `/api/data` and
    /// never finishes: the redirect must flip the request back to counted.
    RedirectPollToData,
    /// `reload --observe` succeeds, then the reloaded page stalls on reads.
    StallAfterReload,
}

struct Page {
    behaviour: Behaviour,
    created: bool,
    presses: u32,
    stalled: bool,
    reloaded: bool,
}

#[derive(Clone)]
struct Fake {
    page: Arc<Mutex<Page>>,
    /// Events to push to the client (serialized CDP messages).
    out: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>>,
}

fn inside(x: f64, y: f64) -> bool {
    x >= SEND.1 && x <= SEND.1 + SEND.3 && y >= SEND.2 && y <= SEND.2 + SEND.4
}

/// Reads that run on the page's main thread (or its accessibility tree,
/// which waits on it): a page in a long task answers none of them.
fn is_page_read(method: &str) -> bool {
    method.starts_with("Runtime.")
        || method.starts_with("Accessibility.")
        || method.starts_with("DOM.")
        || method.starts_with("DOMSnapshot.")
}

impl Fake {
    fn start(behaviour: Behaviour) -> (Self, String) {
        let fake = Fake {
            page: Arc::new(Mutex::new(Page {
                behaviour,
                created: false,
                presses: 0,
                stalled: false,
                reloaded: false,
            })),
            out: Arc::new(Mutex::new(None)),
        };
        let shared = fake.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                tx.send(format!("ws://127.0.0.1:{port}/devtools/browser/fake"))
                    .unwrap();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        continue;
                    };
                    let shared = shared.clone();
                    tokio::spawn(async move { serve(shared, stream).await });
                }
            });
        });
        let url = rx.recv().unwrap();
        (fake, url)
    }

    fn presses(&self) -> u32 {
        self.page.lock().unwrap().presses
    }

    fn stall(&self) {
        self.page.lock().unwrap().stalled = true;
    }

    /// Push an event on the session now, ahead of the reply being built.
    fn push(&self, event: Value) {
        if let Some(out) = self.out.lock().unwrap().as_ref() {
            let _ = out.send(event.to_string());
        }
    }

    fn ax(bid: i64, role: &str, name: &str) -> Value {
        json!({"nodeId": bid.to_string(), "ignored": false,
               "role": {"type": "role", "value": role},
               "name": {"type": "computedString", "value": name},
               "backendDOMNodeId": bid, "parentId": "1", "childIds": []})
    }

    /// `None` means: never answer this request.
    fn reply(&self, req: &Value) -> Option<Result<Value, String>> {
        let method = req["method"].as_str().unwrap_or("").to_string();
        let params = &req["params"];
        let mut p = self.page.lock().unwrap();
        if p.stalled && is_page_read(&method) {
            return None;
        }
        Some(Ok(match method.as_str() {
            "Target.getTargets" => {
                let infos: Vec<Value> = p
                    .created
                    .then(|| {
                        json!({"targetId": "T1", "type": "page", "title": "Send",
                               "url": "https://send.test/", "attached": true,
                               "browserContextId": "C1"})
                    })
                    .into_iter()
                    .collect();
                json!({"targetInfos": infos})
            }
            "Target.createTarget" => {
                p.created = true;
                json!({"targetId": "T1"})
            }
            "Target.attachToTarget" => json!({"sessionId": "S-T1"}),
            "Target.getTargetInfo" => json!({"targetInfo": {"targetId": "T1", "type": "page",
                "title": "Send", "url": "https://send.test/", "attached": true}}),
            "Browser.getVersion" => json!({"protocolVersion": "1.3", "product": "Chrome/1",
                "revision": "1", "userAgent": "fake", "jsVersion": "1"}),
            "Page.createIsolatedWorld" => json!({"executionContextId":42}),
            "Page.getFrameTree" => json!({"frameTree": {"frame": {
                "id": "T1", "loaderId": "L1", "url": "https://send.test/",
                "securityOrigin": "https://send.test", "mimeType": "text/html"}}}),
            "Accessibility.getFullAXTree" => json!({"nodes": [
                {"nodeId": "1", "ignored": false,
                 "role": {"type": "role", "value": "RootWebArea"},
                 "name": {"type": "computedString", "value": "Send"},
                 "backendDOMNodeId": 1, "childIds": ["55"]},
                Self::ax(SEND.0, "button", "Send")]}),
            "Accessibility.getPartialAXTree" => {
                if params["backendNodeId"].as_i64() == Some(SEND.0) {
                    json!({"nodes": [Self::ax(SEND.0, "button", "Send")]})
                } else {
                    return Some(Err("No node with given id found".into()));
                }
            }
            "DOM.resolveNode" => json!({"object": {"type": "object", "subtype": "node",
                "objectId": format!("obj-{}", params["backendNodeId"].as_i64().unwrap_or(0))}}),
            "DOM.describeNode" => json!({"node": {"nodeId": 1, "backendNodeId": SEND.0,
                "nodeType": 1, "nodeName": "BUTTON", "localName": "button", "nodeValue": ""}}),
            "DOM.getBoxModel" => {
                let (x, y, w, h) = (SEND.1, SEND.2, SEND.3, SEND.4);
                let q = json!([x, y, x + w, y, x + w, y + h, x, y + h]);
                json!({"model": {"content": q, "padding": q, "border": q, "margin": q,
                                 "width": w as i64, "height": h as i64}})
            }
            "Input.dispatchMouseEvent" => {
                let (x, y) = (
                    params["x"].as_f64().unwrap_or(-1.0),
                    params["y"].as_f64().unwrap_or(-1.0),
                );
                if params["type"] == "mousePressed" && inside(x, y) {
                    p.presses += 1;
                    match p.behaviour {
                        // The click handler starts a long task.
                        Behaviour::StallAfterClick => p.stalled = true,
                        // The click subscribes to a live feed, or (the
                        // control) starts a fetch that never comes back.
                        Behaviour::OpenStream | Behaviour::OpenFetch => {
                            let (kind, url, accept) = if p.behaviour == Behaviour::OpenStream {
                                (
                                    "EventSource",
                                    "https://send.test/events",
                                    "text/event-stream",
                                )
                            } else {
                                ("Fetch", "https://send.test/api/data", "*/*")
                            };
                            drop(p);
                            self.push(json!({"method": "Network.requestWillBeSent",
                                "sessionId": "S-T1",
                                "params": {"requestId": "R1", "type": kind,
                                "request": {"method": "GET", "url": url,
                                "headers": {"Accept": accept}},
                                "wallTime": 0, "timestamp": 0}}));
                            return Some(Ok(json!({})));
                        }
                        Behaviour::RedirectPollToData => {
                            drop(p);
                            self.push(json!({"method": "Network.requestWillBeSent",
                                "sessionId": "S-T1",
                                "params": {"requestId": "R1", "type": "Fetch",
                                "request": {"method": "GET", "url": "https://send.test/poll",
                                "headers": {"Accept": "*/*"}},
                                "wallTime": 0, "timestamp": 0}}));
                            self.push(json!({"method": "Network.requestWillBeSent",
                                "sessionId": "S-T1",
                                "params": {"requestId": "R1", "type": "Fetch",
                                "redirectResponse": {"url": "https://send.test/poll", "status": 302},
                                "request": {"method": "GET", "url": "https://send.test/api/data",
                                "headers": {"Accept": "*/*"}},
                                "wallTime": 0, "timestamp": 0}}));
                            return Some(Ok(json!({})));
                        }
                        Behaviour::StallBeforeClick | Behaviour::StallAfterReload => {}
                    }
                }
                json!({})
            }
            "Page.reload" => {
                if p.behaviour == Behaviour::StallAfterReload {
                    p.reloaded = true;
                    drop(p);
                    let fake = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        fake.push(json!({"method": "Page.loadEventFired", "sessionId": "S-T1",
                            "params": {"timestamp": 1.0}}));
                    });
                    return Some(Ok(json!({})));
                }
                json!({})
            }
            "Runtime.evaluate" => {
                let e = params["expression"].as_str().unwrap_or("");
                if e.contains("const QUIET") {
                    // The page goes quiet at once, having changed.
                    json!({"result": {"type": "object",
                                      "value": {"pending": [], "sawChange": true}}})
                } else if e.trim() == "location.href" {
                    if p.behaviour == Behaviour::StallAfterReload && p.reloaded {
                        p.stalled = true;
                    }
                    json!({"result": {"type": "string", "value": "https://send.test/"}})
                } else {
                    json!({"result": {"type": "undefined"}})
                }
            }
            "Runtime.callFunctionOn" => {
                let f = params["functionDeclaration"].as_str().unwrap_or("");
                if f.contains("const QUIET") {
                    json!({"result": {"type": "object",
                                      "value": {"pending": [], "sawChange": true}}})
                } else {
                    json!({"result": {"type": "undefined"}})
                }
            }
            _ => json!({}),
        }))
    }
}

async fn serve(fake: Fake, stream: tokio::net::TcpStream) {
    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let (mut sink, mut source) = ws.split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    *fake.out.lock().unwrap() = Some(tx.clone());
    loop {
        tokio::select! {
            msg = source.next() => {
                let Some(Ok(msg)) = msg else { return };
                let Ok(text) = msg.into_text() else { continue };
                let Ok(req) = serde_json::from_str::<Value>(&text) else { continue };
                let Some(result) = fake.reply(&req) else { continue };
                let mut reply = match result {
                    Ok(r) => json!({"id": req["id"], "result": r}),
                    Err(m) => json!({"id": req["id"], "error": {"code": -32000, "message": m}}),
                };
                if let Some(s) = req.get("sessionId") {
                    reply["sessionId"] = s.clone();
                }
                let _ = tx.send(reply.to_string());
            }
            out = rx.recv() => {
                let Some(out) = out else { return };
                if sink
                    .send(tokio_tungstenite::tungstenite::Message::Text(out))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

struct Daemon {
    child: Child,
    home: tempfile::TempDir,
    sock: tempfile::TempDir,
    relay: tempfile::TempDir,
    session: String,
    cdp: String,
}

impl Daemon {
    fn start(session: &str, cdp: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let sock = tempfile::Builder::new()
            .prefix("cud")
            .tempdir_in("/tmp")
            .unwrap();
        let relay = tempfile::tempdir().unwrap();
        let child = Command::new(BIN)
            .env("AGENT_BROWSER_DAEMON", "1")
            .env("AGENT_BROWSER_SESSION", session)
            .env("AGENT_BROWSER_SOCKET_DIR", sock.path())
            .env("HOME", home.path())
            .env("CHROME_USE_RELAY_DIR", relay.path())
            .env("AGENT_BROWSER_CDP", cdp)
            .env("AGENT_BROWSER_NO_AUTO_RECONNECT", "1")
            .env("AGENT_BROWSER_NO_AUTO_OPEN", "1")
            .env("AGENT_BROWSER_HUMANIZE", "off")
            .env_remove("AGENT_BROWSER_AUTO_CONNECT")
            .env_remove("AGENT_BROWSER_PROVIDER")
            .env_remove("AGENT_BROWSER_SETTLE_MS")
            .env("AGENT_BROWSER_OBSERVE_CAPTURE_MS", CAPTURE_MS.to_string())
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let d = Daemon {
            child,
            home,
            sock,
            relay,
            session: session.to_string(),
            cdp: cdp.to_string(),
        };
        let started = Instant::now();
        while !d.sock_path().exists() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "daemon never listened"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        d
    }

    fn sock_path(&self) -> PathBuf {
        self.sock.path().join(format!("{}.sock", self.session))
    }

    fn send(&self, cmd: Value) -> Value {
        let mut s = UnixStream::connect(self.sock_path()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(90))).unwrap();
        writeln!(s, "{cmd}").unwrap();
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .env("AGENT_BROWSER_SOCKET_DIR", self.sock.path())
            .env("HOME", self.home.path())
            .env("CHROME_USE_RELAY_DIR", self.relay.path())
            .env("AGENT_BROWSER_CDP", &self.cdp)
            .env("AGENT_BROWSER_NO_AUTO_RECONNECT", "1")
            .env("AGENT_BROWSER_NO_AUTO_OPEN", "1")
            .env_remove("AGENT_BROWSER_AUTO_CONNECT")
            .env_remove("AGENT_BROWSER_PROVIDER")
            .env_remove("AGENT_BROWSER_SESSION")
            .env("NO_COLOR", "1")
            .args(["--session", &self.session])
            .args(args)
            .output()
            .expect("run chrome-use")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn send_ref(d: &Daemon) -> String {
    let r = d.send(json!({"id": "l", "action": "tab_list"}));
    assert_eq!(r["success"], true, "fake browser did not connect: {r}");
    let r = d.send(json!({"id": "s", "action": "snapshot", "interactive": true}));
    let snap = r["data"]["snapshot"].as_str().unwrap_or("").to_string();
    let at = snap.find("ref=").expect("a ref") + 4;
    snap[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// Runs `click @ref --observe --json`; returns the reply and how long it took.
fn click_observe(d: &Daemon, r: &str) -> (Value, Duration) {
    let started = Instant::now();
    let out = d.cli(&["--json", "click", &format!("@{r}"), "--observe"]);
    let took = started.elapsed();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let v: Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("{e}: {text} {}", String::from_utf8_lossy(&out.stderr)));
    (v, took)
}

/// Settle ceiling (1 s), capture deadline and slack for a loaded machine.
fn bound() -> Duration {
    Duration::from_millis(1000 + CAPTURE_MS + 3000)
}

#[test]
fn a_page_that_stalls_after_the_click_fails_within_the_deadline_and_says_the_click_happened() {
    let (fake, cdp) = Fake::start(Behaviour::StallAfterClick);
    let d = Daemon::start("observe-stall-after", &cdp);
    let r = send_ref(&d);
    let (v, took) = click_observe(&d, &r);
    assert_eq!(v["success"], false, "{v}");
    let error = v["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("observe_timeout:"), "{v}");
    assert!(
        error.contains("the click was performed (do not repeat it)"),
        "{v}"
    );
    assert!(took < bound(), "took {took:?}: {v}");
    assert_eq!(fake.presses(), 1, "{v}");
}

#[test]
fn a_page_that_stalls_before_the_click_fails_within_the_deadline_and_nothing_is_clicked() {
    let (fake, cdp) = Fake::start(Behaviour::StallBeforeClick);
    let d = Daemon::start("observe-stall-before", &cdp);
    let r = send_ref(&d);
    fake.stall();
    let (v, took) = click_observe(&d, &r);
    assert_eq!(v["success"], false, "{v}");
    let error = v["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("observe_timeout:"), "{v}");
    assert!(error.contains("the click was not performed"), "{v}");
    assert!(took < bound(), "took {took:?}: {v}");
    assert_eq!(fake.presses(), 0, "{v}");
}

#[test]
fn an_event_stream_the_click_opens_does_not_hold_the_settle() {
    let (fake, cdp) = Fake::start(Behaviour::OpenStream);
    let d = Daemon::start("observe-stream", &cdp);
    let r = send_ref(&d);
    let (v, _) = click_observe(&d, &r);
    assert_eq!(v["success"], true, "{v}");
    // The stream is seen (the observation lists it) but not waited on.
    assert_eq!(
        v["data"]["observed"]["requests"],
        json!(["GET https://send.test/events"]),
        "{v}"
    );
    let settle = &v["data"]["observed"]["settle"];
    assert_eq!(settle["quiet"], true, "{v}");
    assert!(settle["waitedMs"].as_u64().unwrap_or(u64::MAX) < 800, "{v}");
    assert!(!v["warning"].to_string().contains("had not settled"), "{v}");
    assert_eq!(fake.presses(), 1, "{v}");
}

#[test]
fn a_plain_fetch_the_click_starts_still_holds_the_settle() {
    let (fake, cdp) = Fake::start(Behaviour::OpenFetch);
    let d = Daemon::start("observe-fetch", &cdp);
    let r = send_ref(&d);
    let (v, _) = click_observe(&d, &r);
    assert_eq!(v["success"], true, "{v}");
    let settle = &v["data"]["observed"]["settle"];
    assert_eq!(settle["quiet"], false, "{v}");
    assert_eq!(settle["pending"], json!(["network"]), "{v}");
    let pending = settle["pendingRequests"].to_string();
    assert!(pending.contains("GET send.test/api/data"), "{v}");
    assert_eq!(fake.presses(), 1, "{v}");
}

#[test]
fn a_poll_that_redirects_to_ordinary_data_still_holds_the_settle() {
    let (fake, cdp) = Fake::start(Behaviour::RedirectPollToData);
    let d = Daemon::start("observe-redirect-poll", &cdp);
    let r = send_ref(&d);
    let (v, _) = click_observe(&d, &r);
    assert_eq!(v["success"], true, "{v}");
    let settle = &v["data"]["observed"]["settle"];
    assert_eq!(settle["quiet"], false, "{v}");
    assert_eq!(settle["pending"], json!(["network"]), "{v}");
    let pending = settle["pendingRequests"].to_string();
    assert!(pending.contains("GET send.test/api/data"), "{v}");
    assert_eq!(fake.presses(), 1, "{v}");
}

#[test]
fn a_reload_observe_that_stalls_fails_within_the_deadline_and_keeps_navigation_data() {
    let (_fake, cdp) = Fake::start(Behaviour::StallAfterReload);
    let d = Daemon::start("observe-reload-stall", &cdp);
    let _ = send_ref(&d);
    let started = Instant::now();
    let out = d.cli(&["--json", "reload", "--observe"]);
    let took = started.elapsed();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let v: Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("{e}: {text} {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(v["success"], false, "{v}");
    let error = v["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("observe_timeout:"), "{v}");
    assert!(
        error.contains("the reload was performed (do not repeat it)"),
        "{v}"
    );
    assert_eq!(v["data"]["url"], "https://send.test/", "{v}");
    assert!(took < bound(), "took {took:?}: {v}");
}
