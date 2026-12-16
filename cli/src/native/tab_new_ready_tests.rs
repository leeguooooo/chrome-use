//! `tab new <url>` over the relay: the reply describes the requested page,
//! not the tab's initial `about:blank`; closing the session's leftover blank
//! scratch does not mix up which page the reply describes; and a tab opened
//! for a page is never taken for that scratch later.

use super::*;
use futures_util::SinkExt;
use std::collections::VecDeque;
use tokio_tungstenite::tungstenite::Message;

struct RelayGuard;
impl Drop for RelayGuard {
    fn drop(&mut self) {
        relay_for_test(false);
    }
}

/// How the next created tab loads: it shows its initial `about:blank` to
/// `blank_probes` ready probes (forever with `None`), then `url` and `title`.
struct Load {
    url: &'static str,
    title: &'static str,
    blank_probes: Option<u32>,
}

struct Tab {
    load: Load,
    probes: u32,
}

impl Tab {
    fn loaded(&self) -> bool {
        self.load.blank_probes.is_some_and(|n| self.probes >= n)
    }
}

#[derive(Default)]
struct Relay {
    loads: VecDeque<Load>,
    tabs: HashMap<String, Tab>,
    created: u32,
    closed: Vec<String>,
}

impl Relay {
    fn respond(&mut self, req: &Value) -> Value {
        let params = &req["params"];
        let session = req["sessionId"].as_str().unwrap_or("");
        let result = match req["method"].as_str().unwrap_or("") {
            "ABExt.call" if params["namespace"] == "windows" => {
                json!({"result":[{"id":1,"type":"normal"}]})
            }
            "Target.createTarget" => {
                self.created += 1;
                let target = format!("T{}", self.created);
                let load = self.loads.pop_front().expect("a planned load per tab");
                self.tabs.insert(target.clone(), Tab { load, probes: 0 });
                json!({"targetId": target})
            }
            "Target.attachToTarget" => {
                let n: u32 = params["targetId"].as_str().unwrap()[1..].parse().unwrap();
                json!({"sessionId": format!("cb-tab-{}", 10 + n)})
            }
            // chrome-use's own reads run in an isolated world.
            "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"main"}}}),
            "Page.createIsolatedWorld" => json!({"executionContextId":42}),
            "Target.closeTarget" => {
                self.closed
                    .push(params["targetId"].as_str().unwrap().to_string());
                json!({"success": true})
            }
            "Runtime.evaluate" => {
                let n: u32 = session
                    .strip_prefix("cb-tab-")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                let tab = self.tabs.get_mut(&format!("T{}", n.saturating_sub(10)));
                let expression = params["expression"].as_str().unwrap_or("");
                let value = match tab {
                    None => Value::Null,
                    Some(tab) => {
                        let loaded = tab.loaded();
                        let href = if loaded { tab.load.url } else { "about:blank" };
                        if expression.contains("document.readyState") {
                            tab.probes += 1;
                            // The initial about:blank is already "complete".
                            if expression.contains("location.href") {
                                json!(format!("complete {href}"))
                            } else {
                                json!("complete")
                            }
                        } else if expression == "location.href" {
                            json!(href)
                        } else if expression == "document.title" {
                            json!(if loaded { tab.load.title } else { "" })
                        } else {
                            Value::Null
                        }
                    }
                };
                match value {
                    Value::String(_) => json!({"result":{"type":"string","value":value}}),
                    _ => json!({"result":{"type":"undefined"}}),
                }
            }
            _ => json!({}),
        };
        let mut reply = json!({"id": req["id"], "result": result});
        if let Some(sid) = req.get("sessionId") {
            reply["sessionId"] = sid.clone();
        }
        reply
    }
}

/// A relay session whose daemon already holds its connect-time blank scratch.
async fn relay_with_scratch(
    loads: Vec<Load>,
) -> (
    BrowserManager,
    Arc<std::sync::Mutex<Relay>>,
    tokio::task::JoinHandle<()>,
) {
    relay_for_test(true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let relay = Arc::new(std::sync::Mutex::new(Relay {
        loads: loads.into(),
        ..Default::default()
    }));
    let shared = relay.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let reply = shared.lock().unwrap().respond(&req);
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });
    let scratch = PageInfo {
        tab_id: 1,
        label: None,
        target_id: "scratch".into(),
        session_id: "cb-tab-9".into(),
        url: "about:blank".into(),
        title: String::new(),
        target_type: "page".into(),
    };
    let mut browser = BrowserManager::for_test(&url, vec![scratch]).await;
    browser.created_targets.insert("scratch".into());
    (browser, relay, server)
}

fn open_targets(browser: &BrowserManager) -> Vec<&str> {
    browser.pages.iter().map(|p| p.target_id.as_str()).collect()
}

#[tokio::test]
async fn tab_new_reports_the_page_not_the_initial_blank() {
    let (mut browser, relay, server) = relay_with_scratch(vec![
        Load {
            url: "http://site.test/a",
            title: "Page A",
            blank_probes: Some(0),
        },
        // Two ready probes still see the tab's initial about:blank.
        Load {
            url: "http://site.test/b",
            title: "Page B",
            blank_probes: Some(2),
        },
    ])
    .await;
    let _guard = RelayGuard;
    browser
        .tab_new(Some("http://site.test/a"), None)
        .await
        .unwrap();

    let reply = browser
        .tab_new(Some("http://site.test/b"), None)
        .await
        .unwrap();
    assert_eq!(reply["url"], "http://site.test/b", "{reply}");
    assert_eq!(reply["title"], "Page B", "{reply}");
    assert!(reply.get("warning").is_none(), "{reply}");
    assert!(relay.lock().unwrap().tabs["T2"].probes >= 3);
    server.abort();
}

#[tokio::test]
async fn tab_new_that_closes_the_scratch_reports_its_own_page() {
    // A redirect that has already landed when `tab new` reads the tab.
    let (mut browser, relay, server) = relay_with_scratch(vec![Load {
        url: "http://site.test/final",
        title: "Final Landing",
        blank_probes: Some(0),
    }])
    .await;
    let _guard = RelayGuard;
    let reply = browser
        .tab_new(Some("http://site.test/redirect"), None)
        .await
        .unwrap();
    assert_eq!(relay.lock().unwrap().closed, vec!["scratch"]);
    assert_eq!(reply["targetId"], "T1", "{reply}");
    assert_eq!(reply["url"], "http://site.test/final", "{reply}");
    assert_eq!(reply["title"], "Final Landing", "{reply}");
    assert_eq!(reply["total"], 1, "{reply}");
    assert_eq!(open_targets(&browser), vec!["T1"]);
    assert_eq!(browser.active_target_id().unwrap(), "T1");
    server.abort();
}

#[tokio::test]
async fn tab_new_keeps_the_sessions_previous_tabs_open() {
    let load = |url, blank_probes| Load {
        url,
        title: "Article",
        blank_probes: Some(blank_probes),
    };
    let (mut browser, relay, server) = relay_with_scratch(vec![
        load("http://site.test/1", 2),
        load("http://site.test/2", 2),
        load("http://site.test/3", 0),
    ])
    .await;
    let _guard = RelayGuard;
    let mut totals = Vec::new();
    for url in [
        "http://site.test/1",
        "http://site.test/2",
        "http://site.test/3",
    ] {
        let reply = browser.tab_new(Some(url), None).await.unwrap();
        assert_eq!(reply["url"], url, "{reply}");
        totals.push(reply["total"].as_u64().unwrap());
    }
    assert_eq!(totals, vec![1, 2, 3]);
    assert_eq!(relay.lock().unwrap().closed, vec!["scratch"]);
    assert_eq!(open_targets(&browser), vec!["T1", "T2", "T3"]);
    server.abort();
}

#[tokio::test]
async fn tab_new_still_blank_warns_and_is_never_closed_as_scratch() {
    let (mut browser, relay, server) = relay_with_scratch(vec![
        // Still on its initial about:blank when the wait ends.
        Load {
            url: "http://slow.test/",
            title: "Slow",
            blank_probes: None,
        },
        Load {
            url: "http://site.test/next",
            title: "Next",
            blank_probes: Some(0),
        },
    ])
    .await;
    let _guard = RelayGuard;
    let slow = browser
        .tab_new(Some("http://slow.test/"), None)
        .await
        .unwrap();
    assert_eq!(slow["url"], "about:blank", "{slow}");
    let warning = slow["warning"].as_str().unwrap_or_default();
    assert!(warning.contains("has not left about:blank"), "{slow}");
    assert!(warning.contains("http://slow.test/"), "{slow}");

    let next = browser
        .tab_new(Some("http://site.test/next"), None)
        .await
        .unwrap();
    assert_eq!(next["total"], 2, "{next}");
    assert_eq!(relay.lock().unwrap().closed, vec!["scratch"]);
    assert_eq!(open_targets(&browser), vec!["T1", "T2"]);
    server.abort();
}

#[test]
fn ready_probe_waits_for_the_requested_page() {
    let page = "https://example.test/";
    assert!(!new_tab_document_ready("complete about:blank", page));
    assert!(!new_tab_document_ready(
        "loading https://example.test/",
        page
    ));
    assert!(!new_tab_document_ready("complete", page));
    assert!(new_tab_document_ready(
        "interactive https://example.test/",
        page
    ));
    assert!(new_tab_document_ready(
        "complete https://example.test/",
        page
    ));
    // An error page is a page too: the wait is over.
    assert!(new_tab_document_ready(
        "complete chrome-error://chromewebdata/",
        page
    ));
    // A blank page asked for is ready as soon as it is there.
    assert!(new_tab_document_ready(
        "complete chrome://newtab/",
        "chrome://newtab/"
    ));
}

#[test]
fn still_blank_warning_only_for_a_page_that_has_not_arrived() {
    assert!(new_tab_still_blank_warning("https://example.test/", "about:blank").is_some());
    assert!(
        new_tab_still_blank_warning("https://example.test/", "https://example.test/").is_none()
    );
    assert!(new_tab_still_blank_warning("chrome://newtab/", "chrome://newtab/").is_none());
}
