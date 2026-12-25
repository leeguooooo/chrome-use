//! Open a clicked `target=_blank` link in a background tab with the request
//! Chrome's own click would send (#908).
//!
//! A tab chrome-use creates has no page behind it, so a navigation started
//! from outside counts as cross-site and loses `SameSite=Strict` cookies.
//! The clicked page is what makes the native request same-site. So the new
//! tab first gets a stand-in for that page: an empty document at the clicked
//! page's URL, with its referrer policy, answered locally through the CDP
//! `Fetch` domain. Nothing about it reaches the network, a service worker or
//! the HTTP cache, and none of the page's scripts run. The link is then
//! followed from that document with `location.replace`.
//!
//! Measured on Chrome against the same links clicked natively: same cookies,
//! `Referer`, `document.referrer` and `window.opener` for a same-origin link, a
//! subdomain, another site, and another site that redirects back.
//! `history.length` is 2 instead of 1, and a same-origin destination can see
//! the stand-in as `navigation.activation.from`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::RwLock;

use super::cdp::client::CdpClient;
use super::popup_guard::InterceptedLink;

/// How long the stand-in may take to load. It never touches the network.
const LOAD_LIMIT: Duration = Duration::from_secs(5);

/// The one document request the fetch handler answers with the stand-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandIn {
    session_id: String,
    url: String,
    policy: String,
    served: bool,
}

/// Shared between the click and the daemon's fetch handler.
pub type Slot = Arc<RwLock<Option<StandIn>>>;

impl StandIn {
    /// `None` when the clicked document has no http(s) URL to stand in for.
    pub fn new(session_id: &str, link: &InterceptedLink) -> Option<Self> {
        let url = url::Url::parse(&link.referrer).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Some(Self {
            session_id: session_id.to_string(),
            url: url.to_string(),
            policy: link.policy.clone(),
            served: false,
        })
    }

    fn matches(&self, session_id: &str, url: &str, resource_type: &str) -> bool {
        !self.served
            && self.session_id == session_id
            && resource_type.eq_ignore_ascii_case("document")
            && self.url == url
    }

    fn fulfill_params(&self, request_id: &str) -> Value {
        let mut headers = vec![
            json!({ "name": "Content-Type", "value": "text/html; charset=utf-8" }),
            json!({ "name": "Cache-Control", "value": "no-store" }),
        ];
        if !self.policy.is_empty() {
            headers.push(json!({ "name": "Referrer-Policy", "value": self.policy }));
        }
        json!({
            "requestId": request_id,
            "responseCode": 200,
            "responsePhrase": "OK",
            "responseHeaders": headers,
            "body": "",
        })
    }
}

/// Answer a paused request if it is the stand-in's. Called by the fetch
/// handler before routes and filters; each stand-in is served once.
pub async fn serve(
    client: &CdpClient,
    slot: &Slot,
    session_id: &str,
    request_id: &str,
    url: &str,
    resource_type: &str,
) -> bool {
    let params = {
        let mut slot = slot.write().await;
        match slot.as_mut() {
            Some(s) if s.matches(session_id, url, resource_type) => {
                s.served = true;
                s.fulfill_params(request_id)
            }
            _ => return false,
        }
    };
    let _ = client
        .send_command("Fetch.fulfillRequest", Some(params), Some(session_id))
        .await;
    true
}

/// Load the stand-in for `link`'s page in `session_id`, a blank tab this
/// session created. `restore_fetch` is the session's own `Fetch.enable`
/// parameters (routes, headers), put back afterwards. On `Err` the tab is
/// not on the stand-in; interception is off either way.
pub async fn load(
    client: &CdpClient,
    slot: &Slot,
    session_id: &str,
    link: &InterceptedLink,
    restore_fetch: Option<Value>,
) -> Result<(), String> {
    let stand_in =
        StandIn::new(session_id, link).ok_or("the clicked document has no http(s) URL")?;
    let url = stand_in.url.clone();
    *slot.write().await = Some(stand_in);
    let loaded = tokio::time::timeout(LOAD_LIMIT, load_inner(client, slot, session_id, link, &url))
        .await
        .unwrap_or_else(|_| Err("the stand-in page did not load in time".to_string()));
    *slot.write().await = None;
    // The link itself must load normally, service worker included.
    let restored = match restore_fetch {
        Some(params) => client.send_command("Fetch.enable", Some(params), Some(session_id)),
        None => client.send_command("Fetch.disable", None, Some(session_id)),
    }
    .await;
    let worker = client
        .send_command(
            "Network.setBypassServiceWorker",
            Some(json!({ "bypass": false })),
            Some(session_id),
        )
        .await;
    loaded?;
    restored?;
    worker?;
    Ok(())
}

async fn load_inner(
    client: &CdpClient,
    slot: &Slot,
    session_id: &str,
    link: &InterceptedLink,
    url: &str,
) -> Result<(), String> {
    // A service worker would answer (or be told of) the navigation before
    // the interception sees it.
    client
        .send_command(
            "Network.setBypassServiceWorker",
            Some(json!({ "bypass": true })),
            Some(session_id),
        )
        .await?;
    client
        .send_command(
            "Fetch.enable",
            Some(json!({ "patterns": [
                { "urlPattern": "*", "resourceType": "Document", "requestStage": "Request" }
            ] })),
            Some(session_id),
        )
        .await?;
    // With a referrer the extension relay sends this through the debugger
    // rather than chrome.tabs.update.
    client
        .send_command(
            "Page.navigate",
            Some(json!({
                "url": url,
                "referrer": link.referrer,
                "referrerPolicy": super::popup_guard::cdp_referrer_policy(&link.policy),
            })),
            Some(session_id),
        )
        .await?;
    let started = Instant::now();
    let expected = serde_json::to_string(url).map_err(|e| e.to_string())?;
    let probe = format!("document.readyState === 'complete' && document.URL === {expected}");
    while started.elapsed() < LOAD_LIMIT {
        let served = slot.read().await.as_ref().is_some_and(|s| s.served);
        if served {
            let ready = client
                .send_command(
                    "Runtime.evaluate",
                    Some(json!({ "expression": probe, "returnByValue": true })),
                    Some(session_id),
                )
                .await;
            if ready.is_ok_and(|v| v.pointer("/result/value") == Some(&Value::Bool(true))) {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err("the stand-in page did not load".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(referrer: &str, policy: &str) -> InterceptedLink {
        InterceptedLink {
            url: "https://www.example.com/next".into(),
            referrer: referrer.into(),
            policy: policy.into(),
            policy_source: "header".into(),
        }
    }

    #[test]
    fn stands_in_only_for_an_http_document() {
        assert!(StandIn::new("S", &link("https://www.example.com/a?b=1", "")).is_some());
        for referrer in ["", "about:srcdoc", "blob:https://example.com/x"] {
            assert!(
                StandIn::new("S", &link(referrer, "")).is_none(),
                "{referrer}"
            );
        }
    }

    #[test]
    fn matches_only_its_own_document_request_once() {
        let url = "https://www.example.com/a?b=1";
        let mut s = StandIn::new("S", &link(url, "")).unwrap();
        assert!(s.matches("S", url, "Document"));
        assert!(!s.matches("OTHER", url, "Document"));
        assert!(!s.matches("S", "https://www.example.com/next", "Document"));
        assert!(!s.matches("S", url, "Script"));
        s.served = true;
        assert!(!s.matches("S", url, "Document"));
    }

    #[test]
    fn carries_the_pages_referrer_policy() {
        let policy = |p: &str| {
            StandIn::new("S", &link("https://www.example.com/", p))
                .unwrap()
                .fulfill_params("R")["responseHeaders"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["name"] == "Referrer-Policy")
                .map(|h| h["value"].clone())
        };
        assert_eq!(policy("no-referrer"), Some(json!("no-referrer")));
        assert_eq!(policy(""), None);
    }
}
