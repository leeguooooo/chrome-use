//! `tab list --all` and `--force` through the real daemon, the real CLI and
//! the stdio MCP server, against a fake browser. In relay mode the fake
//! stands in for the ab-connect relay: user tabs exist only in
//! `chrome.tabs.query` (the extension never attached them), another
//! session's agent tab is attached and recorded, and every method the daemon
//! sends is logged, so a test can show that listing attached, activated,
//! moved and updated nothing, and that `--force` attached without
//! activating. In direct-CDP mode the fake is a Chrome debugging endpoint
//! with the user's tabs in two windows. No Chrome runs, nothing is shown.
#![cfg(unix)]
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_chrome-use");

#[derive(Clone, Debug)]
struct Tab {
    target: String,
    chrome_id: i64,
    window: i64,
    index: i64,
    active: bool,
    pinned: bool,
    title: String,
    url: String,
    /// The relay holds a debugger attachment for this session's use.
    attached: bool,
    /// Attached by another session (the relay holds it, not for us).
    other_session: bool,
    /// The extension created it (an agent tab).
    agent: bool,
    /// Chrome's `openerTabId`: the tab whose page opened this one.
    opener: Option<i64>,
    /// The extension recorded it as an agent pop-up (`agentPopup`).
    agent_popup: bool,
    /// Chrome's `groupId` (`-1` when ungrouped).
    group_id: i64,
}

#[derive(Default)]
struct Browser {
    relay: bool,
    tabs: Vec<Tab>,
    created: u32,
    /// Reproduce a mixed user/agent window refusing the first target.
    refuse_create: bool,
    /// The extension does not answer `ABExt.state`.
    no_state: bool,
    /// The extension attaches a named about:blank tab (ab-connect 0.7.5+).
    attaches_blank: bool,
    /// Capabilities the extension announces.
    caps: Vec<String>,
    /// Every method received, with its params.
    log: Vec<(String, Value)>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Browser>>);

fn tab(target: &str, chrome_id: i64, window: i64, index: i64, url: &str) -> Tab {
    Tab {
        target: target.to_string(),
        chrome_id,
        window,
        index,
        active: false,
        pinned: false,
        title: format!("Title of {target}"),
        url: url.to_string(),
        attached: false,
        other_session: false,
        agent: false,
        opener: None,
        agent_popup: false,
        group_id: -1,
    }
}

/// Methods that attach a tab, activate or focus anything, move, update,
/// reload or open/close a tab or window.
fn is_touch(method: &str, params: &Value) -> bool {
    match method {
        "Target.attachToTarget"
        | "Target.activateTarget"
        | "Target.createTarget"
        | "Target.closeTarget"
        | "Page.bringToFront"
        | "Page.reload"
        | "Page.navigate"
        | "Browser.setWindowBounds"
        | "ABExt.attachTabById"
        | "ABExt.adoptByUrl"
        | "ABExt.releaseTab" => true,
        "ABExt.call" => {
            let m = params["method"].as_str().unwrap_or("");
            !matches!(
                m,
                "query" | "get" | "getAll" | "getCurrent" | "getLastFocused"
            )
        }
        _ => false,
    }
}

/// Methods that activate, focus or move: never allowed without `--activate`.
fn is_activation(method: &str, params: &Value) -> bool {
    match method {
        "Target.activateTarget" | "Page.bringToFront" | "Browser.setWindowBounds" => true,
        "ABExt.call" => matches!(
            params["method"].as_str().unwrap_or(""),
            "update" | "move" | "group" | "ungroup"
        ),
        _ => false,
    }
}

impl Fake {
    fn start(relay: bool, tabs: Vec<Tab>, caps: &[&str]) -> (Self, String) {
        let fake = Fake(Arc::new(Mutex::new(Browser {
            relay,
            tabs,
            caps: caps.iter().map(|c| c.to_string()).collect(),
            ..Default::default()
        })));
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

    fn mark(&self) -> usize {
        self.0.lock().unwrap().log.len()
    }

    fn since(&self, mark: usize) -> Vec<(String, Value)> {
        self.0.lock().unwrap().log[mark..].to_vec()
    }

    fn open(&self, target: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .tabs
            .iter()
            .any(|t| t.target == target)
    }

    fn chrome_tab_json(t: &Tab) -> Value {
        let mut v = json!({"id": t.chrome_id, "windowId": t.window, "index": t.index,
               "active": t.active, "pinned": t.pinned, "incognito": false, "discarded": false,
               "audible": false, "groupId": t.group_id, "title": t.title, "url": t.url});
        if let Some(opener) = t.opener {
            v["openerTabId"] = json!(opener);
        }
        v
    }

    /// Chrome's CDP `openerId` for `t`: its opener tab's targetId.
    fn opener_target(b: &Browser, t: &Tab) -> Option<String> {
        let opener = t.opener?;
        b.tabs
            .iter()
            .find(|o| o.chrome_id == opener)
            .map(|o| o.target.clone())
    }

    fn session_of(relay: bool, t: &Tab) -> String {
        if relay {
            format!("cb-tab-{}", t.chrome_id)
        } else {
            format!("S-{}", t.target)
        }
    }

    fn tab_for_session<'a>(b: &'a Browser, session: Option<&str>) -> Option<&'a Tab> {
        let session = session?;
        b.tabs
            .iter()
            .find(|t| Self::session_of(b.relay, t) == session)
    }

    fn reply(&self, req: &Value) -> Result<Value, String> {
        let mut b = self.0.lock().unwrap();
        let method = req["method"].as_str().unwrap_or("").to_string();
        let params = req["params"].clone();
        b.log.push((method.clone(), params.clone()));
        let relay = b.relay;
        Ok(match method.as_str() {
            "ABRelay.getCapabilities" if relay => json!({"capabilities": b.caps}),
            "ABExt.call" if relay => {
                let ns = params["namespace"].as_str().unwrap_or("");
                let m = params["method"].as_str().unwrap_or("");
                match (ns, m) {
                    ("windows", "getAll") => json!({"result": [{"id": 1, "type": "normal"},
                                                               {"id": 2, "type": "normal"}]}),
                    ("tabs", "query") => {
                        let mut tabs = b.tabs.clone();
                        tabs.sort_by_key(|t| (t.window, t.index));
                        json!({"result": tabs.iter().map(Self::chrome_tab_json).collect::<Vec<_>>()})
                    }
                    ("tabs", "get") => {
                        let id = params["args"][0].as_i64().unwrap_or(-1);
                        match b.tabs.iter().find(|t| t.chrome_id == id) {
                            Some(t) => json!({"result": Self::chrome_tab_json(t)}),
                            None => return Err(format!("tabs.get: No tab with id: {id}.")),
                        }
                    }
                    _ => json!({"result": null}),
                }
            }
            "ABExt.state" if relay && b.no_state => return Err("no answer".to_string()),
            "ABExt.state" if relay => json!({
                "version": "fake",
                "ownedTabs": b.tabs.iter().filter(|t| t.agent).map(|t| t.chrome_id).collect::<Vec<_>>(),
                "groups": [],
                "attachedTargets": b.tabs.iter().filter(|t| t.attached || t.other_session)
                    .map(|t| json!({"targetId": t.target, "tabId": t.chrome_id, "attached": true}))
                    .collect::<Vec<_>>(),
            }),
            "ABExt.attachTabById" if relay => {
                let id = params["chromeTabId"].as_i64().unwrap_or(-1);
                let blank_allowed = b.attaches_blank && params["allowBlank"] == true;
                let Some(t) = b.tabs.iter_mut().find(|t| t.chrome_id == id) else {
                    return Err(format!("attachTabById: Chrome tab {id} does not exist"));
                };
                if t.url == "about:blank" && !blank_allowed {
                    return Ok(json!({"attached": false, "chromeTabId": id, "url": t.url}));
                }
                t.attached = true;
                json!({"attached": true, "chromeTabId": id, "targetId": t.target,
                       "url": t.url, "title": t.title, "agentPopup": t.agent_popup})
            }
            "ABExt.releaseTab" if relay => {
                if !b.caps.iter().any(|c| c == "releaseTab") {
                    return Err("'ABExt.releaseTab' wasn't found".to_string());
                }
                let target = params["targetId"].as_str().unwrap_or("");
                match b.tabs.iter_mut().find(|t| t.target == target) {
                    Some(t) if t.agent => json!({"released": false, "reason": "agent-owned"}),
                    Some(t) => {
                        t.attached = false;
                        json!({"released": true, "tabId": t.chrome_id})
                    }
                    None => json!({"released": false, "reason": "not-attached"}),
                }
            }
            "ABRelay.getAllTargets" if relay => {
                let list: Vec<Value> = b
                    .tabs
                    .iter()
                    .filter(|t| t.attached || t.other_session)
                    .map(|t| {
                        json!({"targetId": t.target, "type": "page", "title": t.title,
                                    "url": t.url, "attached": true})
                    })
                    .collect();
                json!({"targetInfos": list})
            }
            "Target.getTargets" => {
                // The relay scopes its list to what it holds for this
                // session; Chrome's own endpoint lists every tab.
                let list: Vec<Value> = b
                    .tabs
                    .iter()
                    .filter(|t| !relay || (t.attached && !t.other_session))
                    .map(|t| {
                        let mut info = json!({"targetId": t.target, "type": "page",
                                    "title": t.title, "url": t.url, "attached": t.attached,
                                    "browserContextId": "C1"});
                        // Chrome's own endpoint names the opener; the relay's
                        // synthesized list does not.
                        if let Some(opener) = Self::opener_target(&b, t).filter(|_| !relay) {
                            info["openerId"] = json!(opener);
                        }
                        info
                    })
                    .collect();
                json!({"targetInfos": list})
            }
            "Browser.getWindowForTarget" if !relay => {
                let id = params["targetId"].as_str().unwrap_or("");
                match b.tabs.iter().find(|t| t.target == id) {
                    Some(t) => json!({"windowId": t.window,
                                      "bounds": {"left": 0, "top": 0, "width": 800, "height": 600,
                                                 "windowState": "normal"}}),
                    None => return Err("No target with given id".to_string()),
                }
            }
            "Target.createTarget" => {
                if b.refuse_create {
                    return Err("createTarget: agent window ownership is unknown; refusing to create another window".to_string());
                }
                b.created += 1;
                let n = b.created;
                let id = format!("MINE{n}");
                let mut t = tab(
                    &id,
                    500 + n as i64,
                    1,
                    10 + n as i64,
                    params["url"].as_str().unwrap_or("about:blank"),
                );
                t.attached = true;
                t.agent = relay;
                b.tabs.push(t);
                json!({"targetId": id})
            }
            "Target.attachToTarget" => {
                let id = params["targetId"].as_str().unwrap_or("");
                let Some(t) = b.tabs.iter_mut().find(|t| t.target == id) else {
                    return Err(format!("No target with given id {id}"));
                };
                t.attached = true;
                // The relay now holds it for this session too.
                t.other_session = false;
                let t = t.clone();
                json!({"sessionId": Self::session_of(relay, &t)})
            }
            "Target.closeTarget" => {
                let id = params["targetId"].as_str().unwrap_or("").to_string();
                let existed = b.tabs.iter().any(|t| t.target == id);
                b.tabs.retain(|t| t.target != id);
                json!({"success": existed})
            }
            "ABExt.tabPresence" if relay => {
                let target = params["targetId"].as_str().unwrap_or("").to_string();
                let asked = params["tabId"].as_i64();
                match b.tabs.iter().find(|t| t.target == target) {
                    Some(t) => json!({"tabPresenceVersion": 1, "targetId": target,
                                      "tabId": t.chrome_id, "presence": "present", "url": t.url}),
                    None => json!({"tabPresenceVersion": 1, "targetId": target, "tabId": asked,
                                   "presence": if asked.is_some() { "absent" } else { "unknown" }}),
                }
            }
            "Target.getTargetInfo" => {
                let session = req.get("sessionId").and_then(Value::as_str);
                let id = params["targetId"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| Self::tab_for_session(&b, session).map(|t| t.target.clone()));
                let t = id.and_then(|id| b.tabs.iter().find(|t| t.target == id).cloned());
                match t {
                    Some(t) => json!({"targetInfo": {"targetId": t.target, "type": "page",
                                      "title": t.title, "url": t.url, "attached": true}}),
                    None => return Err("No target".to_string()),
                }
            }
            "Runtime.evaluate" | "Runtime.callFunctionOn" => {
                let session = req.get("sessionId").and_then(Value::as_str);
                let t = Self::tab_for_session(&b, session).cloned();
                let expr = params["expression"]
                    .as_str()
                    .or_else(|| params["functionDeclaration"].as_str())
                    .unwrap_or("");
                match t {
                    Some(t) if expr.contains("location.href") => {
                        json!({"result": {"type": "string", "value": t.url}})
                    }
                    Some(t) if expr.contains("document.title") => {
                        json!({"result": {"type": "string", "value": t.title}})
                    }
                    _ => json!({"result": {"type": "number", "value": 1}}),
                }
            }
            "Page.addScriptToEvaluateOnNewDocument" => json!({"identifier": "1"}),
            "Page.createIsolatedWorld" => json!({"executionContextId":42}),
            "Page.getFrameTree" => {
                let session = req.get("sessionId").and_then(Value::as_str);
                let url = Self::tab_for_session(&b, session)
                    .map(|t| t.url.clone())
                    .unwrap_or_else(|| "about:blank".to_string());
                json!({"frameTree": {"frame": {"id": "F1", "loaderId": "L1", "url": url,
                       "securityOrigin": "", "mimeType": "text/html"}}})
            }
            "Browser.getVersion" => json!({"protocolVersion": "1.3", "product": "Chrome/1",
                "revision": "1", "userAgent": "fake", "jsVersion": "1"}),
            _ => json!({}),
        })
    }
}

async fn serve(fake: Fake, stream: tokio::net::TcpStream) {
    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    while let Some(Ok(msg)) = ws.next().await {
        let Ok(text) = msg.into_text() else { continue };
        let Ok(req) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let mut reply = match fake.reply(&req) {
            Ok(result) => json!({"id": req["id"], "result": result}),
            Err(message) => json!({"id": req["id"], "error": {"code": -32000, "message": message}}),
        };
        if let Some(s) = req.get("sessionId") {
            reply["sessionId"] = s.clone();
        }
        if ws
            .send(tokio_tungstenite::tungstenite::Message::Text(
                reply.to_string(),
            ))
            .await
            .is_err()
        {
            return;
        }
    }
}

struct Daemon {
    child: Child,
    home: tempfile::TempDir,
    sock: tempfile::TempDir,
    relay: tempfile::TempDir,
    config: PathBuf,
    session: String,
    cdp: String,
    /// Stands in for another session's live daemon socket.
    _other: Option<UnixListener>,
}

impl Daemon {
    fn start(session: &str, cdp: &str, relay_mode: bool) -> Self {
        Self::start_with(session, cdp, relay_mode, true, None)
    }

    /// On the relay, with `feature` in `AGENT_BROWSER_ENABLE`.
    fn start_enabling(session: &str, cdp: &str, feature: &str) -> Self {
        Self::start_with(session, cdp, true, true, Some(feature))
    }

    /// `daemon_cdp: false` starts the daemon without `AGENT_BROWSER_CDP`, as
    /// a daemon spawned for an auto-discovered relay runs.
    fn start_with(
        session: &str,
        cdp: &str,
        relay_mode: bool,
        daemon_cdp: bool,
        enable: Option<&str>,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let sock = tempfile::Builder::new()
            .prefix("cua")
            .tempdir_in("/tmp")
            .unwrap();
        let relay = tempfile::tempdir().unwrap();
        if relay_mode {
            std::fs::write(relay.path().join("relay-cdp-url"), cdp).unwrap();
        }
        let config = home.path().join("chrome-use.json");
        std::fs::write(&config, "{}").unwrap();
        let mut d = Daemon {
            child: Command::new("/usr/bin/true").spawn().unwrap(),
            home,
            sock,
            relay,
            config,
            session: session.to_string(),
            cdp: cdp.to_string(),
            _other: None,
        };
        let _ = d.child.wait();
        let mut c = Command::new(BIN);
        d.env(&mut c);
        if !daemon_cdp {
            // A launch must fail rather than open a real browser window on
            // the test host.
            c.env_remove("AGENT_BROWSER_CDP")
                .env("AGENT_BROWSER_EXECUTABLE_PATH", "/usr/bin/false");
        }
        if let Some(feature) = enable {
            c.env("AGENT_BROWSER_ENABLE", feature);
        }
        d.child = c
            .env("AGENT_BROWSER_DAEMON", "1")
            .env("AGENT_BROWSER_SESSION", session)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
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

    fn env<'a>(&self, c: &'a mut Command) -> &'a mut Command {
        c.env("AGENT_BROWSER_SOCKET_DIR", self.sock.path())
            .env("HOME", self.home.path())
            .env("CHROME_USE_RELAY_DIR", self.relay.path())
            .env("AGENT_BROWSER_CDP", &self.cdp)
            .env("AGENT_BROWSER_CONFIG", &self.config)
            .env("AGENT_BROWSER_NO_AUTO_OPEN", "1")
            .env("AGENT_BROWSER_NO_AUTO_RECONNECT", "1")
            .env_remove("AGENT_BROWSER_AUTO_CONNECT")
            .env_remove("AGENT_BROWSER_PROVIDER")
            .env_remove("CI")
            .env("NO_COLOR", "1")
    }

    /// Another session `name` recorded `targets` as created, and (when
    /// `live`) its daemon is listening.
    fn other_session(&mut self, name: &str, targets: &[&str], live: bool) {
        std::fs::write(
            self.sock
                .path()
                .join(format!("{name}.created-targets.json")),
            json!({"endpoint_sha256": "0", "target_ids": targets}).to_string(),
        )
        .unwrap();
        if live {
            self._other =
                Some(UnixListener::bind(self.sock.path().join(format!("{name}.sock"))).unwrap());
        }
    }

    /// The real CLI against this daemon.
    fn cli(&self, args: &[&str]) -> Output {
        let mut c = Command::new(BIN);
        self.env(&mut c)
            .env_remove("AGENT_BROWSER_SESSION")
            .args(["--session", &self.session])
            .args(args)
            .output()
            .expect("run chrome-use")
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let out = self.cli(&all);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?}: {e}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    fn ok(&self, args: &[&str]) -> Value {
        let v = self.json(args);
        assert_eq!(v["success"], true, "{args:?}: {v}");
        v
    }

    fn mcp(&self, calls: &[(&str, Value)]) -> Vec<Value> {
        let mut c = Command::new(BIN);
        let mut child = self
            .env(&mut c)
            .env_remove("AGENT_BROWSER_SESSION")
            .args(["mcp", "--tools", "all"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"all-tabs","version":"1"}}})).unwrap();
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        for (i, (name, mut arguments)) in calls.iter().cloned().enumerate() {
            arguments["session"] = json!(self.session);
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","id": i + 1,"method":"tools/call",
                "params":{"name": name, "arguments": arguments}})
            )
            .unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        let rows: Vec<Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|s| serde_json::from_str(s).ok())
            .collect();
        (1..=calls.len())
            .map(|i| {
                rows.iter()
                    .find(|r| r["id"] == i)
                    .cloned()
                    .unwrap_or_else(|| panic!("no reply {i}: {rows:?}"))
            })
            .collect()
    }

    fn sock_path(&self) -> PathBuf {
        self.sock.path().join(format!("{}.sock", self.session))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn rows(v: &Value) -> Vec<Value> {
    v["data"]["browserTabs"]
        .as_array()
        .unwrap_or_else(|| panic!("no browserTabs: {v}"))
        .clone()
}

fn handles(v: &Value) -> Vec<String> {
    rows(v)
        .iter()
        .map(|r| r["handle"].as_str().unwrap().to_string())
        .collect()
}

fn row<'a>(rows: &'a [Value], handle: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["handle"] == handle)
        .unwrap_or_else(|| panic!("no row {handle}: {rows:?}"))
}

fn no_touch(log: &[(String, Value)], what: &str) {
    let touched: Vec<&(String, Value)> = log.iter().filter(|(m, p)| is_touch(m, p)).collect();
    assert!(touched.is_empty(), "{what} touched tabs: {touched:?}");
}

fn no_activation(log: &[(String, Value)], what: &str) {
    let hits: Vec<&(String, Value)> = log.iter().filter(|(m, p)| is_activation(m, p)).collect();
    assert!(hits.is_empty(), "{what} activated or moved: {hits:?}");
}

/// The user's Chrome over the relay: two windows of the user's own tabs and
/// another session's agent tab.
fn relay_profile() -> Vec<Tab> {
    let mut a = tab("UA", 101, 1, 0, "https://mail.example/inbox?session=tok123");
    a.active = true;
    a.pinned = true;
    let b = tab("UB", 102, 1, 1, "https://docs.example/report");
    let mut c = tab("UC", 201, 2, 0, "https://news.example/");
    c.active = true;
    let mut other = tab("OTHER1", 301, 2, 1, "https://shop.example/cart");
    other.other_session = true;
    other.agent = true;
    vec![a, b, c, other]
}

/// #610: a refused first open leaves a live daemon with no browser and no
/// bound profile. Its `tab list --all` failed with "Browser not launched";
/// the CLI now falls back to the passive inventory a fresh session uses.
#[test]
fn a_daemon_without_a_browser_still_lists_tabs() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start_with("at-nobrowser", &url, true, false, None);
    let mark = fake.mark();
    let mut command = Command::new(BIN);
    let out = d
        .env(&mut command)
        .env_remove("AGENT_BROWSER_CDP")
        .env_remove("AGENT_BROWSER_SESSION")
        .args(["--session", &d.session, "--json", "tab", "list", "--all"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{v}");
    assert_eq!(v["data"]["readOnly"], true, "{v}");
    assert_eq!(v["data"]["total"], 4, "{v}");
    no_touch(
        &fake.since(mark),
        "inventory from a daemon without a browser",
    );
    assert_eq!(fake.0.lock().unwrap().created, 0);
}

const CAPS_0534: &[&str] = &["call:call-v1", "state", "attachTabById", "releaseTab"];
const CAPS_0533: &[&str] = &["call:call-v1", "state", "attachTabById"];

#[test]
fn refused_first_open_keeps_passive_inventory_available() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    fake.0.lock().unwrap().refuse_create = true;
    let d = Daemon::start("at-refused", &url, true);
    let failed = d.json(&["open", "https://example.com"]);
    assert_eq!(failed["success"], false, "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("agent window ownership is unknown"),
        "{failed}"
    );
    assert_eq!(fake.0.lock().unwrap().created, 0);

    // Omit CDP on this invocation so the real CLI reads its existing daemon,
    // exactly as the documented recovery command after the refused open.
    let mark = fake.mark();
    let mut command = Command::new(BIN);
    let out = d
        .env(&mut command)
        .env_remove("AGENT_BROWSER_CDP")
        .env_remove("AGENT_BROWSER_SESSION")
        .args([
            "--session",
            &d.session,
            "--json",
            "tab",
            "list",
            "--all",
            "--limit",
            "2",
            "--full",
        ])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{v}");
    assert_eq!(v["data"]["source"], "relay:chrome.tabs.query", "{v}");
    assert_eq!(v["data"]["readOnly"], true, "{v}");
    assert_eq!(v["data"]["full"], true, "{v}");
    assert_eq!(v["data"]["total"], 4, "{v}");
    assert_eq!(rows(&v).len(), 2, "{v}");
    no_touch(&fake.since(mark), "inventory after refused open");
    assert_eq!(fake.0.lock().unwrap().created, 0);

    // The passive recovery after a refused open also filters before its limit.
    let mark = fake.mark();
    let mut command = Command::new(BIN);
    let out = d
        .env(&mut command)
        .env_remove("AGENT_BROWSER_CDP")
        .env_remove("AGENT_BROWSER_SESSION")
        .args([
            "--session",
            &d.session,
            "--json",
            "tab",
            "list",
            "--all",
            "--match",
            "report",
            "--host",
            "docs.example",
            "--owner",
            "user",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{v}");
    assert_eq!(v["data"]["source"], "relay:chrome.tabs.query", "{v}");
    assert_eq!(v["data"]["total"], 1, "{v}");
    assert_eq!(handles(&v), ["chrome-tab:102"], "{v}");
    assert_eq!(v["data"]["filters"]["owner"], json!(["user"]), "{v}");
    no_touch(&fake.since(mark), "filtered passive inventory");
    assert_eq!(fake.0.lock().unwrap().created, 0);

    // Inventory must not install a driving connection or bypass the refusal.
    let failed_again = d.json(&["open", "https://example.com"]);
    assert_eq!(failed_again["success"], false, "{failed_again}");
    assert_eq!(fake.0.lock().unwrap().created, 0);

    // A pinned profile's restarted relay takes precedence over the daemon's
    // old endpoint. A missing pin must not fall back to that old endpoint.
    let (restarted, restarted_url) = Fake::start(
        true,
        vec![tab("RESTARTED", 901, 3, 0, "https://bound.example/")],
        CAPS_0534,
    );
    std::fs::write(
        d.sock.path().join(format!("{}.relay-profile", d.session)),
        "bound",
    )
    .unwrap();
    let sidecar = d.relay.path().join("relay-cdp-url-bound");
    std::fs::write(&sidecar, restarted_url).unwrap();
    std::fs::write(
        d.relay.path().join("relay-ext-profile-bound"),
        json!({"id":"bound","email":null}).to_string(),
    )
    .unwrap();
    let mark = fake.mark();
    let restarted_mark = restarted.mark();
    // Send directly to the live daemon to exercise its pin handling rather
    // than CLI endpoint selection, which also refuses a disconnected pin.
    let query = || {
        use std::io::{BufRead, BufReader};
        let mut stream = std::os::unix::net::UnixStream::connect(d.sock_path()).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id":"recovery-inventory","action":"tab_list","all":true})
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let pinned = query();
    assert_eq!(pinned["success"], true, "{pinned}");
    assert_eq!(rows(&pinned)[0]["handle"], "chrome-tab:901", "{pinned}");
    assert!(fake.since(mark).is_empty(), "queried the old endpoint");
    no_touch(
        &restarted.since(restarted_mark),
        "bound inventory after relay restart",
    );
    std::fs::remove_file(sidecar).unwrap();
    let pinned_down = query();
    assert_eq!(pinned_down["success"], false, "{pinned_down}");
    assert!(fake.since(mark).is_empty(), "fell back to the old endpoint");
}

#[test]
fn relay_listing_shows_every_tab_by_owner_and_touches_nothing() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let mut d = Daemon::start("at-list-r", &url, true);
    d.other_session("alpha", &["OTHER1"], true);
    // Connect: the session opens its own first tab.
    d.ok(&["tab", "list"]);

    let mark = fake.mark();
    let v = d.ok(&["tab", "list", "--all"]);
    no_touch(&fake.since(mark), "tab list --all");
    let data = &v["data"];
    assert_eq!(data["readOnly"], true, "{v}");
    assert_eq!(data["total"], 5, "{v}");
    assert_eq!(data["omitted"], 0, "{v}");
    assert_eq!(data["windows"], 2, "{v}");
    // Own tab first, then session alpha, then the user's by window/index.
    let own = handles(&v)[0].clone();
    assert_eq!(
        handles(&v)[1..],
        [
            "chrome-tab:301",
            "chrome-tab:101",
            "chrome-tab:102",
            "chrome-tab:201"
        ],
        "{v}"
    );
    let rows = rows(&v);
    let mine = row(&rows, &own);
    assert_eq!(mine["owner"], json!({"kind": "self"}), "{mine}");
    assert_eq!(mine["ownership"], "created");
    assert_eq!(mine["tabId"], "t1", "{mine}");
    assert!(mine.get("needsForce").is_none());
    let other = row(&rows, "chrome-tab:301");
    assert_eq!(
        other["owner"],
        json!({"kind": "session", "session": "alpha", "live": true}),
        "{other}"
    );
    assert_eq!(other["ownerLabel"], "session alpha (live)");
    assert_eq!(other["actOn"], "--tab chrome-tab:301 --force");
    let mail = row(&rows, "chrome-tab:101");
    assert_eq!(mail["owner"], json!({"kind": "user"}));
    assert_eq!(mail["active"], true);
    assert_eq!(mail["pinned"], true);
    assert_eq!(mail["windowId"], 1);
    // The url as Chrome reports it, token included.
    assert_eq!(mail["url"], "https://mail.example/inbox?session=tok123");
    assert_eq!(mail["needsForce"], true);
    assert_eq!(row(&rows, "chrome-tab:102")["active"], false);
    assert!(data["forceHint"].as_str().unwrap().contains("--force"));

    // The text form says the same, grouped, with the rule up front.
    let mark = fake.mark();
    let out = d.cli(&["tab", "list", "--all"]);
    no_touch(&fake.since(mark), "tab list --all (text)");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("5 tab(s) in 2 window(s)"), "{text}");
    assert!(text.contains("== this session =="), "{text}");
    assert!(
        text.contains("== session alpha (live) — act on one with --tab <handle> --force =="),
        "{text}"
    );
    assert!(
        text.contains("== the user — act on one with --tab <handle> --force =="),
        "{text}"
    );
    let at = |s: &str| {
        text.find(s)
            .unwrap_or_else(|| panic!("{s} missing: {text}"))
    };
    assert!(at("== this session") < at("== session alpha"));
    assert!(at("== session alpha") < at("== the user"));
    assert!(at("chrome-tab:101") < at("chrome-tab:201"), "{text}");

    // Bounded, and says what it left out.
    let v = d.ok(&["tab", "list", "--all", "--limit", "2"]);
    assert_eq!(v["data"]["shown"], 2, "{v}");
    assert_eq!(v["data"]["omitted"], 3, "{v}");
    assert!(v["data"]["leftOut"]
        .as_str()
        .unwrap()
        .contains("3 tab(s) not listed"));
}

#[test]
fn relay_filters_narrow_before_limit_and_count_only_matches() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let mut d = Daemon::start("at-filter-r", &url, true);
    d.other_session("alpha", &["OTHER1"], true);
    d.ok(&["tab", "list"]);

    // A title/url substring picks one row and does not leak the others,
    // even with a limit far above the match count.
    let mark = fake.mark();
    let v = d.ok(&["tab", "list", "--all", "--match", "REPORT", "--limit", "50"]);
    no_touch(&fake.since(mark), "filtered tab list --all");
    assert_eq!(v["data"]["total"], 1, "{v}");
    assert_eq!(v["data"]["shown"], 1, "{v}");
    assert_eq!(v["data"]["omitted"], 0, "{v}");
    assert_eq!(handles(&v), ["chrome-tab:102"], "{v}");
    assert_eq!(v["data"]["filters"], json!({ "match": ["report"] }), "{v}");
    for row in rows(&v) {
        let title = row["title"].as_str().unwrap_or("").to_lowercase();
        let url = row["url"].as_str().unwrap_or("").to_lowercase();
        assert!(
            title.contains("report") || url.contains("report"),
            "unmatched row leaked: {row}"
        );
    }

    // The limit applies to matches: three user tabs match, two are omitted,
    // and the first is still the mail tab in window 1.
    let v = d.ok(&["tab", "list", "--all", "--owner", "user", "--limit", "1"]);
    assert_eq!(v["data"]["total"], 3, "{v}");
    assert_eq!(v["data"]["shown"], 1, "{v}");
    assert_eq!(v["data"]["omitted"], 2, "{v}");
    assert_eq!(handles(&v), ["chrome-tab:101"], "{v}");
    assert!(v["data"]["leftOut"]
        .as_str()
        .unwrap()
        .contains("2 tab(s) not listed"));

    // Owner values map from TabOwner: self, any other session, the user.
    let own = d.ok(&["tab", "list", "--all", "--owner", "self"]);
    assert_eq!(own["data"]["total"], 1, "{own}");
    assert_eq!(rows(&own)[0]["owner"], json!({"kind": "self"}), "{own}");
    let other = d.ok(&["tab", "list", "--all", "--owner", "session"]);
    assert_eq!(handles(&other), ["chrome-tab:301"], "{other}");
    let user = d.ok(&["tab", "list", "--all", "--owner", "user"]);
    assert_eq!(user["data"]["total"], 3, "{user}");

    // The three filter kinds AND together.
    let v = d.ok(&[
        "tab",
        "list",
        "--all",
        "--match",
        "report",
        "--host",
        "docs.example",
        "--owner",
        "user",
    ]);
    assert_eq!(handles(&v), ["chrome-tab:102"], "{v}");
    let none = d.ok(&[
        "tab", "list", "--all", "--match", "report", "--owner", "session",
    ]);
    assert_eq!(none["data"]["total"], 0, "{none}");
    assert!(rows(&none).is_empty(), "{none}");

    let out = d.cli(&["tab", "list", "--all", "--match", "report"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 matching tab(s) in 1 window(s)"), "{text}");
    assert!(
        text.contains("Filter: title/url contains \"report\""),
        "{text}"
    );
}

/// Without the extension's answer another session's tab is listed as the
/// user's, so an owner filter must not pretend to know.
#[test]
fn owner_filter_is_refused_when_the_extension_does_not_say_who_owns_what() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start("at-filter-nostate", &url, true);
    d.ok(&["tab", "list"]);
    fake.0.lock().unwrap().no_state = true;
    for owner in ["self", "session", "user"] {
        let v = d.json(&["tab", "list", "--all", "--owner", owner]);
        assert_eq!(v["success"], false, "{v}");
        assert!(v["error"].as_str().unwrap().contains("--owner"), "{v}");
        assert!(!v.to_string().contains("shop.example"), "{v}");
    }
    let v = d.ok(&["tab", "list", "--all", "--host", "shop.example"]);
    assert_eq!(handles(&v), ["chrome-tab:301"], "{v}");
    assert!(v["data"]["ownershipNote"].is_string(), "{v}");
}

#[test]
fn relay_host_filter_obeys_dot_boundaries() {
    let tabs = vec![
        tab("A", 701, 1, 0, "https://example.com/"),
        tab("B", 702, 1, 1, "https://www.example.com/"),
        tab("C", 703, 1, 2, "https://deep.a.example.com/"),
        tab("D", 704, 1, 3, "https://badexample.com/"),
        tab("E", 705, 1, 4, "https://example.com.evil/"),
        tab("F", 706, 1, 5, "https://notexample.com/"),
        tab("G", 707, 1, 6, "https://other.test/"),
    ];
    let (_fake, url) = Fake::start(true, tabs, CAPS_0534);
    let d = Daemon::start("at-filter-host", &url, true);
    d.ok(&["tab", "list"]);
    let v = d.ok(&["tab", "list", "--all", "--host", "EXAMPLE.COM"]);
    assert_eq!(
        handles(&v),
        ["chrome-tab:701", "chrome-tab:702", "chrome-tab:703"],
        "{v}"
    );
    assert_eq!(v["data"]["total"], 3, "{v}");
}

#[test]
fn filtered_inventory_refuses_a_daemon_without_the_filter_capability() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start("at-filter-old-daemon", &url, true);
    d.ok(&["tab", "list"]);
    let caps = d.sock.path().join(format!("{}.caps", d.session));
    std::fs::write(&caps, "upgrade-handoff").unwrap();

    let mark = fake.mark();
    let v = d.json(&["tab", "list", "--all", "--match", "mail"]);
    assert_eq!(v["success"], false, "{v}");
    let error = v["error"].as_str().unwrap_or_default();
    assert!(error.contains("does not advertise"), "{error}");
    assert!(error.contains("tab-list-filters"), "{error}");
    assert!(error.contains("--cdp"), "{error}");
    assert!(
        error.contains("session stop at-filter-old-daemon"),
        "{error}"
    );
    assert!(
        fake.since(mark).is_empty(),
        "a daemon without the filter capability was asked to list unfiltered tabs: {:?}",
        fake.since(mark)
    );
}

#[test]
fn json_and_js_scripts_only_bind_matching_tabs() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start("at-script-filters", &url, true);
    d.ok(&["tab", "list"]);
    let file = d.sock.path().join("list");
    let run = |source: &str| {
        std::fs::write(&file, source).unwrap();
        d.json(&["script", file.to_str().unwrap()])
    };
    let programs = [
        r#"[{"do":"tab_list","all":true,"host":["docs.example"],"bind":"hits"},{"return":"{{hits}}"}]"#,
        r#"return cu._call("tab_" + "list", {all:true, host:["docs.example"]});"#,
    ];
    let mark = fake.mark();
    for source in programs {
        let result = run(source);
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["return"]["total"], 1, "{result}");
        assert_eq!(
            result["return"]["browserTabs"][0]["handle"], "chrome-tab:102",
            "{result}"
        );
        assert!(!result.to_string().contains("mail.example"));
    }
    no_touch(&fake.since(mark), "filtered JSON and JS listings");

    let typos = [
        r#"[{"do":"tab_list","all":true,"hosts":["docs.example"],"bind":"hits"}]"#,
        r#"return cu._call("tab_list", {all:true, hosts:["docs.example"]});"#,
    ];
    let mark = fake.mark();
    for source in typos {
        let result = run(source);
        assert_eq!(result["ok"], false, "{result}");
        assert!(
            result["error"].as_str().unwrap().contains("hosts"),
            "{result}"
        );
        assert!(!result.to_string().contains("mail.example"));
    }
    let calls = fake.since(mark);
    no_touch(&calls, "misspelled tab filters");
    assert!(
        !calls.iter().any(|(method, params)| {
            method == "ABExt.call" && params["namespace"] == "tabs" && params["method"] == "query"
        }),
        "queried tabs despite an unknown argument: {calls:?}"
    );

    let caps = d.sock.path().join(format!("{}.caps", d.session));
    std::fs::write(caps, "upgrade-handoff").unwrap();
    let mark = fake.mark();
    for source in programs.into_iter().chain(typos) {
        let result = run(source);
        assert_eq!(result["success"], false, "{result}");
        assert!(result["error"]
            .as_str()
            .unwrap()
            .contains("tab-list-filters"));
        assert!(result["error"]
            .as_str()
            .unwrap()
            .contains("session stop at-script-filters"));
        assert!(!result.to_string().contains("mail.example"));
    }
    let calls = fake.since(mark);
    assert!(
        calls.is_empty(),
        "unexpected browser calls with a legacy daemon: {calls:?}"
    );
}

#[test]
fn relay_force_acts_in_place_and_close_leaves_forced_tabs_open() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let mut d = Daemon::start("at-force-r", &url, true);
    d.other_session("alpha", &["OTHER1"], true);
    d.ok(&["tab", "list"]);

    // Without --force: refused, naming the owner and the flag, nothing attached.
    let mark = fake.mark();
    let v = d.json(&["--tab", "chrome-tab:102", "eval", "location.href"]);
    assert_eq!(v["success"], false, "{v}");
    let e = v["error"].as_str().unwrap();
    assert!(e.contains("belongs to the user"), "{e}");
    assert!(e.contains("--tab chrome-tab:102 --force"), "{e}");
    let v = d.json(&["--tab", "chrome-tab:301", "eval", "location.href"]);
    let e = v["error"].as_str().unwrap();
    assert!(e.contains("session alpha (live)"), "{e}");
    let v = d.json(&["tab", "close", "chrome-tab:101"]);
    assert_eq!(v["success"], false, "{v}");
    let e = v["error"].as_str().unwrap();
    assert!(e.contains("belongs to the user"), "{e}");
    assert!(e.contains("tab close chrome-tab:101 --force"), "{e}");
    no_touch(&fake.since(mark), "refused commands");
    assert!(fake.open("UA"));

    // With --force: runs on that tab, in place, and says so.
    let mark = fake.mark();
    let v = d.ok(&[
        "--tab",
        "chrome-tab:102",
        "--force",
        "eval",
        "location.href",
    ]);
    assert_eq!(v["data"]["result"], "https://docs.example/report", "{v}");
    assert_eq!(v["data"]["forced"], true, "{v}");
    let forced = &v["data"]["forcedTab"];
    assert_eq!(forced["handle"], "chrome-tab:102", "{v}");
    assert_eq!(forced["url"], "https://docs.example/report");
    assert_eq!(forced["title"], "Title of UB");
    assert_eq!(forced["owner"], json!({"kind": "user"}));
    assert_eq!(forced["activated"], false);
    let log = fake.since(mark);
    no_activation(&log, "--tab --force");
    assert!(
        log.iter()
            .any(|(m, p)| m == "ABExt.attachTabById" && p["chromeTabId"] == 102),
        "{log:?}"
    );
    // Listed as this session's now, marked forced.
    let v = d.ok(&["tab", "list", "--all"]);
    let r = rows(&v);
    let ub = row(&r, "chrome-tab:102");
    assert_eq!(ub["owner"]["kind"], "self", "{ub}");
    assert_eq!(ub["forced"], true, "{ub}");

    // Another live session's tab: allowed with --force, with a warning.
    let mark = fake.mark();
    let v = d.ok(&[
        "--tab",
        "chrome-tab:301",
        "--force",
        "eval",
        "location.href",
    ]);
    assert_eq!(v["data"]["result"], "https://shop.example/cart", "{v}");
    let w = v["warning"].as_str().unwrap_or_default();
    assert!(w.contains("session alpha (live)"), "{v}");
    assert!(w.contains("running now"), "{v}");
    no_activation(&fake.since(mark), "--force on another session's tab");

    // `tab close <handle> --force` really closes the user's tab.
    let mark = fake.mark();
    let v = d.ok(&["tab", "close", "chrome-tab:101", "--force"]);
    assert_eq!(v["data"]["closed"], true, "{v}");
    assert_eq!(v["data"]["verifiedAbsent"], true, "{v}");
    assert_eq!(v["data"]["forced"], true, "{v}");
    assert_eq!(
        v["data"]["forcedTab"]["url"],
        "https://mail.example/inbox?session=tok123"
    );
    assert!(!fake.open("UA"), "the user's tab is still open");
    no_activation(&fake.since(mark), "tab close --force");

    // Plain session close: the session's own tab goes, forced tabs stay open
    // and are released, never closed.
    let mark = fake.mark();
    let v = d.ok(&["close"]);
    let left = v["data"]["forcedTabsLeftOpen"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"));
    let mut released: Vec<(String, String)> = left
        .iter()
        .map(|t| {
            (
                t["targetId"].as_str().unwrap().to_string(),
                t["release"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    released.sort();
    assert_eq!(
        released,
        vec![
            (
                "OTHER1".to_string(),
                "not released: agent-owned".to_string()
            ),
            ("UB".to_string(), "released".to_string()),
        ],
        "{v}"
    );
    assert!(fake.open("UB"), "a forced user tab was closed by `close`");
    assert!(fake.open("OTHER1"), "another session's tab was closed");
    assert!(fake.open("UC"));
    let log = fake.since(mark);
    let closed: Vec<&Value> = log
        .iter()
        .filter(|(m, _)| m == "Target.closeTarget")
        .map(|(_, p)| &p["targetId"])
        .collect();
    assert!(
        closed
            .iter()
            .all(|t| t.as_str().unwrap().starts_with("MINE")),
        "{closed:?}"
    );
}

/// A profile with a blank tab an ended session left behind, held by the
/// extension or not.
fn profile_with_blank(held: bool) -> Vec<Tab> {
    let mut blank = tab("BLANK", 401, 2, 2, "about:blank");
    blank.agent = true;
    blank.other_session = held;
    let mut tabs = relay_profile();
    tabs.push(blank);
    tabs
}

/// #1040: a fresh session closes a leftover about:blank tab by its handle, and
/// opens no tab of its own to do it.
#[test]
fn a_fresh_session_force_closes_a_blank_tab_and_opens_none() {
    let (fake, url) = Fake::start(true, profile_with_blank(false), CAPS_0534);
    fake.0.lock().unwrap().attaches_blank = true;
    let d = Daemon::start("at-blank", &url, true);

    let v = d.ok(&["tab", "close", "chrome-tab:401", "--force"]);
    assert_eq!(v["data"]["closed"], true, "{v}");
    assert_eq!(v["data"]["verifiedAbsent"], true, "{v}");
    assert_eq!(v["data"]["forcedTab"]["url"], "about:blank", "{v}");
    assert!(!fake.open("BLANK"));
    assert_eq!(fake.0.lock().unwrap().created, 0, "a tab was opened");
    for target in ["UA", "UB", "UC", "OTHER1"] {
        assert!(fake.open(target), "{target} was closed");
    }
    no_activation(&fake.since(0), "tab close --force in a fresh session");

    // Refused closes open none either.
    let v = d.json(&["tab", "close", "chrome-tab:101"]);
    assert_eq!(v["success"], false, "{v}");
    assert!(fake.open("UA"));
    assert_eq!(fake.0.lock().unwrap().created, 0, "a tab was opened");

    // The session still gets its own tab once it needs one.
    d.ok(&["tab", "new", "https://mine.example/"]);
    assert!(fake.0.lock().unwrap().created > 0);
}

/// The first tab opened after such a close gets what connecting would have
/// given it: the stealth patch and the `--enable` scripts.
#[test]
fn the_first_tab_after_a_close_only_connect_is_set_up() {
    let (fake, url) = Fake::start(true, profile_with_blank(false), CAPS_0534);
    fake.0.lock().unwrap().attaches_blank = true;
    let d = Daemon::start_enabling("at-blank-setup", &url, "react-devtools");
    d.ok(&["tab", "close", "chrome-tab:401", "--force"]);
    assert_eq!(fake.0.lock().unwrap().created, 0, "a tab was opened");

    d.json(&["eval", "1"]);
    let log = fake.since(0);
    let at = |what: &str, found: &dyn Fn(&str, &Value) -> bool| {
        log.iter()
            .position(|(m, p)| found(m, p))
            .unwrap_or_else(|| panic!("no {what}: {log:?}"))
    };
    let created = at("createTarget", &|m, _| m == "Target.createTarget");
    let stealth = at("stealth", &|m, _| m == "Emulation.setAutomationOverride");
    let hook = at("react hook", &|m, p| {
        m == "Page.addScriptToEvaluateOnNewDocument"
            && p["source"]
                .as_str()
                .is_some_and(|s| s.contains("__REACT_DEVTOOLS_GLOBAL_HOOK__"))
    });
    assert!(created < stealth && stealth < hook, "{log:?}");
}

/// #1040 with an extension that refuses blank tabs: one it already holds is
/// closed by its target, one it does not hold is refused with what to update.
#[test]
fn an_older_extension_closes_only_a_blank_tab_it_holds() {
    let (fake, url) = Fake::start(true, profile_with_blank(true), CAPS_0534);
    let d = Daemon::start("at-blank-held", &url, true);
    let v = d.ok(&["tab", "close", "chrome-tab:401", "--force"]);
    assert_eq!(v["data"]["closed"], true, "{v}");
    assert!(!fake.open("BLANK"));
    assert_eq!(fake.0.lock().unwrap().created, 0, "a tab was opened");

    let (fake, url) = Fake::start(true, profile_with_blank(false), CAPS_0534);
    let d = Daemon::start("at-blank-loose", &url, true);
    let v = d.json(&["tab", "close", "chrome-tab:401", "--force"]);
    assert_eq!(v["success"], false, "{v}");
    let e = v["error"].as_str().unwrap();
    assert!(e.contains("ab-connect 0.7.5 or newer"), "{e}");
    assert!(fake.open("BLANK"));
    assert_eq!(fake.0.lock().unwrap().created, 0, "a tab was opened");
}

/// `tab select` of a `chrome-tab:<id>` handle the session does not own is
/// refused naming whose tab it is, as `--tab <handle>` is. It used to fall
/// through to label parsing and print "Invalid tab label" for the very
/// handle `tab list --all` printed.
#[test]
fn relay_tab_select_of_a_tab_the_session_does_not_own_names_its_owner() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let mut d = Daemon::start("at-select-r", &url, true);
    d.other_session("alpha", &["OTHER1"], true);
    d.ok(&["tab", "list"]);

    let mark = fake.mark();
    for (handle, owner) in [
        ("chrome-tab:301", "session alpha (live)"),
        ("chrome-tab:102", "the user"),
    ] {
        let v = d.json(&["tab", "select", handle]);
        assert_eq!(v["success"], false, "{v}");
        let e = v["error"].as_str().unwrap();
        assert!(!e.contains("Invalid tab label"), "{e}");
        assert!(
            e.starts_with(&format!("Refusing to select `{handle}`")),
            "{e}"
        );
        assert!(e.contains(&format!("belongs to {owner}")), "{e}");
        assert!(e.contains(&format!("--tab {handle} --force")), "{e}");
    }
    let log = fake.since(mark);
    no_touch(&log, "refused tab select");
    no_activation(&log, "refused tab select");

    // The session's own handle still selects its own tab.
    let v = d.ok(&["tab", "list", "--all"]);
    let own = handles(&v)[0].clone();
    assert_eq!(row(&rows(&v), &own)["owner"], json!({"kind": "self"}));
    d.ok(&["tab", "select", &own]);
}

#[test]
fn an_0533_extension_keeps_forced_tabs_attached_and_says_so() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0533);
    let d = Daemon::start("at-old-r", &url, true);
    d.ok(&["tab", "list"]);
    d.ok(&[
        "--tab",
        "chrome-tab:201",
        "--force",
        "eval",
        "location.href",
    ]);
    let mark = fake.mark();
    let v = d.ok(&["close"]);
    let left = &v["data"]["forcedTabsLeftOpen"][0];
    assert_eq!(left["targetId"], "UC", "{v}");
    assert!(
        left["release"]
            .as_str()
            .unwrap()
            .contains("needs ab-connect 0.5.34"),
        "{v}"
    );
    assert!(fake.open("UC"));
    assert!(
        !fake
            .since(mark)
            .iter()
            .any(|(m, _)| m == "ABExt.releaseTab"),
        "sent a method 0.5.33 does not have"
    );
}

#[test]
fn direct_cdp_listing_is_observation_and_force_works_in_place() {
    let mut a = tab("UA", 0, 1, 0, "https://mail.example/inbox");
    a.attached = false;
    let b = tab("UB", 0, 1, 1, "https://docs.example/report");
    let c = tab("UC", 0, 2, 0, "https://news.example/");
    let (fake, url) = Fake::start(false, vec![a, b, c], &[]);
    let mut d = Daemon::start("at-cdp", &url, false);
    d.other_session("beta", &["UC"], false);
    d.ok(&["tab", "new", "https://mine.example/"]);

    let mark = fake.mark();
    let v = d.ok(&["tab", "list", "--all"]);
    no_touch(&fake.since(mark), "tab list --all over CDP");
    assert_eq!(v["data"]["total"], 4, "{v}");
    assert_eq!(v["data"]["source"], "cdp:Target.getTargets");
    let h = handles(&v);
    assert_eq!(h[0], "MINE1", "{v}");
    assert_eq!(h[1], "UC", "{v}");
    let r = rows(&v);
    assert_eq!(
        row(&r, "UC")["owner"],
        json!({"kind": "session", "session": "beta", "live": false})
    );
    assert_eq!(row(&r, "UC")["windowId"], 2);
    assert_eq!(row(&r, "UA")["owner"], json!({"kind": "user"}));
    assert_eq!(row(&r, "UA")["windowId"], 1);

    let v = d.ok(&["tab", "list", "--all", "--owner", "self"]);
    assert_eq!(handles(&v), ["MINE1"], "{v}");
    let v = d.ok(&["tab", "list", "--all", "--owner", "session"]);
    assert_eq!(handles(&v), ["UC"], "{v}");
    let v = d.ok(&[
        "tab",
        "list",
        "--all",
        "--match",
        "report",
        "--host",
        "docs.example",
        "--owner",
        "user",
    ]);
    assert_eq!(handles(&v), ["UB"], "{v}");

    // The session's own `tab list` names the user's tab by `t<N>`.
    let list = d.ok(&["tab", "list"]);
    let ua_ref = list["data"]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["targetId"] == "UA")
        .map(|t| t["tabId"].as_str().unwrap().to_string())
        .unwrap_or_else(|| panic!("{list}"));

    // Without --force: refused with the owner and the flag.
    let v = d.json(&["--tab", &ua_ref, "eval", "location.href"]);
    let e = v["error"].as_str().unwrap_or_else(|| panic!("{v}"));
    assert!(e.contains("belongs to the user"), "{e}");
    assert!(e.contains("--tab UA --force"), "{e}");
    let v = d.json(&["tab", "close", &ua_ref]);
    let e = v["error"].as_str().unwrap_or_else(|| panic!("{v}"));
    assert!(e.contains("belongs to the user"), "{e}");
    assert!(e.contains("--force"), "{e}");
    assert!(fake.open("UA"));

    // With --force, by targetId: runs there, nothing activated.
    let mark = fake.mark();
    let v = d.ok(&["--tab", "UB", "--force", "eval", "location.href"]);
    assert_eq!(v["data"]["result"], "https://docs.example/report", "{v}");
    assert_eq!(v["data"]["forcedTab"]["owner"]["kind"], "user");
    no_activation(&fake.since(mark), "--force over CDP");

    let v = d.ok(&["tab", "close", &ua_ref, "--force"]);
    assert_eq!(v["data"]["verifiedAbsent"], true, "{v}");
    assert!(!fake.open("UA"));

    let mark = fake.mark();
    let v = d.ok(&["close"]);
    let left = &v["data"]["forcedTabsLeftOpen"][0];
    assert_eq!(left["targetId"], "UB", "{v}");
    assert_eq!(left["release"], "detached", "{v}");
    assert!(fake.open("UB"), "a forced tab was closed by `close`");
    assert!(fake.open("UC"));
    let log = fake.since(mark);
    assert!(
        log.iter().any(|(m, _)| m == "Target.detachFromTarget"),
        "{log:?}"
    );
    assert!(
        !log.iter()
            .any(|(m, p)| m == "Target.closeTarget" && p["targetId"] != "MINE1"),
        "{log:?}"
    );
}

#[test]
fn passive_listings_recognize_adoptions_without_granting_close_rights() {
    for (relay, handle) in [(false, "UB"), (true, "chrome-tab:102")] {
        let (fake, url) = Fake::start(relay, relay_profile(), CAPS_0534);
        let d = Daemon::start("at-passive-adopt", &url, relay);
        d.ok(&["tab", "new", "https://mine.example/"]);
        d.ok(&["tab", "adopt", handle]);
        let mark = fake.mark();
        let list = |owner| {
            d.ok(&[
                "--cdp",
                &url,
                "tab",
                "list",
                "--all",
                "--owner",
                owner,
                "--host",
                "docs.example",
            ])
        };
        let mine = list("self");
        assert_eq!(handles(&mine), [handle], "{mine}");
        let adopted = &mine["data"]["browserTabs"][0];
        assert_eq!(adopted["owner"]["kind"], "self");
        assert_eq!(adopted["ownership"], "adopted");
        assert!(adopted.get("tabId").is_none());
        assert!(adopted.get("needsForce").is_none());
        assert_eq!(list("user")["data"]["total"], 0);
        no_touch(&fake.since(mark), "listing a recorded adoption");
        d.ok(&["done"]);
        assert!(
            fake.open("UB"),
            "a passive listing made an adopted tab closable"
        );
    }
}

#[test]
fn direct_cdp_filters_before_the_pre_cap() {
    let mut tabs: Vec<Tab> = (0..1005)
        .map(|i| {
            tab(
                &format!("NOISE{i}"),
                i,
                1,
                i,
                &format!("https://noise.example/{i}"),
            )
        })
        .collect();
    tabs.push(tab("NEEDLE", 2000, 2, 0, "https://needle.example/found"));
    tabs.push(tab("OTHER", 2001, 2, 1, "https://other.example/"));
    let (fake, url) = Fake::start(false, tabs, &[]);
    let d = Daemon::start("at-filter-cdp-cap", &url, false);
    // An explicit endpoint uses the CLI's passive path even with a running
    // daemon. The second listing below goes through the daemon.
    let mark = fake.mark();
    let v = d.ok(&[
        "--cdp",
        &url,
        "tab",
        "list",
        "--all",
        "--match",
        "needle",
        "--host",
        "needle.example",
        "--owner",
        "user",
    ]);
    assert_eq!(v["data"]["total"], 1, "{v}");
    assert_eq!(handles(&v), ["NEEDLE"], "{v}");
    let log = fake.since(mark);
    no_touch(&log, "filtered passive CDP inventory");
    let window_lookups = log
        .iter()
        .filter(|(method, _)| method == "Browser.getWindowForTarget")
        .count();
    assert_eq!(
        window_lookups, 1,
        "filter should run before the 1000-target pre-cap: {log:?}"
    );

    let mark = fake.mark();
    let many = d.ok(&[
        "tab",
        "list",
        "--all",
        "--host",
        "noise.example",
        "--limit",
        "2",
    ]);
    assert_eq!(many["data"]["total"], 1005, "{many}");
    assert_eq!(many["data"]["shown"], 2, "{many}");
    assert_eq!(many["data"]["omitted"], 1003, "{many}");
    assert_eq!(many["data"]["windowsPartial"], true, "{many}");
    let lookups = fake
        .since(mark)
        .iter()
        .filter(|(method, _)| method == "Browser.getWindowForTarget")
        .count();
    assert!(lookups <= 1000, "{lookups}");
}

#[test]
fn mcp_lists_all_tabs_and_forces_only_on_request() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start("at-mcp", &url, true);
    d.ok(&["tab", "list"]);
    let mark = fake.mark();
    let replies = d.mcp(&[
        (
            "chrome_use_tabs",
            json!({"action": "list", "all": true, "limit": 50}),
        ),
        (
            "chrome_use_eval",
            json!({"script": "location.href", "tabId": "chrome-tab:102"}),
        ),
    ]);
    no_touch(&fake.since(mark), "MCP list all + refused eval");
    let list = &replies[0]["result"]["structuredContent"]["response"]["data"];
    assert_eq!(list["total"], 5, "{}", replies[0]);
    // An agent tab no record names: another session, unnamed.
    assert_eq!(list["browserTabs"][1]["owner"]["kind"], "session", "{list}");
    assert_eq!(list["browserTabs"][2]["owner"]["kind"], "user", "{list}");

    let mark = fake.mark();
    let filtered = d.mcp(&[(
        "chrome_use_tabs",
        json!({
            "action": "list",
            "all": true,
            "match": "report",
            "host": "docs.example",
            "owner": "user",
        }),
    )]);
    let list = &filtered[0]["result"]["structuredContent"]["response"]["data"];
    assert_eq!(list["total"], 1, "{}", filtered[0]);
    assert_eq!(list["browserTabs"][0]["handle"], "chrome-tab:102", "{list}");
    assert_eq!(list["filters"]["match"], json!(["report"]), "{list}");
    assert!(!filtered[0].to_string().contains("mail.example"));
    no_touch(&fake.since(mark), "MCP filtered inventory");

    let refused = replies[1].to_string();
    assert!(refused.contains("--force"), "{refused}");
    assert!(refused.contains("belongs to"), "{refused}");

    let mark = fake.mark();
    let replies = d.mcp(&[(
        "chrome_use_eval",
        json!({"script": "location.href", "tabId": "chrome-tab:102", "force": true}),
    )]);
    let data = &replies[0]["result"]["structuredContent"]["response"]["data"];
    assert_eq!(
        data["result"], "https://docs.example/report",
        "{}",
        replies[0]
    );
    assert_eq!(data["forced"], true, "{data}");
    assert_eq!(data["forcedTab"]["owner"]["kind"], "user");
    no_activation(&fake.since(mark), "MCP eval force");
}

/// `ownership` of each target in a `tab list` reply.
fn ownership_of(list: &Value, target: &str) -> String {
    list["data"]["tabs"]
        .as_array()
        .unwrap_or_else(|| panic!("{list}"))
        .iter()
        .find(|t| t["targetId"] == target)
        .map(|t| t["ownership"].as_str().unwrap_or("").to_string())
        .unwrap_or_else(|| panic!("no {target}: {list}"))
}

/// The `t<N>` of `target` in a `tab list` reply.
fn tab_ref_of(list: &Value, target: &str) -> String {
    list["data"]["tabs"]
        .as_array()
        .unwrap_or_else(|| panic!("{list}"))
        .iter()
        .find(|t| t["targetId"] == target)
        .and_then(|t| t["tabId"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| panic!("no {target}: {list}"))
}

/// A sign-in pop-up the session's own tab opened only after the click
/// returned (an OAuth button that waits on its backend first), adopted later
/// with `tab adopt chrome-tab:<id>`, is the session's own: `tab close` closes
/// it without `--force`. A user's tab adopted the same way stays the user's,
/// and so does a pop-up the extension did not confirm as an agent pop-up.
#[test]
fn a_late_popup_from_the_sessions_own_tab_is_its_own_after_adopt() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start("at-own-popup", &url, true);
    d.ok(&["tab", "list"]);
    {
        let mut b = fake.0.lock().unwrap();
        let mine = b
            .tabs
            .iter()
            .find(|t| t.target == "MINE1")
            .unwrap()
            .chrome_id;
        let mut popup = tab("POP1", 601, 3, 0, "https://sso.example/authorize");
        popup.opener = Some(mine);
        popup.agent_popup = true;
        b.tabs.push(popup);
        let mut unconfirmed = tab("POP2", 602, 3, 1, "https://pay.example/");
        unconfirmed.opener = Some(mine);
        b.tabs.push(unconfirmed);
    }

    d.ok(&["tab", "adopt", "chrome-tab:601"]);
    d.ok(&["tab", "adopt", "chrome-tab:602"]);
    d.ok(&["tab", "adopt", "chrome-tab:102"]);
    let list = d.ok(&["tab", "list"]);
    assert_eq!(ownership_of(&list, "POP1"), "created", "{list}");
    assert_eq!(ownership_of(&list, "POP2"), "adopted", "{list}");
    assert_eq!(ownership_of(&list, "UB"), "adopted", "{list}");

    let v = d.ok(&["tab", "close", &tab_ref_of(&list, "POP1")]);
    assert_eq!(v["data"]["verifiedAbsent"], true, "{v}");
    assert!(!fake.open("POP1"), "the session's own pop-up is still open");
    let v = d.json(&["tab", "close", &tab_ref_of(&list, "UB")]);
    assert_eq!(v["success"], false, "{v}");
    assert!(fake.open("UB"));
    d.ok(&["done"]);
    assert!(!fake.open("MINE1"));
    assert!(fake.open("POP2"), "an unconfirmed pop-up was closed");
    assert!(fake.open("UB"), "the user's tab was closed");
}

/// The same pop-up, attached by the extension and picked up by a plain `tab
/// list` instead of `tab adopt`, is the session's own too, and `done` closes it.
#[test]
fn a_late_popup_picked_up_by_tab_list_is_closed_by_done() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start("at-list-popup", &url, true);
    d.ok(&["tab", "list"]);
    {
        let mut b = fake.0.lock().unwrap();
        let mine = b
            .tabs
            .iter()
            .find(|t| t.target == "MINE1")
            .unwrap()
            .chrome_id;
        let mut popup = tab("POP1", 601, 3, 0, "https://sso.example/authorize");
        popup.opener = Some(mine);
        popup.agent_popup = true;
        popup.attached = true;
        b.tabs.push(popup);
    }

    let list = d.ok(&["tab", "list"]);
    assert_eq!(ownership_of(&list, "POP1"), "created", "{list}");
    d.ok(&["done"]);
    assert!(!fake.open("POP1"), "`done` left the session's pop-up open");
    assert!(fake.open("UA") && fake.open("UB") && fake.open("UC"));
}

/// Direct CDP: Chrome's `openerId` names the session's own tab, so a pop-up
/// it opened is the session's own whether `tab adopt` or `tab list` attaches
/// it. The user's tabs stay the user's.
#[test]
fn direct_cdp_popup_opened_by_the_sessions_tab_is_its_own() {
    let a = tab("UA", 1, 1, 0, "https://mail.example/inbox");
    let (fake, url) = Fake::start(false, vec![a], &[]);
    let d = Daemon::start("at-cdp-popup", &url, false);
    d.ok(&["tab", "new", "https://app.example/login"]);
    let mine = {
        let mut b = fake.0.lock().unwrap();
        let mine = b
            .tabs
            .iter()
            .find(|t| t.target == "MINE1")
            .unwrap()
            .chrome_id;
        let mut popup = tab("POP1", 601, 2, 0, "https://sso.example/authorize");
        popup.opener = Some(mine);
        b.tabs.push(popup);
        let mut users = tab("UPOP", 602, 1, 1, "https://mail.example/compose");
        users.opener = Some(1);
        b.tabs.push(users);
        mine
    };

    d.ok(&["tab", "adopt", "POP1"]);
    d.ok(&["tab", "adopt", "UPOP"]);
    let list = d.ok(&["tab", "list"]);
    assert_eq!(ownership_of(&list, "POP1"), "created", "{list}");
    assert_eq!(ownership_of(&list, "UPOP"), "adopted", "{list}");
    let v = d.ok(&["tab", "close", &tab_ref_of(&list, "POP1")]);
    assert_eq!(v["data"]["verifiedAbsent"], true, "{v}");
    assert!(!fake.open("POP1"));

    {
        let mut popup = tab("POP2", 603, 2, 0, "https://sso.example/again");
        popup.opener = Some(mine);
        fake.0.lock().unwrap().tabs.push(popup);
    }
    let list = d.ok(&["tab", "list"]);
    assert_eq!(ownership_of(&list, "POP2"), "created", "{list}");
    assert_eq!(ownership_of(&list, "UA"), "foreign", "{list}");
    d.ok(&["done"]);
    assert!(!fake.open("POP2"), "`done` left the session's pop-up open");
    assert!(fake.open("UA") && fake.open("UPOP"));
}

/// `tab list` after `done` answers "no tabs" and connects to nothing: over
/// the relay, connecting opened a blank tab only to list it, and left it.
#[test]
fn tab_list_after_done_opens_nothing() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start("at-after-done", &url, true);
    d.ok(&["tab", "new", "https://mine.example/work"]);
    d.ok(&["done"]);
    let created = fake.0.lock().unwrap().created;
    let v = d.ok(&["tab", "list"]);
    assert_eq!(v["data"]["ended"], true, "{v}");
    assert_eq!(v["data"]["tabs"], json!([]), "{v}");
    let out = d.cli(&["tab", "list"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("This session has ended"), "{text}");
    assert_eq!(
        fake.0.lock().unwrap().created,
        created,
        "tab list opened a tab: {v}"
    );
    // Starting work again clears the mark.
    d.ok(&["tab", "new", "https://mine.example/again"]);
    let v = d.ok(&["tab", "list"]);
    assert!(v["data"].get("ended").is_none(), "{v}");
}

/// Explicit `connect` (dispatched as `launch`) clears the ended marker on
/// success so a subsequent `tab list` after the daemon exits does not report
/// the session as ended; a failed `connect` leaves the marker intact.
#[test]
fn connect_after_done_clears_ended_marker() {
    let a = tab("UA", 1, 1, 0, "https://mail.example/inbox");
    let (fake, url) = Fake::start(false, vec![a], &[]);
    let d = Daemon::start("at-connect-ended", &url, false);
    d.ok(&["tab", "new", "https://app.example/work"]);
    d.ok(&["done"]);

    let ended_path = d.sock.path().join("at-connect-ended.ended");
    assert!(ended_path.exists(), "done should write the ended marker");

    // Failed connect must not clear the ended marker.
    let failed = d.json(&["connect", "ws://127.0.0.1:1/devtools/browser/nope"]);
    assert_eq!(failed["success"], false, "{failed}");
    assert!(
        ended_path.exists(),
        "failed connect must preserve the ended marker"
    );

    // Successful explicit connect clears the ended marker.
    d.ok(&["connect", &url]);
    assert!(
        !ended_path.exists(),
        "successful connect must clear the ended marker"
    );

    // Even after the daemon exits without `done`/`close`, `tab list` must not
    // report the session as ended.
    let _ = fake.open("UA");
    let v = d.ok(&["tab", "list"]);
    assert!(v["data"].get("ended").is_none(), "{v}");
}

/// When another session runs `close --all`, the affected session's first
/// `tab list` reports the external close reason without opening any tab, and
/// preserves the marker so a later reconnecting command still warns too.
#[test]
fn tab_list_after_close_all_from_other_session_reports_reason() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let d = Daemon::start("at-victim", &url, true);
    d.ok(&["tab", "new", "https://mine.example/work"]);
    // Write a pid file so `close --all` discovers `at-victim` as a live session.
    std::fs::write(
        d.sock.path().join("at-victim.pid"),
        d.child.id().to_string(),
    )
    .unwrap();

    // Another session runs `close --all --force`.
    let mut killer = Command::new(BIN);
    d.env(&mut killer)
        .env_remove("AGENT_BROWSER_SESSION")
        .args(["--session", "at-killer", "close", "--all", "--force"]);
    let kout = killer.output().expect("run close --all");
    assert!(
        kout.status.success(),
        "close --all failed: stdout={} stderr={}",
        String::from_utf8_lossy(&kout.stdout),
        String::from_utf8_lossy(&kout.stderr)
    );

    // Wait for victim daemon to finish exiting.
    let deadline = Instant::now() + Duration::from_secs(5);
    while d.sock_path().exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    let created = fake.0.lock().unwrap().created;
    let v = d.ok(&["tab", "list"]);
    assert_eq!(v["data"]["ended"], true, "{v}");
    assert_eq!(v["data"]["tabs"], json!([]), "{v}");
    let reason = v["data"]["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("at-killer") && reason.contains("close --all"),
        "expected external close reason in JSON: {v}"
    );
    let note = v["data"]["note"].as_str().unwrap_or("");
    assert!(
        note.contains("at-killer") && note.contains("close --all"),
        "expected external close reason in note: {v}"
    );
    let out = d.cli(&["tab", "list"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("at-killer") && text.contains("close --all"),
        "{text}"
    );
    assert_eq!(
        fake.0.lock().unwrap().created,
        created,
        "tab list after close --all opened a tab: {v}"
    );
    assert!(
        d.sock.path().join("at-victim.reaped").exists(),
        "tab list must peek, not consume, the external close reason"
    );
}

/// Re-adopting a pop-up after `keep` must not restore deletion rights; only
/// `keep --release` may do so. Tested on both relay and direct CDP.
#[test]
fn re_adopting_a_kept_popup_preserves_keep_protection() {
    // Relay: `tab adopt chrome-tab:<id>`
    {
        let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
        let d = Daemon::start("at-keep-relay", &url, true);
        d.ok(&["tab", "list"]);
        {
            let mut b = fake.0.lock().unwrap();
            let mine = b
                .tabs
                .iter()
                .find(|t| t.target == "MINE1")
                .unwrap()
                .chrome_id;
            let mut popup = tab("POP1", 601, 3, 0, "https://sso.example/deliverable");
            popup.opener = Some(mine);
            popup.agent_popup = true;
            b.tabs.push(popup);
        }

        d.ok(&["tab", "adopt", "chrome-tab:601"]);
        let list = d.ok(&["tab", "list"]);
        assert_eq!(ownership_of(&list, "POP1"), "created", "{list}");

        d.ok(&["keep"]);
        // Re-adopting POP1 grants drive access only; it must stay exempt from close.
        d.ok(&["tab", "adopt", "chrome-tab:601"]);
        let list = d.ok(&["tab", "list"]);
        assert_eq!(ownership_of(&list, "POP1"), "adopted", "{list}");
        let close_refused = d.json(&["tab", "close", &tab_ref_of(&list, "POP1")]);
        assert_eq!(close_refused["success"], false, "{close_refused}");
        assert!(fake.open("POP1"));

        d.ok(&["done"]);
        assert!(!fake.open("MINE1"));
        assert!(
            fake.open("POP1"),
            "`done` closed a kept pop-up after re-adopt"
        );
    }

    // Direct CDP: `tab adopt <targetId>`
    {
        let a = tab("UA", 1, 1, 0, "https://mail.example/inbox");
        let (fake, url) = Fake::start(false, vec![a], &[]);
        let d = Daemon::start("at-keep-cdp", &url, false);
        d.ok(&["tab", "new", "https://app.example/login"]);
        {
            let mut b = fake.0.lock().unwrap();
            let mine = b
                .tabs
                .iter()
                .find(|t| t.target == "MINE1")
                .unwrap()
                .chrome_id;
            let mut popup = tab("POP1", 601, 2, 0, "https://sso.example/deliverable");
            popup.opener = Some(mine);
            b.tabs.push(popup);
        }

        d.ok(&["tab", "adopt", "POP1"]);
        let list = d.ok(&["tab", "list"]);
        assert_eq!(ownership_of(&list, "POP1"), "created", "{list}");

        d.ok(&["keep"]);
        d.ok(&["tab", "adopt", "POP1"]);
        let list = d.ok(&["tab", "list"]);
        assert_eq!(ownership_of(&list, "POP1"), "adopted", "{list}");

        d.ok(&["done"]);
        assert!(!fake.open("MINE1"));
        assert!(fake.open("POP1"), "`done` closed a kept direct-CDP pop-up");
    }
}

/// Two sessions sharing a project tab group: adopting the other session's
/// confirmed pop-up grants drive access only (never deletion rights), while
/// adopting this session's own pop-up still claims it.
#[test]
fn shared_project_group_adopt_does_not_claim_other_sessions_popup() {
    let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
    let mut d = Daemon::start("at-proj-a", &url, true);
    d.ok(&["tab", "list"]);
    // Put at-proj-a and at-proj-b in the same project group.
    std::fs::write(d.sock.path().join("at-proj-a.group"), "proj-shared").unwrap();
    std::fs::write(d.sock.path().join("at-proj-b.group"), "proj-shared").unwrap();
    d.other_session("at-proj-b", &["OTHER1"], true);

    {
        let mut b = fake.0.lock().unwrap();
        let mine = b.tabs.iter_mut().find(|t| t.target == "MINE1").unwrap();
        mine.group_id = 7;
        let mine_id = mine.chrome_id;

        let mut other = tab("OTHER1", 700, 1, 20, "https://b.example/app");
        other.group_id = 7;
        other.other_session = true;
        other.agent = true;
        b.tabs.push(other);

        // Session B's pop-up in the shared group, confirmed globally by the extension.
        let mut b_popup = tab("BPOP", 701, 1, 21, "https://sso.example/b");
        b_popup.group_id = 7;
        b_popup.opener = Some(700);
        b_popup.agent_popup = true;
        b.tabs.push(b_popup);

        // Session A's own pop-up in the shared group (opener is A's tab).
        let mut a_popup = tab("APOP", 702, 1, 22, "https://sso.example/a");
        a_popup.group_id = 7;
        a_popup.opener = Some(mine_id);
        a_popup.agent_popup = true;
        b.tabs.push(a_popup);
    }

    d.ok(&["tab", "adopt", "chrome-tab:701"]);
    d.ok(&["tab", "adopt", "chrome-tab:702"]);
    let list = d.ok(&["tab", "list"]);
    assert_eq!(
        ownership_of(&list, "BPOP"),
        "adopted",
        "adopting B's pop-up in a shared group must not grant deletion rights: {list}"
    );
    assert_eq!(ownership_of(&list, "APOP"), "created", "{list}");

    d.ok(&["done"]);
    assert!(!fake.open("MINE1"));
    assert!(!fake.open("APOP"));
    assert!(
        fake.open("BPOP"),
        "Session A's `done` closed Session B's pop-up"
    );
    assert!(fake.open("OTHER1"));
}

/// Multi-hop pop-ups (created A -> pop-up B -> pop-up C) are both claimed
/// even when Chrome enumerates `[C, B]` (child before parent).
#[test]
fn popup_ancestry_is_claimed_regardless_of_enumeration_order() {
    // Direct CDP: Target.getTargets returns `[UA, MINE1, POP_C, POP_B]`.
    {
        let a = tab("UA", 1, 1, 0, "https://mail.example/inbox");
        let (fake, url) = Fake::start(false, vec![a], &[]);
        let d = Daemon::start("at-chain-cdp", &url, false);
        d.ok(&["tab", "new", "https://app.example/login"]);
        {
            let mut b = fake.0.lock().unwrap();
            let mine = b
                .tabs
                .iter()
                .find(|t| t.target == "MINE1")
                .unwrap()
                .chrome_id;
            let mut pop_c = tab("POP_C", 612, 2, 1, "https://mfa.example/verify");
            pop_c.opener = Some(611);
            let mut pop_b = tab("POP_B", 611, 2, 0, "https://sso.example/authorize");
            pop_b.opener = Some(mine);
            // Push C before B so Target.getTargets enumerates C first.
            b.tabs.push(pop_c);
            b.tabs.push(pop_b);
        }

        let list = d.ok(&["tab", "list"]);
        assert_eq!(ownership_of(&list, "POP_B"), "created", "{list}");
        assert_eq!(
            ownership_of(&list, "POP_C"),
            "created",
            "child pop-up enumerated before parent was left unclaimed: {list}"
        );
        d.ok(&["done"]);
        assert!(!fake.open("POP_B"));
        assert!(!fake.open("POP_C"));
        assert!(fake.open("UA"));
    }

    // Relay: Target.getTargets returns `[..., POP_C, POP_B]`.
    {
        let (fake, url) = Fake::start(true, relay_profile(), CAPS_0534);
        let d = Daemon::start("at-chain-relay", &url, true);
        d.ok(&["tab", "list"]);
        {
            let mut b = fake.0.lock().unwrap();
            let mine = b
                .tabs
                .iter()
                .find(|t| t.target == "MINE1")
                .unwrap()
                .chrome_id;
            let mut pop_c = tab("POP_C", 612, 3, 1, "https://mfa.example/verify");
            pop_c.opener = Some(611);
            pop_c.agent_popup = true;
            pop_c.attached = true;
            let mut pop_b = tab("POP_B", 611, 3, 0, "https://sso.example/authorize");
            pop_b.opener = Some(mine);
            pop_b.agent_popup = true;
            pop_b.attached = true;
            b.tabs.push(pop_c);
            b.tabs.push(pop_b);
        }

        let list = d.ok(&["tab", "list"]);
        assert_eq!(ownership_of(&list, "POP_B"), "created", "{list}");
        assert_eq!(
            ownership_of(&list, "POP_C"),
            "created",
            "relay child pop-up enumerated before parent was left unclaimed: {list}"
        );
        d.ok(&["done"]);
        assert!(!fake.open("POP_B"));
        assert!(!fake.open("POP_C"));
        assert!(fake.open("UA") && fake.open("UB") && fake.open("UC"));
    }
}
