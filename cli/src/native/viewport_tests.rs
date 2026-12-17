//! `viewport` reads the page back after the override and fails when the page
//! did not take the requested size. Numbers are the ones real Chrome 159
//! reported for each case.
use super::*;
use crate::native::browser::PageInfo;
use futures_util::{SinkExt, StreamExt};
use std::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

fn reading(
    inner: (i64, i64),
    outer: (i64, i64),
    dpr: f64,
    visual: (i64, i64),
) -> Option<ViewportReading> {
    Some(ViewportReading {
        inner,
        outer: Some(outer),
        device_pixel_ratio: Some(dpr),
        visual: Some(visual),
    })
}

#[test]
fn desktop_passes_only_on_the_exact_inner_size() {
    // 100% zoom; with a classic scrollbar clientWidth and the visual viewport
    // are 1265, which must not count against it.
    for visual in [(1280, 800), (1265, 800)] {
        let r = reading((1280, 800), (1100, 663), 1.0, visual);
        assert_eq!(viewport_mismatch((1280, 800), 1.0, false, r), None);
    }
    // `--dpr 2`, and a DPR-2 screen pinned to 1 by the override.
    let r = reading((1280, 800), (1100, 663), 2.0, (1280, 800));
    assert_eq!(viewport_mismatch((1280, 800), 2.0, false, r), None);
    // Desktop never accepts the outer size: that is the window, not the page.
    let r = reading((1024, 640), (1280, 800), 1.25, (1024, 640));
    assert!(viewport_mismatch((1280, 800), 1.0, false, r).is_some());
}

#[test]
fn desktop_mismatch_names_the_browser_zoom() {
    for (inner, dpr, scale, percent) in [
        ((1024, 640), 1.25, 1.0, "125%"),
        ((853, 533), 1.5, 1.0, "150%"),
        ((1164, 727), 1.1, 1.0, "110%"),
        ((1422, 888), 0.9, 1.0, "90%"),
        // `viewport 1280 800 --dpr 2` at 125% zoom.
        ((1024, 640), 2.5, 2.0, "125%"),
    ] {
        let r = reading(inner, (1100, 607), dpr, inner);
        let error = viewport_mismatch((1280, 800), scale, false, r).unwrap();
        let (w, h) = inner;
        assert!(error.starts_with("viewport_not_applied:"), "{error}");
        assert!(error.contains(&format!("lays out at {w}x{h}")), "{error}");
        assert!(
            error.contains(&format!("Browser zoom on this tab is {percent}")),
            "{error}"
        );
        assert!(error.contains("Ctrl+0"), "{error}");
    }
}

#[test]
fn a_mismatch_the_zoom_does_not_explain_says_so() {
    // DPR says 100%: not zoom.
    let r = reading((1100, 663), (1100, 663), 1.0, (1100, 663));
    let error = viewport_mismatch((1280, 800), 1.0, false, r).unwrap();
    assert!(error.contains("did not take"), "{error}");
    assert!(!error.contains("zoom"), "{error}");
    // DPR says 125% but the size does not shrink by it.
    let r = reading((1100, 663), (1100, 663), 1.25, (1100, 663));
    let error = viewport_mismatch((1280, 800), 1.0, false, r).unwrap();
    assert!(!error.contains("zoom"), "{error}");
}

#[test]
fn mobile_accepts_the_fallback_layout_of_a_page_without_meta_viewport() {
    // No meta viewport: a 980px layout viewport zoomed out to 390 wide.
    let r = reading((980, 2121), (390, 844), 1.0, (390, 844));
    assert_eq!(viewport_mismatch((390, 844), 1.0, true, r), None);
    // With a meta viewport it is exact.
    let r = reading((390, 844), (390, 844), 1.0, (390, 844));
    assert_eq!(viewport_mismatch((390, 844), 1.0, true, r), None);
    // Either the screen or the scaled visual viewport is enough.
    let r = reading((980, 2121), (1100, 663), 1.0, (390, 844));
    assert_eq!(viewport_mismatch((390, 844), 1.0, true, r), None);
    let r = reading((980, 2121), (390, 844), 1.0, (980, 2121));
    assert_eq!(viewport_mismatch((390, 844), 1.0, true, r), None);
    // Nothing at the requested size: a failure, with no zoom advice.
    let r = reading((1100, 663), (1100, 663), 1.25, (1100, 663));
    let error = viewport_mismatch((390, 844), 1.0, true, r).unwrap();
    assert!(error.starts_with("viewport_not_applied:"), "{error}");
    assert!(!error.contains("zoom"), "{error}");
}

#[test]
fn an_unreadable_page_is_not_reported_as_success() {
    let error = viewport_mismatch((1280, 800), 1.0, false, None).unwrap();
    assert!(error.starts_with("viewport_unverified:"), "{error}");
}

#[test]
fn readback_parses_what_the_page_returns() {
    let r = ViewportReading::from_value(&json!([980, 2121, 390, 844, 1, 390.0002, 843.9998]));
    assert_eq!(r, reading((980, 2121), (390, 844), 1.0, (390, 844)));
    let r = ViewportReading::from_value(&json!([1280, 800, 1100, 663, 1.25, null, null])).unwrap();
    assert_eq!(r.visual, None);
    assert_eq!(ViewportReading::from_value(&json!(null)), None);
}

/// A fake CDP endpoint: Runtime.evaluate answers `page` on the tab's own
/// session and `frame` on the iframe's.
async fn fixture(
    page: Value,
    frame: Value,
) -> (
    DaemonState,
    Arc<Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let request: Value = serde_json::from_str(&raw).unwrap();
            seen.lock().unwrap().push(request.clone());
            let result = match request["method"].as_str().unwrap() {
                "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"main"}}}),
                "Page.createIsolatedWorld" => json!({"executionContextId":41}),
                "Runtime.evaluate" if request["sessionId"] == "iframe-session" => {
                    json!({"result":{"type":"object","value":frame}})
                }
                "Runtime.evaluate" => json!({"result":{"type":"object","value":page}}),
                _ => json!({}),
            };
            let mut response = json!({"id":request["id"],"result":result});
            if let Some(session) = request.get("sessionId") {
                response["sessionId"] = session.clone();
            }
            if ws.send(Message::Text(response.to_string())).await.is_err() {
                break;
            }
        }
    });
    let page = PageInfo {
        tab_id: 1,
        label: None,
        target_id: "target".into(),
        session_id: "session".into(),
        url: "https://fixture.test/".into(),
        title: "Fixture".into(),
        target_type: "page".into(),
    };
    let mut browser = BrowserManager::for_test(&url, vec![page]).await;
    browser.reown_target("target").unwrap();
    let mut state = DaemonState::new();
    state.browser = Some(browser);
    (state, log, server)
}

fn methods(log: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .map(|r| r["method"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn viewport_succeeds_when_the_page_takes_the_size() {
    let (mut state, log, server) =
        fixture(json!([1280, 800, 1100, 663, 1, 1265, 800]), json!(null)).await;
    let out = handle_viewport(&json!({"width":1280,"height":800}), &mut state)
        .await
        .unwrap();
    assert_eq!(out["width"], 1280);
    assert_eq!(state.viewport, Some((1280, 800, 1.0, false)));
    let sent = methods(&log);
    assert_eq!(sent[0], "Emulation.setDeviceMetricsOverride");
    assert!(sent.contains(&"Runtime.evaluate".to_string()), "{sent:?}");
    server.abort();
}

#[tokio::test]
async fn viewport_fails_loudly_at_125_percent_zoom() {
    let (mut state, _log, server) =
        fixture(json!([1024, 640, 1100, 607, 1.25, 1024, 640]), json!(null)).await;
    let error = handle_viewport(&json!({"width":1280,"height":800}), &mut state)
        .await
        .unwrap_err();
    assert!(error.starts_with("viewport_not_applied:"), "{error}");
    assert!(error.contains("1024x640"), "{error}");
    assert!(error.contains("125%"), "{error}");
    assert_eq!(state.viewport, None);
    server.abort();
}

#[tokio::test]
async fn mobile_viewport_on_a_page_without_meta_viewport_succeeds() {
    let (mut state, _log, server) =
        fixture(json!([980, 2121, 390, 844, 1, 390.0, 844.0]), json!(null)).await;
    handle_viewport(&json!({"width":390,"height":844,"mobile":true}), &mut state)
        .await
        .unwrap();
    assert_eq!(state.viewport, Some((390, 844, 1.0, true)));
    server.abort();
}

#[tokio::test]
async fn viewport_reads_the_top_level_page_even_with_a_frame_selected() {
    // The selected iframe is 300x150; only the page's own size is the viewport.
    let (mut state, log, server) = fixture(
        json!([1280, 800, 1100, 663, 1, 1280, 800]),
        json!([300, 150, 1100, 663, 1, 300, 150]),
    )
    .await;
    state.active_frame_id = Some("child-frame".into());
    state
        .iframe_sessions
        .insert("child-frame".into(), "iframe-session".into());
    handle_viewport(&json!({"width":1280,"height":800}), &mut state)
        .await
        .unwrap();
    for request in log.lock().unwrap().iter() {
        assert_ne!(request["sessionId"], "iframe-session", "{request}");
    }
    server.abort();
}

#[tokio::test]
async fn a_size_of_zero_is_refused_before_anything_is_sent() {
    for (w, h) in [(0, 0), (1280, 0), (0, 800), (-1, 800)] {
        let (mut state, log, server) = fixture(json!(null), json!(null)).await;
        let error = handle_viewport(&json!({"width":w,"height":h}), &mut state)
            .await
            .unwrap_err();
        assert!(error.starts_with("viewport_invalid_size:"), "{error}");
        assert!(methods(&log).is_empty(), "{:?}", methods(&log));
        server.abort();
    }
}

#[tokio::test]
async fn reset_does_not_read_the_page_back() {
    // A page that would fail every check: reset must not look at it.
    let (mut state, log, server) = fixture(json!(null), json!(null)).await;
    state.viewport = Some((1280, 800, 1.0, false));
    let out = handle_viewport(&json!({"reset":true}), &mut state)
        .await
        .unwrap();
    assert_eq!(out, json!({"reset":true}));
    assert_eq!(state.viewport, None);
    assert!(!methods(&log).contains(&"Runtime.evaluate".to_string()));
    server.abort();
}
