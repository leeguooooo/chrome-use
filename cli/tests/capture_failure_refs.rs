//! An observed action whose post-action capture is denied
//! (`debugger_access_denied`), through the real daemon and the real CLI
//! `batch`. The browser is a fake CDP endpoint serving one form page; it can
//! deny the first capture after a fill, and can move the page to a new
//! document (a new loaderId) at that moment. No Chrome runs.
//!
//! Before the fix the failed capture wiped the session's refs, so the next
//! batch step failed with "Unknown ref" and the agent repeated the fill.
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

/// (backend node id, role, name) of the form's controls.
const NODES: &[(i64, &str, &str)] = &[
    (55, "textbox", "Email"),
    (56, "textbox", "Name"),
    (57, "button", "Reserve"),
];

#[derive(Default)]
struct Page {
    /// The top frame's document. A new value is a navigation.
    loader: String,
    /// Text typed into the page (`Input.insertText`), in order: one per fill
    /// that actually ran.
    typed: Vec<String>,
    /// Deny the next full accessibility read that follows a fill.
    deny_capture_after_fill: bool,
    /// When that denial fires, also move the page to a new document.
    navigate_on_denial: bool,
    denials: u32,
    /// The session opened its tab (the one page).
    created: bool,
    /// What happens to the Name field (node 56) once the capture was denied.
    after_denial: AfterDenial,
    /// Identity probes of node 56 since the denial.
    probes_since_denial: u32,
    /// `DOM.describeNode` answers since the denial, and what they return.
    describes_since_denial: u32,
    dom_payload: Option<Value>,
    /// After the denial, keep the tab blocked (every page command denied, as
    /// while another extension's frame is open) until the tab is hidden
    /// with `tabs.update` (what the #373 recovery does).
    stay_blocked: bool,
    blocked: bool,
    /// After the denial, `Page.getFrameTree` fails with this message, so the
    /// kept-ref check cannot read the page and refuses with it as the cause.
    frame_tree_error: Option<String>,
    /// The #373 recovery's footprint since the denial: `tabs.update` calls,
    /// blank temp tabs created, and blur scripts sent to the page.
    tab_updates: u32,
    /// The Chrome tab `tabs.update` last put in front (tab 11 until then).
    front_tab: Option<i64>,
    temp_tabs: u32,
    blurs: u32,
    /// Chrome is not the frontmost app: `windows.get` says unfocused, and
    /// hiding the tab no longer closes the frame (every tab already counts
    /// as hidden).
    covered: bool,
    /// The extension holds site access, so `ABExt.blurFocusedField` can
    /// script the page; blurring the field closes the frame.
    site_access: bool,
    /// `ABExt.blurFocusedField` calls.
    ext_blurs: u32,
    /// The agent tab is a background tab of the user's window, whose front
    /// tab (99) is the user's own.
    background: bool,
    /// Every method called, for diagnostics.
    log: Vec<String>,
}

/// The Name field after the denied capture. The first identity probe (the
/// kept-ref check before the step) still sees the original node; from the
/// second one (the resolver's own) on, it is gone or changed, and a
/// substitute node with the same role and name (66) is on the page — exactly
/// what role/name re-anchoring would pick.
#[derive(Default, Clone, Copy, PartialEq)]
enum AfterDenial {
    #[default]
    Same,
    /// The second probe fails.
    ProbeFails,
    /// The original node now has another name.
    Renamed,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Page>>);

impl Fake {
    fn start() -> (Self, String) {
        let fake = Fake(Arc::new(Mutex::new(Page {
            loader: "L1".into(),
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

    fn typed(&self) -> Vec<String> {
        self.0.lock().unwrap().typed.clone()
    }

    fn arm(&self, navigate: bool) {
        let mut p = self.0.lock().unwrap();
        p.deny_capture_after_fill = true;
        p.navigate_on_denial = navigate;
        p.typed.clear();
        p.denials = 0;
    }

    fn after_denial(&self, how: AfterDenial) {
        self.0.lock().unwrap().after_denial = how;
    }

    fn dom_payload_after_denial(&self, payload: Value) {
        self.0.lock().unwrap().dom_payload = Some(payload);
    }

    fn frame_tree_fails_after_denial(&self, message: &str) {
        self.0.lock().unwrap().frame_tree_error = Some(message.to_string());
    }

    fn stay_blocked(&self) {
        self.0.lock().unwrap().stay_blocked = true;
    }

    fn cover_chrome(&self, site_access: bool) {
        let mut p = self.0.lock().unwrap();
        p.covered = true;
        p.site_access = site_access;
    }

    fn grant_site_access(&self) {
        self.0.lock().unwrap().site_access = true;
    }

    fn put_behind_user_tab(&self) {
        let mut p = self.0.lock().unwrap();
        p.background = true;
        p.front_tab = Some(99);
    }

    fn ext_blurs(&self) -> u32 {
        self.0.lock().unwrap().ext_blurs
    }

    /// `(tabs.update calls, temp tabs, blurs)` since the denial.
    fn recovery_footprint(&self) -> (u32, u32, u32) {
        let p = self.0.lock().unwrap();
        (p.tab_updates, p.temp_tabs, p.blurs)
    }

    fn describes_since_denial(&self) -> u32 {
        self.0.lock().unwrap().describes_since_denial
    }

    fn denials(&self) -> u32 {
        self.0.lock().unwrap().denials
    }

    fn ax_node(bid: i64, role: &str, name: &str) -> Value {
        json!({"nodeId": bid.to_string(), "ignored": false,
               "role": {"type": "role", "value": role},
               "name": {"type": "computedString", "value": name},
               "backendDOMNodeId": bid, "parentId": "1", "childIds": []})
    }

    /// `Ok(result)` or `Err(message)` for a CDP error reply.
    fn reply(&self, req: &Value) -> Result<Value, String> {
        let mut p = self.0.lock().unwrap();
        let method = req["method"].as_str().unwrap_or("").to_string();
        let params = &req["params"];
        p.log.push(method.clone());
        if p.denials > 0 {
            let script = format!(
                "{}{}",
                params["expression"].as_str().unwrap_or(""),
                params["functionDeclaration"].as_str().unwrap_or("")
            );
            if script.contains("blur(") {
                p.blurs += 1;
            }
        }
        if p.blocked && req.get("sessionId").is_some() {
            return Err("Cannot access a chrome-extension:// URL of different extension".into());
        }
        Ok(match method.as_str() {
            "Target.getTargets" => {
                let infos: Vec<Value> = (p.created)
                    .then(|| {
                        json!({"targetId": "T1", "type": "page", "title": "Form",
                                    "url": "https://form.test/", "attached": true,
                                    "browserContextId": "C1"})
                    })
                    .into_iter()
                    .collect();
                json!({"targetInfos": infos})
            }
            "Target.createTarget" => {
                if !p.created {
                    p.created = true;
                    json!({"targetId": "T1"})
                } else {
                    // Only the #373 recovery opens another (blank) tab here.
                    p.temp_tabs += 1;
                    json!({"targetId": format!("TMP{}", p.temp_tabs)})
                }
            }
            "Target.closeTarget" => json!({"success": true}),
            // The extension relay (`ABExt.*`): enough for the #373 recovery
            // to run all the way, so a test can see whether it did.
            "ABExt.inspectTab" => {
                let ours =
                    params["targetId"] == json!("T1") || params["sessionId"] == json!("S-T1");
                if ours {
                    json!({"chromeTabId": 11, "windowId": 1, "active": !p.background,
                           "url": "https://form.test/", "title": "Form"})
                } else {
                    json!({"chromeTabId": 12, "windowId": 1, "active": false})
                }
            }
            "ABExt.state" => json!({"ownedTabs": [11, 12]}),
            "ABExt.blurFocusedField" => {
                p.ext_blurs += 1;
                if !p.site_access {
                    return Err("blurFocusedField: no site access (Cannot access contents \
                                of the page); the user grants it once: right-click the \
                                chrome-use icon in Chrome's toolbar → Options → Site \
                                access → \"Allow chrome-use on all sites\""
                        .into());
                }
                p.blocked = false;
                json!({"blurred": 1, "frames": 1})
            }
            "ABExt.call" => {
                let call = format!(
                    "{}.{}",
                    params["namespace"].as_str().unwrap_or(""),
                    params["method"].as_str().unwrap_or("")
                );
                match call.as_str() {
                    "windows.get" => {
                        json!({"result": {"state": "normal", "focused": !p.covered}})
                    }
                    // The profile has a window (#486 checks before a first tab).
                    "windows.getAll" => json!({"result": [{"id": 1, "type": "normal"}]}),
                    "tabs.query" => json!({"result": [{"id": p.front_tab.unwrap_or(11),
                                                       "index": 0, "active": true,
                                                       "windowId": 1}]}),
                    "tabs.get" => json!({"result": {"id": 11, "groupId": -1}}),
                    "tabs.update" => {
                        p.tab_updates += 1;
                        if params["args"][1]["active"] == json!(true) {
                            p.front_tab = params["args"][0].as_i64();
                        }
                        // Hiding the tab closes the blocking frame, unless
                        // the window is covered and already hidden.
                        if !p.covered {
                            p.blocked = false;
                        }
                        json!({"result": {}})
                    }
                    _ => json!({"result": null}),
                }
            }
            "Target.attachToTarget" => json!({"sessionId": "S-T1"}),
            "Target.getTargetInfo" => json!({"targetInfo": {"targetId": "T1", "type": "page",
                "title": "Form", "url": "https://form.test/", "attached": true}}),
            "Browser.getVersion" => json!({"protocolVersion": "1.3", "product": "Chrome/1",
                "revision": "1", "userAgent": "fake", "jsVersion": "1"}),
            "Page.getFrameTree" if p.denials > 0 && p.frame_tree_error.is_some() => {
                return Err(p.frame_tree_error.clone().unwrap_or_default());
            }
            "Page.createIsolatedWorld" => json!({"executionContextId":42}),
            "Page.getFrameTree" => json!({"frameTree": {"frame": {
                "id": "T1", "loaderId": p.loader, "url": "https://form.test/",
                "securityOrigin": "https://form.test", "mimeType": "text/html"}}}),
            "Accessibility.getFullAXTree" => {
                if p.deny_capture_after_fill && !p.typed.is_empty() {
                    p.deny_capture_after_fill = false;
                    p.denials += 1;
                    if p.navigate_on_denial {
                        p.loader = "L2".into();
                    }
                    p.blocked = p.stay_blocked;
                    return Err("debugger_access_denied: Chrome blocked debugger access \
                                (fixture)"
                        .into());
                }
                let changed = p.denials > 0 && p.after_denial != AfterDenial::Same;
                let mut list: Vec<(i64, &str, &str)> = NODES.to_vec();
                if changed {
                    list.retain(|n| n.0 != 56);
                    list.push((66, "textbox", "Name"));
                }
                let mut nodes = vec![json!({"nodeId": "1", "ignored": false,
                    "role": {"type": "role", "value": "RootWebArea"},
                    "name": {"type": "computedString", "value": "Form"},
                    "backendDOMNodeId": 1,
                    "childIds": list.iter().map(|n| n.0.to_string()).collect::<Vec<_>>()})];
                nodes.extend(list.iter().map(|(b, r, n)| Self::ax_node(*b, r, n)));
                json!({"nodes": nodes})
            }
            "Accessibility.getPartialAXTree" => {
                let bid = params["backendNodeId"].as_i64().unwrap_or(0);
                if bid == 56 && p.denials > 0 {
                    p.probes_since_denial += 1;
                    if p.probes_since_denial > 1 {
                        match p.after_denial {
                            AfterDenial::Same => {}
                            AfterDenial::ProbeFails => {
                                return Err("No node with given id found".into())
                            }
                            AfterDenial::Renamed => {
                                return Ok(json!({"nodes": [Self::ax_node(56, "textbox",
                                                                         "Nickname")]}))
                            }
                        }
                    }
                }
                if bid == 66 {
                    return Ok(json!({"nodes": [Self::ax_node(66, "textbox", "Name")]}));
                }
                match NODES.iter().find(|n| n.0 == bid) {
                    Some((b, r, n)) => json!({"nodes": [Self::ax_node(*b, r, n)]}),
                    None => return Err("No node with given id found".into()),
                }
            }
            "DOM.resolveNode" => {
                let bid = params["backendNodeId"].as_i64().unwrap_or(0);
                json!({"object": {"type": "object", "subtype": "node",
                                  "objectId": format!("obj-{bid}")}})
            }
            "DOM.describeNode" => {
                if p.denials > 0 {
                    p.describes_since_denial += 1;
                    if let Some(payload) = p.dom_payload.clone() {
                        return Ok(payload);
                    }
                }
                let bid = params["backendNodeId"].as_i64().unwrap_or(1);
                json!({"node": {"nodeId": 1, "backendNodeId": bid,
                "nodeType": 1, "nodeName": "INPUT", "localName": "input", "nodeValue": "",
                // Match the synthetic fields in DOM.getDocument. Site policy
                // reads these attributes before input instead of guessing that
                // a descriptor with no attributes represents an ordinary field.
                "attributes": ["type", if bid == 55 { "email" } else { "text" }]}})
            }
            // The page as a DOM walk sees it (`snapshot --dom`).
            "DOM.getDocument" => {
                let input = |bid: i64, label: &str, kind: &str| {
                    json!({"nodeId": bid, "nodeType": 1, "nodeName": "INPUT", "localName": "input",
                           "backendNodeId": bid,
                           "attributes": ["type", kind, "aria-label", label], "children": []})
                };
                json!({"root": {"nodeId": 1, "nodeType": 9, "nodeName": "#document",
                    "backendNodeId": 1, "children": [{"nodeId": 2, "nodeType": 1,
                    "nodeName": "BODY", "localName": "body", "backendNodeId": 2,
                    "attributes": [], "children": [input(55, "Email", "email"),
                                                   input(56, "Name", "text")]}]}})
            }
            "Input.insertText" => {
                let text = params["text"].as_str().unwrap_or("").to_string();
                p.typed.push(text);
                json!({})
            }
            "Runtime.callFunctionOn" => {
                let f = params["functionDeclaration"].as_str().unwrap_or("");
                if f.contains("input-trusted") {
                    json!({"result": {"type": "string", "value": "input-trusted"}})
                } else {
                    // A read-back of the field: the last value typed.
                    let value = p.typed.last().cloned().unwrap_or_default();
                    json!({"result": {"type": "object", "value": {"ok": true, "value": value}}})
                }
            }
            "Runtime.evaluate" => {
                let e = params["expression"].as_str().unwrap_or("");
                if e.trim() == "location.href" {
                    json!({"result": {"type": "string", "value": "https://form.test/"}})
                } else {
                    json!({"result": {"type": "undefined"}})
                }
            }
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
            Err(message) => {
                json!({"id": req["id"], "error": {"code": -32000, "message": message}})
            }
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
    session: String,
    cdp: String,
}

impl Daemon {
    fn start(session: &str, cdp: &str) -> Self {
        Self::start_with(session, cdp, &[])
    }

    fn start_with(session: &str, cdp: &str, env: &[(&str, &str)]) -> Self {
        Self::start_full(session, cdp, env, false)
    }

    /// `relay`: the fake is this session's extension relay (its url is the
    /// relay record), so the #373 recovery is armed as in a real Chrome.
    fn start_full(session: &str, cdp: &str, env: &[(&str, &str)], relay_mode: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let sock = tempfile::Builder::new()
            .prefix("cuf")
            .tempdir_in("/tmp")
            .unwrap();
        let relay = tempfile::tempdir().unwrap();
        if relay_mode {
            std::fs::write(relay.path().join("relay-cdp-url"), cdp).unwrap();
        }
        let child = Command::new(BIN)
            .env("AGENT_BROWSER_DAEMON", "1")
            .env("AGENT_BROWSER_SESSION", session)
            .env("AGENT_BROWSER_SOCKET_DIR", sock.path())
            .env("HOME", home.path())
            .env("CHROME_USE_RELAY_DIR", relay.path())
            .env("AGENT_BROWSER_CDP", cdp)
            .env("AGENT_BROWSER_NO_AUTO_RECONNECT", "1")
            .env_remove("AGENT_BROWSER_AUTO_CONNECT")
            .env_remove("AGENT_BROWSER_PROVIDER")
            .env("NO_COLOR", "1")
            .envs(env.iter().copied())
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
            .env_remove("AGENT_BROWSER_AUTO_CONNECT")
            .env_remove("AGENT_BROWSER_PROVIDER")
            .env_remove("AGENT_BROWSER_SESSION")
            .env("NO_COLOR", "1")
            .args(["--session", &self.session, "--json"])
            .args(args)
            .output()
            .expect("run chrome-use")
    }

    /// Connect and take the snapshot whose refs the batch uses.
    fn snapshot(&self) -> String {
        let r = self.send(json!({"id": "l", "action": "tab_list"}));
        assert_eq!(r["success"], true, "fake browser did not connect: {r}");
        let r = self.send(json!({"id": "s", "action": "snapshot", "interactive": true}));
        assert_eq!(r["success"], true, "{r}");
        let text = r["data"]["snapshot"].as_str().unwrap_or("").to_string();
        assert!(text.contains("Email"), "{r}");
        text
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The ref the snapshot printed for `name`.
fn ref_for(snapshot: &str, name: &str) -> String {
    let line = snapshot
        .lines()
        .find(|l| l.contains(&format!("\"{name}\"")))
        .unwrap_or_else(|| panic!("no {name} in {snapshot}"));
    let at = line.find("ref=").expect("a ref") + 4;
    line[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// The capture after `fill --observe` is denied. The fill ran (once), the
/// reply says the observation is unavailable and the refs are kept
/// unverified, and the next batch step resolves its ref after the live check
/// and fills — without the first fill ever being sent again.
#[test]
fn a_denied_after_capture_keeps_refs_for_the_next_batch_step() {
    let (fake, cdp) = Fake::start();
    let d = Daemon::start("capfail-keep", &cdp);
    let snap = d.snapshot();
    let email = ref_for(&snap, "Email");
    let name = ref_for(&snap, "Name");

    fake.arm(false);
    let out = d.cli(&[
        "batch",
        &format!("fill @{email} me@example.test --observe"),
        &format!("fill @{name} Ada"),
    ]);
    let all = text(&out);
    assert_eq!(fake.denials(), 1, "the capture was not denied: {all}");
    assert!(out.status.success(), "{all}");
    assert!(!all.contains("Unknown ref"), "{all}");
    assert!(all.contains("kept-unverified"), "{all}");
    assert!(all.contains("debugger_access_denied"), "{all}");
    // Each fill ran exactly once: the denied observation repeated nothing.
    assert_eq!(fake.typed(), vec!["me@example.test", "Ada"], "{all}");
}

/// The same denial, but the page moved to a new document at that moment (a
/// navigation the agent never saw). The kept ref must not be acted on: the
/// next step is refused, nothing is re-anchored by role or name, and the
/// first fill is still not repeated.
#[test]
fn a_kept_ref_is_refused_after_the_document_changed() {
    let (fake, cdp) = Fake::start();
    let d = Daemon::start("capfail-nav", &cdp);
    let snap = d.snapshot();
    let email = ref_for(&snap, "Email");
    let name = ref_for(&snap, "Name");

    fake.arm(true);
    let out = d.cli(&[
        "batch",
        &format!("fill @{email} me@example.test --observe"),
        &format!("fill @{name} Ada"),
    ]);
    let all = text(&out);
    assert_eq!(fake.denials(), 1, "{all}");
    assert!(all.contains("navigated to a new document"), "{all}");
    assert!(all.contains("Nothing was acted on"), "{all}");
    assert_eq!(fake.typed(), vec!["me@example.test"], "{all}");

    // A fresh snapshot makes the refs ordinary again.
    let snap = d.snapshot();
    let name = ref_for(&snap, "Name");
    let r = d.send(
        json!({"id": "f", "action": "fill", "selector": format!("@{name}"),
                          "value": "Ada"}),
    );
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(fake.typed(), vec!["me@example.test", "Ada"]);
}

/// The kept-ref check before the step confirms the Name field; then, inside
/// the resolver, the field's node is gone (the second probe fails) or has
/// another name, while a substitute node with the same role and name is on
/// the page. A kept ref must not be re-anchored onto it: the step is refused,
/// nothing is typed, and the earlier fill is not sent again. The
/// `AGENT_BROWSER_VERIFY_REF=0` opt-out does not loosen this.
#[test]
fn a_kept_ref_is_never_re_anchored_inside_the_resolver() {
    for (how, label) in [
        (AfterDenial::ProbeFails, "probe-fails"),
        (AfterDenial::Renamed, "renamed"),
    ] {
        for verify_off in [false, true] {
            let (fake, cdp) = Fake::start();
            let session = format!("capfail-{label}-{verify_off}");
            let env: &[(&str, &str)] = if verify_off {
                &[("AGENT_BROWSER_VERIFY_REF", "0")]
            } else {
                &[]
            };
            let d = Daemon::start_with(&session, &cdp, env);
            let snap = d.snapshot();
            let email = ref_for(&snap, "Email");
            let name = ref_for(&snap, "Name");
            fake.arm(false);
            fake.after_denial(how);
            let out = d.cli(&[
                "batch",
                &format!("fill @{email} me@example.test --observe"),
                &format!("fill @{name} Ada"),
            ]);
            let all = text(&out);
            let case = format!("{label}, VERIFY_REF=0: {verify_off}");
            assert_eq!(fake.denials(), 1, "{case}: {all}");
            assert!(all.contains("kept-unverified"), "{case}: {all}");
            assert!(all.contains("Nothing was acted on"), "{case}: {all}");
            assert!(!all.contains("re-anchored"), "{case}: {all}");
            assert_eq!(fake.typed(), vec!["me@example.test"], "{case}: {all}");
        }
    }
}

/// Refs from a DOM-walk snapshot (`snapshot --dom`) that were kept after a
/// denied capture are refused outright, whatever `DOM.describeNode` would
/// say: a detached node, `node: null`, an empty or malformed payload, or a
/// different node with the same name. It is not even asked.
#[test]
fn kept_dom_walk_refs_are_refused_whatever_the_dom_says() {
    let payloads = [
        (
            "detached",
            json!({"node": {"nodeId": 0, "backendNodeId": 56, "nodeType": 1,
                            "nodeName": "INPUT", "localName": "input"}}),
        ),
        ("null node", json!({"node": null})),
        ("empty", json!({})),
        ("malformed", json!({"node": "INPUT"})),
        (
            "substitute",
            json!({"node": {"nodeId": 9, "backendNodeId": 66, "nodeType": 1,
                            "nodeName": "INPUT", "localName": "input",
                            "attributes": ["aria-label", "Name"]}}),
        ),
    ];
    for (label, payload) in payloads {
        let (fake, cdp) = Fake::start();
        let d = Daemon::start(&format!("capfail-dom-{}", label.replace(' ', "-")), &cdp);
        let r = d.send(json!({"id": "l", "action": "tab_list"}));
        assert_eq!(r["success"], true, "{r}");
        let r = d.send(json!({"id": "s", "action": "snapshot", "interactive": true,
                              "dom": true}));
        assert_eq!(r["success"], true, "{r}");
        let snap = r["data"]["snapshot"].as_str().unwrap_or("").to_string();
        let email = ref_for(&snap, "Email");
        let name = ref_for(&snap, "Name");
        fake.arm(false);
        fake.dom_payload_after_denial(payload);
        let out = d.cli(&[
            "batch",
            &format!("fill @{email} me@example.test --observe"),
            &format!("fill @{name} Ada"),
        ]);
        let all = text(&out);
        assert_eq!(fake.denials(), 1, "{label}: {all}");
        assert!(all.contains("kept-unverified"), "{label}: {all}");
        assert!(all.contains("DOM-walk snapshot"), "{label}: {all}");
        assert!(all.contains("Nothing was acted on"), "{label}: {all}");
        assert_eq!(fake.describes_since_denial(), 0, "{label}: {all}");
        assert_eq!(fake.typed(), vec!["me@example.test"], "{label}: {all}");
    }
}

/// On the extension relay, with the tab still blocked after the denied
/// capture: the next step's kept ref cannot be checked, so it is refused —
/// and that refusal is not treated as a blocked command. No tab is hidden
/// (`tabs.update`), no blank tab is opened, nothing is blurred, and nothing
/// runs again. The fill ran once. The explicit `snapshot -i` that follows is
/// an ordinary command, so the existing #373 recovery still serves it, and
/// its fresh refs work.
#[test]
fn on_the_relay_a_kept_ref_refusal_triggers_no_recovery() {
    let (fake, cdp) = Fake::start();
    let d = Daemon::start_full("capfail-relay", &cdp, &[], true);
    let snap = d.snapshot();
    let email = ref_for(&snap, "Email");
    let name = ref_for(&snap, "Name");

    fake.arm(false);
    fake.stay_blocked();
    let out = d.cli(&[
        "batch",
        &format!("fill @{email} me@example.test --observe"),
        &format!("fill @{name} Ada"),
    ]);
    let all = text(&out);
    assert_eq!(fake.denials(), 1, "{all}");
    assert!(all.contains("kept-unverified"), "{all}");
    assert!(all.contains("kept_ref_unverified:"), "{all}");
    // The real cause stays in the message.
    assert!(all.contains("debugger_access_denied"), "{all}");
    assert!(all.contains("Nothing was acted on"), "{all}");
    assert_eq!(fake.recovery_footprint(), (0, 0, 0), "{all}");
    assert_eq!(fake.typed(), vec!["me@example.test"], "{all}");

    // The explicit next step: a fresh snapshot (recovered the #373 way, as
    // before this change), then its refs.
    let out = d.cli(&["snapshot", "-i"]);
    let snap = text(&out);
    assert!(out.status.success(), "{snap}");
    let name = ref_for(&snap, "Name");
    let out = d.cli(&["fill", &format!("@{name}"), "Ada"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(fake.typed(), vec!["me@example.test", "Ada"]);
}

/// On the relay, the resolver's own refusal (its second identity probe
/// fails after the preflight passed) recovers nothing either.
#[test]
fn on_the_relay_a_resolver_refusal_triggers_no_recovery() {
    let (fake, cdp) = Fake::start();
    let d = Daemon::start_full("capfail-relay-probe", &cdp, &[], true);
    let snap = d.snapshot();
    let email = ref_for(&snap, "Email");
    let name = ref_for(&snap, "Name");

    fake.arm(false);
    fake.after_denial(AfterDenial::ProbeFails);
    let out = d.cli(&[
        "batch",
        &format!("fill @{email} me@example.test --observe"),
        &format!("fill @{name} Ada"),
    ]);
    let all = text(&out);
    assert_eq!(fake.denials(), 1, "{all}");
    assert!(all.contains("kept_ref_unverified:"), "{all}");
    assert_eq!(fake.recovery_footprint(), (0, 0, 0), "{all}");
    assert_eq!(fake.typed(), vec!["me@example.test"], "{all}");
}

/// The refusal's machine contract, through the real daemon and the real CLI
/// on the relay: whatever its cause reads like — a timeout, a lost
/// connection, a denial — a kept-ref refusal is `code: kept_ref_unverified`,
/// `retryable: false`. Nothing is written and no recovery runs; the cause
/// stays in the message.
#[test]
fn a_kept_ref_refusal_has_its_own_non_retryable_code_whatever_the_cause() {
    for (label, cause) in [
        ("timeout", "Request timed out waiting for Page.getFrameTree"),
        ("connection", "WebSocket connection closed by the relay"),
        (
            "denied",
            "debugger_access_denied: Chrome blocked debugger access (fixture)",
        ),
    ] {
        let (fake, cdp) = Fake::start();
        let d = Daemon::start_full(&format!("capfail-code-{label}"), &cdp, &[], true);
        let snap = d.snapshot();
        let email = ref_for(&snap, "Email");
        let name = ref_for(&snap, "Name");
        fake.arm(false);
        fake.frame_tree_fails_after_denial(cause);

        let r = d.send(
            json!({"id": "f", "action": "fill", "selector": format!("@{email}"),
                              "value": "me@example.test", "observe": true}),
        );
        assert_eq!(r["success"], true, "{label}: {r}");
        assert_eq!(
            r["data"]["observed"]["refs"]["status"], "kept-unverified",
            "{label}: {r}"
        );

        // The daemon's JSON.
        let r = d.send(
            json!({"id": "n", "action": "fill", "selector": format!("@{name}"),
                              "value": "Ada"}),
        );
        assert_eq!(r["success"], false, "{label}: {r}");
        assert_eq!(r["code"], "kept_ref_unverified", "{label}: {r}");
        assert_eq!(r["retryable"], false, "{label}: {r}");
        let e = r["error"].as_str().unwrap_or("");
        assert!(e.contains(cause), "{label}: the cause is kept: {e}");

        // The CLI's JSON.
        let out = d.cli(&["fill", &format!("@{name}"), "Ada"]);
        let all = text(&out);
        assert!(!out.status.success(), "{label}: {all}");
        let v: Value = serde_json::from_str(all.trim().lines().next().unwrap_or(""))
            .unwrap_or_else(|_| json!({"raw": all}));
        assert_eq!(v["code"], "kept_ref_unverified", "{label}: {all}");
        assert_eq!(v["retryable"], false, "{label}: {all}");

        assert_eq!(fake.recovery_footprint(), (0, 0, 0), "{label}");
        assert_eq!(fake.typed(), vec!["me@example.test"], "{label}");
    }
}

/// #750 follow-up: Chrome is not the frontmost app, so hiding the tab closes
/// nothing. With site access the extension blurs the field instead, and the
/// recovery switches no tab at all; without it the error says what to grant.
#[test]
fn a_covered_window_closes_the_menu_by_blurring_the_field() {
    let (fake, cdp) = Fake::start();
    let d = Daemon::start_full("capfail-covered", &cdp, &[], true);
    let snap = d.snapshot();
    let email = ref_for(&snap, "Email");
    fake.arm(false);
    fake.stay_blocked();
    fake.cover_chrome(true);
    let out = d.cli(&["fill", &format!("@{email}"), "me@example.test", "--observe"]);
    let all = text(&out);
    assert_eq!(fake.denials(), 1, "{all}");
    let out = d.cli(&["snapshot", "-i"]);
    let all = text(&out);
    assert!(out.status.success(), "{all}");
    assert_eq!(fake.ext_blurs(), 1, "{all}");
    let (tab_updates, temp_tabs, _) = fake.recovery_footprint();
    assert_eq!((tab_updates, temp_tabs), (0, 0), "no tab switched: {all}");
}

/// A background tab of the user's window, Chrome in front: the blur gets
/// the first try there too, so neither window has a tab switched.
#[test]
fn a_background_tab_closes_the_menu_by_blurring_the_field() {
    let (fake, cdp) = Fake::start();
    let d = Daemon::start_full("capfail-bg", &cdp, &[], true);
    let snap = d.snapshot();
    let email = ref_for(&snap, "Email");
    fake.arm(false);
    fake.stay_blocked();
    fake.grant_site_access();
    fake.put_behind_user_tab();
    let out = d.cli(&["fill", &format!("@{email}"), "me@example.test", "--observe"]);
    let all = text(&out);
    assert_eq!(fake.denials(), 1, "{all}");
    let out = d.cli(&["snapshot", "-i"]);
    let all = text(&out);
    assert!(out.status.success(), "{all}");
    assert_eq!(fake.ext_blurs(), 1, "{all}");
    let (tab_updates, temp_tabs, _) = fake.recovery_footprint();
    assert_eq!((tab_updates, temp_tabs), (0, 0), "no tab switched: {all}");
}

#[test]
fn a_covered_window_without_site_access_names_the_option() {
    let (fake, cdp) = Fake::start();
    let d = Daemon::start_full("capfail-covered-noaccess", &cdp, &[], true);
    let snap = d.snapshot();
    let email = ref_for(&snap, "Email");
    fake.arm(false);
    fake.stay_blocked();
    fake.cover_chrome(false);
    let _ = d.cli(&["fill", &format!("@{email}"), "me@example.test", "--observe"]);
    let out = d.cli(&["snapshot", "-i"]);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(fake.ext_blurs() >= 1, "{all}");
    assert!(all.contains("Chrome is not the window in front"), "{all}");
    assert!(all.contains("Allow chrome-use on all sites"), "{all}");
}

#[test]
fn a_background_tab_without_site_access_names_the_option_too() {
    // The agent tab behind the user's tab, Chrome covered: the recovery that
    // leaves the user's window alone fails too, and its error still says why
    // taking focus out of the field did not work.
    let (fake, cdp) = Fake::start();
    let d = Daemon::start_full("capfail-bg-noaccess", &cdp, &[], true);
    let snap = d.snapshot();
    let email = ref_for(&snap, "Email");
    fake.arm(false);
    fake.stay_blocked();
    fake.cover_chrome(false);
    fake.put_behind_user_tab();
    let _ = d.cli(&["fill", &format!("@{email}"), "me@example.test", "--observe"]);
    let out = d.cli(&["snapshot", "-i"]);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(fake.ext_blurs() >= 1, "{all}");
    assert!(
        all.contains("Taking focus out of the field did not close it either"),
        "{all}"
    );
    assert!(all.contains("Allow chrome-use on all sites"), "{all}");
}
