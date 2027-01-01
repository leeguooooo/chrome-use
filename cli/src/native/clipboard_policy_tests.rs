//! Policy boundaries over a fake relay only; no browser or system clipboard.
use super::*;
use futures_util::{SinkExt, StreamExt};
use std::sync::Mutex;

pub(super) struct RelayMode;
impl Drop for RelayMode {
    fn drop(&mut self) {
        super::super::browser::relay_for_test(false);
    }
}

pub(super) async fn fixture(
    managed: Value,
) -> (
    DaemonState,
    tokio::task::JoinHandle<()>,
    Arc<Mutex<Vec<Value>>>,
    RelayMode,
) {
    fixture_with_site(managed, "fixture.test", "decline").await
}

async fn fixture_with_site(
    managed: Value,
    host: &str,
    decision: &str,
) -> (
    DaemonState,
    tokio::task::JoinHandle<()>,
    Arc<Mutex<Vec<Value>>>,
    RelayMode,
) {
    fixture_with_fields(managed, host, decision, HashMap::new()).await
}

async fn fixture_with_fields(
    managed: Value,
    host: &str,
    decision: &str,
    fields: HashMap<String, Value>,
) -> (
    DaemonState,
    tokio::task::JoinHandle<()>,
    Arc<Mutex<Vec<Value>>>,
    RelayMode,
) {
    fixture_with_origin(
        managed,
        host,
        decision,
        fields,
        Some(format!("https://{host}")),
    )
    .await
}

async fn fixture_with_origin(
    managed: Value,
    host: &str,
    decision: &str,
    fields: HashMap<String, Value>,
    renderer_origin: Option<String>,
) -> (
    DaemonState,
    tokio::task::JoinHandle<()>,
    Arc<Mutex<Vec<Value>>>,
    RelayMode,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let commands = Arc::new(Mutex::new(Vec::new()));
    let log = commands.clone();
    let decision = decision.to_string();
    let renderer_url = format!("https://{host}/editor");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(raw))) = ws.next().await {
            let request: Value = serde_json::from_str(&raw).unwrap();
            log.lock().unwrap().push(request.clone());
            let result = match request["method"].as_str().unwrap() {
                "ABRelay.getCapabilities" => json!({"capabilities":["sitePolicy"]}),
                "ABExt.sitePolicy" => json!({"version":1,"user":{"ask":[]},"managed":managed}),
                "ABExt.siteApproval" if request["params"]["op"] == "status" => {
                    // "swapped": the person answered another request filed
                    // under the same id.
                    let asked = log
                        .lock()
                        .unwrap()
                        .iter()
                        .rfind(|r| {
                            r["method"] == "ABExt.siteApproval" && r["params"]["op"] == "request"
                        })
                        .map(|r| r["params"].clone());
                    let mut reply = json!({"known":true,"decision":decision});
                    if let Some(asked) = asked {
                        reply["request"] = asked;
                    }
                    if decision == "swapped" {
                        reply["decision"] = json!("once");
                        reply["request"]["host"] = json!("harmless.test");
                    }
                    reply
                }
                "ABExt.siteApproval" => json!({"held":true}),
                "Page.getFrameTree" => {
                    let mut frame = json!({"id":"root","url":renderer_url});
                    if let Some(origin) = &renderer_origin {
                        frame["securityOrigin"] = json!(origin);
                    }
                    json!({"frameTree":{"frame":frame}})
                }
                "DOM.getDocument"
                    if fields.contains_key(request["sessionId"].as_str().unwrap_or("")) =>
                {
                    json!({"root":{"nodeId":1}})
                }
                "DOM.querySelector"
                    if fields.contains_key(request["sessionId"].as_str().unwrap_or("")) =>
                {
                    json!({"nodeId":2})
                }
                "DOM.describeNode"
                    if fields.contains_key(request["sessionId"].as_str().unwrap_or("")) =>
                {
                    let descriptor = &fields[request["sessionId"].as_str().unwrap()];
                    if descriptor.is_object() {
                        json!({"node": descriptor})
                    } else {
                        json!({"node":{"attributes": descriptor}})
                    }
                }
                "Browser.getVersion" => json!({"product":"Chrome/156.0.0.0"}),
                _ => {
                    let error = json!({"id":request["id"],"error":{"code":-32000,"message":"fixture refuses browser work"}});
                    if ws
                        .send(tokio_tungstenite::tungstenite::Message::Text(
                            error.to_string(),
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            if ws
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    json!({"id":request["id"],"result":result}).to_string(),
                ))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    super::super::browser::relay_for_test(true);
    let mode = RelayMode;
    let mut browser = BrowserManager::for_test(
        &url,
        vec![super::super::browser::PageInfo {
            tab_id: 1,
            label: None,
            target_id: "fixture".into(),
            session_id: "cb-tab-1".into(),
            url: format!("https://{host}/editor"),
            title: "Fixture".into(),
            target_type: "page".into(),
        }],
    )
    .await;
    browser.reown_target("fixture").unwrap();
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    state.browser = Some(browser);
    (state, server, commands, mode)
}

#[tokio::test]
async fn file_confirmation_cannot_bypass_fresh_managed_clipboard_denial() {
    let (mut state, server, commands, _mode) =
        fixture(json!({"actionPolicy":{"deny":["clipboard"]}})).await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("policy.json");
    fs::write(&path, r#"{"confirm":["fill"]}"#).unwrap();
    state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());
    state.site_policy_cache=Some(SitePolicyCache {at:std::time::Instant::now(),ttl:std::time::Duration::from_secs(2),on_relay:true,extension:Some(serde_json::from_value(json!({"user":{"ask":[]},"managed":{"actionPolicy":{"allow":["fill","clipboard"]}}})).unwrap())});
    let cmd = json!({"id":"file-first","action":"fill","selector":"#editor","value":"synthetic","allowClipboardFallback":true});
    let first = execute_command(&cmd, &mut state).await;
    assert_eq!(first["data"]["confirmation_required"], true, "{first}");
    assert!(commands.lock().unwrap().is_empty());
    let result = handle_confirm(&json!({"confirmationId":"file-first"}), &mut state).await;
    let error = result.unwrap_err();
    assert!(
        error.contains("organization"),
        "{error}; {:?}",
        commands.lock().unwrap()
    );
    assert_eq!(commands.lock().unwrap().len(), 3);
    assert_eq!(commands.lock().unwrap()[2]["method"], "ABExt.sitePolicy");
    assert!(!command_approved() && !site_approved("fixture.test"));
    let denied = CONFIRMED_APPROVAL
        .scope(
            ConfirmedApproval::Site("fixture.test".into()),
            site_gate(&cmd, "fill", "already-approved", &mut state),
        )
        .await
        .unwrap();
    assert_eq!(denied["success"], false, "{denied}");
    server.abort();
}

#[tokio::test]
async fn cli_confirmation_cannot_self_approve_a_native_site_request() {
    let (mut state, server, commands, _mode) =
        fixture(json!({"actionPolicy":{"confirm":["clipboard"]}})).await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("policy.json");
    fs::write(&path, r#"{"confirm":["fill"]}"#).unwrap();
    state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());
    let cmd = json!({"id":"file-first","action":"fill","selector":"#editor","value":"synthetic","allowClipboardFallback":true});
    let first = execute_command(&cmd, &mut state).await;
    assert_eq!(first["data"]["confirmation_required"], true, "{first}");
    let next = handle_confirm(&json!({"confirmationId":"file-first"}), &mut state)
        .await
        .unwrap();
    assert_eq!(next["confirmation_required"], true, "{next}");
    assert_eq!(next["approval"], "user");
    assert!(next["description"].as_str().unwrap().contains("clipboard"));
    assert_ne!(next["confirmed"], true);
    let response = handle_confirm(
        &json!({"confirmationId":next["confirmation_id"],"userDecision":"once"}),
        &mut state,
    )
    .await
    .unwrap();
    assert_eq!(response["denied"], true, "{response}");
    assert!(commands
        .lock()
        .unwrap()
        .iter()
        .any(|c| c["method"] == "ABExt.siteApproval" && c["params"]["op"] == "status"));
    assert!(!command_approved() && !site_approved("fixture.test"));
    server.abort();
}

#[tokio::test]
async fn an_approval_given_to_another_request_runs_nothing() {
    for (decision, runs) in [("swapped", false), ("once", true)] {
        let (mut state, server, commands, _mode) = fixture_with_site(
            json!({"actionPolicy":{"confirm":["fill"]}}),
            "fixture.test",
            decision,
        )
        .await;
        let cmd = json!({"id":"held","action":"fill","selector":"#editor","value":"synthetic"});
        let gate = site_gate(&cmd, "fill", "held", &mut state).await.unwrap();
        assert_eq!(gate["data"]["approval"], "user", "{gate}");
        let id = gate["data"]["confirmation_id"].clone();
        let result = handle_confirm(&json!({"confirmationId":id}), &mut state).await;
        let mismatch = result
            .as_ref()
            .is_err_and(|e| e.contains("answered a different request"));
        assert_eq!(mismatch, !runs, "{decision}: {result:?}");
        assert!(state.pending_confirmation.is_none());
        let after_status = commands
            .lock()
            .unwrap()
            .iter()
            .skip_while(|r| r["params"]["op"] != "status")
            .count();
        assert_eq!(
            after_status > 1,
            runs,
            "{decision}: page work after the answer"
        );
        server.abort();
    }
}

#[tokio::test]
async fn managed_allow_does_not_add_a_clipboard_confirmation() {
    let (mut state, server, commands, _mode) =
        fixture(json!({"actionPolicy":{"allow":["fill","clipboard"]}})).await;
    let cmd = json!({"id":"allowed","action":"fill","allowClipboardFallback":true});
    assert!(site_gate(&cmd, "fill", "allowed", &mut state)
        .await
        .is_none());
    assert_eq!(commands.lock().unwrap().len(), 2);
    server.abort();
}

#[tokio::test]
async fn site_approval_does_not_authorize_another_host() {
    let (mut state, server, commands, _mode) =
        fixture(json!({"actionPolicy":{"confirm":["clipboard"]}})).await;
    let cmd = json!({"id":"different-host","action":"fill","allowClipboardFallback":true});
    let response = CONFIRMED_APPROVAL
        .scope(
            ConfirmedApproval::Site("other.test".into()),
            site_gate(&cmd, "fill", "different-host", &mut state),
        )
        .await
        .unwrap();
    assert_eq!(
        response["data"]["confirmation_required"], true,
        "{response}"
    );
    assert_eq!(response["data"]["approval"], "user");
    assert_eq!(response["data"]["site"], "fixture.test");
    assert!(commands.lock().unwrap().iter().all(|c| c["method"]
        .as_str()
        .unwrap()
        .starts_with("AB")
        || c["method"] == "Page.getFrameTree"));
    server.abort();
}

#[tokio::test]
async fn approved_site_scope_still_enforces_domain_blocks() {
    let (mut state, server, commands, _mode) =
        fixture(json!({"blockedDomains":["fixture.test"]})).await;
    let cmd = json!({"id":"blocked-host","action":"fill","allowClipboardFallback":true});
    let response = CONFIRMED_APPROVAL
        .scope(
            ConfirmedApproval::Site("fixture.test".into()),
            site_gate(&cmd, "fill", "blocked-host", &mut state),
        )
        .await
        .unwrap();
    assert_eq!(response["success"], false, "{response}");
    assert!(response["error"].as_str().unwrap().contains("fixture.test"));
    assert!(commands.lock().unwrap().iter().all(|c| c["method"]
        .as_str()
        .unwrap()
        .starts_with("AB")
        || c["method"] == "Page.getFrameTree"));
    server.abort();
}

#[tokio::test]
async fn approved_site_cannot_suppress_file_confirmation_on_a_different_allowed_host() {
    let (mut state, server, commands, _mode) = fixture_with_site(
        json!({"actionPolicy":{"allow":["fill","clipboard"]}}),
        "other.test",
        "once",
    )
    .await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("policy.json");
    fs::write(&path, r#"{"confirm":["fill"]}"#).unwrap();
    state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());
    // Seed the original card so the mock extension can echo a valid
    // approval. The subsequent host check must still refuse the new page.
    let asked = json!({
        "op":"request", "id":"site-a", "host":"fixture.test", "category":"typing",
        "reason":"managed_action", "action":"fill", "session":"fixture",
        "description":"Confirm fill"
    });
    commands.lock().unwrap().push(json!({
        "method":"ABExt.siteApproval", "params":asked
    }));
    state.pending_confirmation = Some(PendingConfirmation {
        action: "fill".into(),
        target: Some(ConfirmationTarget::Document {
            target_id: "fixture".into(),
            origin: "https://fixture.test".into(),
        }),
        cmd: json!({"id":"original","action":"fill","selector":"#editor","value":"synthetic","allowClipboardFallback":true}),
        site: Some(SitePending {
            id: "site-a".into(),
            host: "fixture.test".into(),
            category: "typing".into(),
            reason: "managed_action".into(),
            user_approval: true,
            asked,
        }),
    });
    let result = handle_confirm(&json!({"confirmationId":"site-a"}), &mut state).await;
    println!(
        "result={result:?}; methods={:?}",
        commands
            .lock()
            .unwrap()
            .iter()
            .map(|r| r["method"].clone())
            .collect::<Vec<_>>()
    );
    let safely_stopped = match &result {
        Ok(value) => value["confirmation_required"] == true,
        Err(error) => {
            error.contains("host changed")
                || error.contains("origin changed")
                || error.contains("tab changed")
        }
    };
    assert!(
        safely_stopped,
        "native approval for fixture.test must not approve fill on allowed other.test: {result:?}"
    );
    server.abort();
}

#[tokio::test]
async fn pending_css_confirmation_refuses_a_different_target_before_renderer_work() {
    let (mut state, server, commands, _mode) = fixture(json!({})).await;
    state.confirm_actions = Some(ConfirmActions {
        categories: ["fill".into()].into_iter().collect(),
    });
    let cmd = json!({"id":"bound","action":"fill","selector":"#editor","value":"synthetic"});
    let first = execute_command(&cmd, &mut state).await;
    assert_eq!(first["data"]["confirmation_required"], true, "{first}");
    let browser = state.browser.as_mut().unwrap();
    browser.add_background_page(super::super::browser::PageInfo {
        tab_id: 2,
        label: None,
        target_id: "other".into(),
        session_id: "cb-tab-2".into(),
        url: "https://fixture.test/editor".into(),
        title: "Other".into(),
        target_type: "page".into(),
    });
    browser.reown_target("other").unwrap();
    browser.set_active_for_test("other");
    let error = handle_confirm(&json!({"confirmationId":"bound"}), &mut state)
        .await
        .unwrap_err();
    assert!(error.contains("target or origin changed"), "{error}");
    assert!(commands.lock().unwrap().is_empty());
    assert!(state.pending_confirmation.is_none());
    assert!(!command_approved());
    server.abort();
}

#[tokio::test]
async fn pending_css_confirmation_checks_live_renderer_origin_not_cached_url() {
    let (mut state, server, commands, _mode) =
        fixture_with_site(json!({}), "other.test", "once").await;
    state.confirm_actions = Some(ConfirmActions {
        categories: ["fill".into()].into_iter().collect(),
    });
    // The daemon snapshot still describes A while the renderer now reports B.
    state.browser.as_mut().unwrap().update_page_target_info(&serde_json::from_value(json!({"targetId":"fixture","url":"https://fixture.test/editor","title":"Fixture","type":"page"})).unwrap());
    let cmd = json!({"id":"origin-bound","action":"fill","selector":"#editor","value":"synthetic"});
    let first = execute_command(&cmd, &mut state).await;
    assert_eq!(first["data"]["confirmation_required"], true, "{first}");
    let error = handle_confirm(&json!({"confirmationId":"origin-bound"}), &mut state)
        .await
        .unwrap_err();
    assert!(error.contains("target or origin changed"), "{error}");
    let log = commands.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["method"], "Page.getFrameTree");
    server.abort();
}

#[tokio::test]
async fn explicit_pending_tab_keeps_its_original_owned_target_when_current_tab_changes() {
    let (mut state, server, commands, _mode) = fixture(json!({})).await;
    state.confirm_actions = Some(ConfirmActions {
        categories: ["fill".into()].into_iter().collect(),
    });
    let cmd =
        json!({"id":"named","action":"fill","tab":"t1","selector":"#editor","value":"synthetic"});
    let first = execute_command(&cmd, &mut state).await;
    assert_eq!(first["data"]["confirmation_required"], true, "{first}");
    let browser = state.browser.as_mut().unwrap();
    browser.add_background_page(super::super::browser::PageInfo {
        tab_id: 2,
        label: None,
        target_id: "other".into(),
        session_id: "cb-tab-2".into(),
        url: "https://other.test/editor".into(),
        title: "Other".into(),
        target_type: "page".into(),
    });
    browser.reown_target("other").unwrap();
    browser.set_active_for_test("other");
    validate_confirmation_target(state.pending_confirmation.as_ref().unwrap(), &state)
        .await
        .unwrap();
    assert_eq!(
        state.browser.as_ref().unwrap().active_target_id().unwrap(),
        "other"
    );
    let log = commands.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["sessionId"], "cb-tab-1");
    assert_eq!(log[0]["method"], "Page.getFrameTree");
    server.abort();
}

#[tokio::test]
async fn named_tab_site_prompt_uses_intended_origin_instead_of_current_tab() {
    let (mut state, server, _commands, _mode) =
        fixture(json!({"actionPolicy":{"confirm":["clipboard"]}})).await;
    let browser = state.browser.as_mut().unwrap();
    browser.add_background_page(super::super::browser::PageInfo {
        tab_id: 2,
        label: None,
        target_id: "other".into(),
        session_id: "cb-tab-2".into(),
        url: "https://other.test/editor".into(),
        title: "Other".into(),
        target_type: "page".into(),
    });
    browser.reown_target("other").unwrap();
    browser.set_active_for_test("other");
    let cmd = json!({"id":"named-site","action":"fill","tab":"t1","selector":"#editor","value":"synthetic","allowClipboardFallback":true});
    let gate = site_gate(&cmd, "fill", "named-site", &mut state)
        .await
        .unwrap();
    assert_eq!(gate["data"]["site"], "fixture.test", "{gate}");
    assert_eq!(
        state
            .pending_confirmation
            .as_ref()
            .unwrap()
            .target
            .as_ref()
            .unwrap()
            .target_id(),
        Some("fixture")
    );
    assert_eq!(
        state.browser.as_ref().unwrap().active_target_id().unwrap(),
        "other"
    );
    server.abort();
}

#[tokio::test]
async fn actual_native_site_approval_cannot_move_a_css_command_to_an_allowed_host() {
    let (mut state, server, commands, _mode) = fixture_with_site(
        json!({"actionPolicy":{"confirm":["clipboard"]}}),
        "fixture.test",
        "once",
    )
    .await;
    let cmd = json!({"id":"native-bound","action":"fill","selector":"#editor","value":"synthetic","allowClipboardFallback":true});
    let gate = site_gate(&cmd, "fill", "native-bound", &mut state)
        .await
        .unwrap();
    assert_eq!(gate["data"]["approval"], "user", "{gate}");
    let browser = state.browser.as_mut().unwrap();
    browser.add_background_page(super::super::browser::PageInfo {
        tab_id: 2,
        label: None,
        target_id: "other".into(),
        session_id: "cb-tab-2".into(),
        url: "https://other.test/editor".into(),
        title: "Other".into(),
        target_type: "page".into(),
    });
    browser.reown_target("other").unwrap();
    browser.set_active_for_test("other");
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("policy.json");
    fs::write(&path, r#"{"confirm":["fill"]}"#).unwrap();
    state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());
    // B is otherwise allowed. Approval for A must still stop before any
    // renderer work on B or any reuse of the local file confirmation grant.
    state.site_session_allow.push("other.test".into());
    let before = commands.lock().unwrap().len();
    let error = handle_confirm(
        &json!({"confirmationId":gate["data"]["confirmation_id"]}),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(error.contains("target or origin changed"), "{error}");
    let log = commands.lock().unwrap();
    assert_eq!(log.len(), before + 1);
    assert_eq!(log.last().unwrap()["method"], "ABExt.siteApproval");
    assert_eq!(log.last().unwrap()["params"]["op"], "status");
    assert!(state.pending_confirmation.is_none());
    assert!(!command_approved());
    server.abort();
}

#[tokio::test]
async fn confirmation_refuses_a_target_released_while_pending() {
    let (mut state, server, commands, _mode) = fixture(json!({})).await;
    state.confirm_actions = Some(ConfirmActions {
        categories: ["fill".into()].into_iter().collect(),
    });
    let cmd = json!({"id":"released","action":"fill","selector":"#editor","value":"synthetic"});
    let first = execute_command(&cmd, &mut state).await;
    assert_eq!(first["data"]["confirmation_required"], true, "{first}");
    state
        .browser
        .as_mut()
        .unwrap()
        .unown_target("fixture")
        .unwrap();
    let error = handle_confirm(&json!({"confirmationId":"released"}), &mut state)
        .await
        .unwrap_err();
    assert!(error.contains("target or origin changed"), "{error}");
    assert!(commands.lock().unwrap().is_empty());
    server.abort();
}

fn select_other_fixture_page(state: &mut DaemonState) {
    let browser = state.browser.as_mut().unwrap();
    browser.add_background_page(super::super::browser::PageInfo {
        tab_id: 2,
        label: None,
        target_id: "other".into(),
        session_id: "cb-tab-2".into(),
        url: "https://other.test/editor".into(),
        title: "Other".into(),
        target_type: "page".into(),
    });
    browser.reown_target("other").unwrap();
    browser.set_active_for_test("other");
}

fn field_policy() -> Value {
    json!({"ask":["password_input","payment_input"],"sensitiveSites":false,"firstVisit":[]})
}

#[tokio::test]
async fn named_css_field_policy_reads_only_the_intended_renderer_in_both_directions() {
    for (a, b, expected) in [
        (
            json!(["type", "password"]),
            json!(["type", "text"]),
            Some("password_input"),
        ),
        (
            json!(["autocomplete", "cc-number"]),
            json!(["type", "text"]),
            Some("payment_input"),
        ),
        (json!(["type", "text"]), json!(["type", "password"]), None),
        (
            json!(["type", "text"]),
            json!(["autocomplete", "cc-number"]),
            None,
        ),
    ] {
        let (mut state, server, commands, _mode) = fixture_with_fields(
            field_policy(),
            "fixture.test",
            "once",
            [("cb-tab-1".into(), a), ("cb-tab-2".into(), b)]
                .into_iter()
                .collect(),
        )
        .await;
        select_other_fixture_page(&mut state);
        let cmd = json!({"id":"field","action":"fill","tab":"t1","selector":"#field","value":"synthetic"});
        let gate = site_gate(&cmd, "fill", "field", &mut state).await;
        match expected {
            Some(kind) => {
                let gate = gate.unwrap();
                assert_eq!(gate["data"]["site"], "fixture.test", "{gate}");
                assert_eq!(gate["data"]["reason"], kind, "{gate}");
                assert_eq!(gate["data"]["approval"], "user");
            }
            None => assert!(gate.is_none(), "{gate:?}"),
        }
        let log = commands.lock().unwrap();
        let reads: Vec<_> = log
            .iter()
            .filter(|r| r["method"].as_str().unwrap().starts_with("DOM."))
            .collect();
        assert_eq!(reads.len(), 3);
        assert!(
            reads.iter().all(|r| r["sessionId"] == "cb-tab-1"),
            "{reads:?}"
        );
        assert_eq!(
            state.browser.as_ref().unwrap().active_target_id().unwrap(),
            "other"
        );
        server.abort();
    }
}

#[tokio::test]
async fn smart_effort_prompt_source_code_example_does_not_describe_a_payment_field() {
    // #915: the deployed Bugbot component labels this textarea "New prompt";
    // its example talks about changing source code, not entering a card code.
    let example = "Use high effort on PRs that touch billing and security code.";
    let attrs = json!(["id", "bugbot-smart-mode-new-prompt", "placeholder", example]);
    for (node, label, expected) in [
        (
            json!({"localName":"textarea","attributes":attrs}),
            "New prompt",
            None,
        ),
        (
            json!({"localName":"input","attributes":attrs}),
            "New prompt",
            Some("placeholder"),
        ),
        (
            json!({"attributes":attrs}),
            "New prompt",
            Some("placeholder"),
        ),
        (
            json!({"localName":"textarea","attributes":attrs}),
            "Security code",
            Some("snapshot label"),
        ),
        (
            json!({"localName":"textarea","attributes":["name","review-prompt","placeholder",example,"autocomplete","cc-csc"]}),
            "New prompt",
            Some("autocomplete"),
        ),
        (
            json!({"localName":"textarea","attributes":["name","review-prompt","placeholder","Enter the security code for your transaction."]}),
            "New prompt",
            Some("placeholder"),
        ),
        (
            json!({"localName":"textarea","attributes":["name","review-prompt","placeholder","PRs that modify security code: enter your security code here."]}),
            "New prompt",
            Some("placeholder"),
        ),
        (
            json!({"localName":"textarea","attributes":["name","review-prompt","placeholder","PRs that change CVV and security code."]}),
            "New prompt",
            Some("placeholder"),
        ),
        (
            json!({"localName":"textarea","attributes":["id","review-field","placeholder",example]}),
            "New prompt",
            Some("placeholder"),
        ),
        (
            json!({"localName":"textarea","attributes":["id","docsConfig","name","review-prompt","placeholder",example]}),
            "New prompt",
            Some("id"),
        ),
        (
            json!({"localName":"textarea","attributes":["aria-label","Review prompt","placeholder","Use high effort for pull requests which modify security code."]}),
            "Review prompt",
            None,
        ),
    ] {
        let (mut state, server, commands, _mode) = fixture_with_fields(
            field_policy(),
            "fixture.test",
            "once",
            [("cb-tab-1".into(), node)].into_iter().collect(),
        )
        .await;
        state
            .ref_map
            .add("e1".into(), Some(41), "textbox", label, None);
        let cmd = json!({"id":"prompt","action":"fill","selector":"@e1","value":"Review the payment code."});
        let gate = site_gate(&cmd, "fill", "prompt", &mut state).await;
        match expected {
            Some(source) => {
                let data = &gate.unwrap()["data"];
                assert_eq!(data["reason"], "payment_input");
                assert!(
                    data["description"]
                        .as_str()
                        .unwrap()
                        .ends_with(&format!(" in {source})")),
                    "{data}"
                );
            }
            None => assert!(gate.is_none(), "{gate:?}"),
        }
        assert_eq!(
            commands
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r["method"] == "DOM.describeNode")
                .count(),
            1
        );
        server.abort();
    }
}

#[tokio::test]
async fn payment_approval_explains_the_rule_without_echoing_field_or_input_values() {
    let attrs = json!([
        "id",
        "docsConfig-private-field",
        "value",
        "private-old-value",
        "aria-label",
        "New prompt for private-account",
        "private-attribute",
        "private-marker"
    ]);
    let (mut state, server, commands, _mode) = fixture_with_fields(
        field_policy(),
        "fixture.test",
        "once",
        [("cb-tab-1".into(), attrs)].into_iter().collect(),
    )
    .await;
    let cmd = json!({"id":"explain","action":"fill","selector":"#private-selector","value":"private-new-value"});
    let gate = site_gate(&cmd, "fill", "explain", &mut state)
        .await
        .unwrap();
    let data = &gate["data"];
    assert_eq!(data["reason"], "payment_input");
    assert_eq!(data["description"], "chrome-use wants to type into a payment card field on fixture.test (card security-code marker in id)");
    let log = commands.lock().unwrap();
    let request = log
        .iter()
        .find(|r| r["method"] == "ABExt.siteApproval")
        .unwrap();
    assert_eq!(request["params"]["description"], data["description"]);
    for output in [data, &request["params"]] {
        let text = output.to_string();
        for raw in ["private-", "docsConfig", "New prompt", "csc"] {
            assert!(!text.contains(raw), "{text}");
        }
    }
    server.abort();
}

#[tokio::test]
async fn a_derived_snapshot_label_still_holds_payment_but_reports_its_provenance() {
    use super::super::element::{AxIdentity, DerivedName};

    for (derived, source) in [
        (DerivedName::Context, "snapshot label derived from context"),
        (
            DerivedName::OwnText,
            "snapshot label derived from element text",
        ),
    ] {
        let (mut state, server, _commands, _mode) = fixture_with_fields(
            field_policy(),
            "fixture.test",
            "once",
            [("cb-tab-1".into(), json!(["name", "prompt"]))]
                .into_iter()
                .collect(),
        )
        .await;
        state.ref_map.add(
            "e1".into(),
            Some(41),
            "textbox",
            "Security code in private-context",
            None,
        );
        state.ref_map.set_ax_identity(
            "e1",
            AxIdentity {
                role: "textbox".into(),
                name: "".into(),
                source: derived,
            },
        );
        let cmd = json!({"id":"ref","action":"fill","selector":"@e1","value":"private-input"});
        let gate = site_gate(&cmd, "fill", "ref", &mut state).await.unwrap();
        assert_eq!(gate["data"]["reason"], "payment_input");
        assert_eq!(gate["data"]["description"], format!("chrome-use wants to type into a payment card field on fixture.test (card security-code marker in {source})"));
        assert!(!gate.to_string().contains("private-"));
        server.abort();
    }
}

#[tokio::test]
async fn named_ref_field_policy_uses_saved_target_map_and_iframe_session() {
    for (a, b, expected) in [
        (
            json!(["type", "password"]),
            json!(["type", "text"]),
            Some("password_input"),
        ),
        (
            json!(["autocomplete", "cc-number"]),
            json!(["type", "text"]),
            Some("payment_input"),
        ),
        (json!(["type", "text"]), json!(["type", "password"]), None),
    ] {
        let (mut state, server, commands, _mode) = fixture_with_fields(
            field_policy(),
            "fixture.test",
            "once",
            [("frame-a".into(), a), ("cb-tab-2".into(), b)]
                .into_iter()
                .collect(),
        )
        .await;
        let mut refs = RefMap::new();
        refs.add_with_frame(
            "e1".into(),
            Some(41),
            "textbox",
            "ordinary",
            None,
            Some("child-a"),
        );
        state.tab_states.insert(
            "fixture".into(),
            TabState {
                ref_map: refs,
                last_snapshot: None,
                iframe_sessions: [("child-a".into(), "frame-a".into())].into_iter().collect(),
                active_frame_id: None,
            },
        );
        select_other_fixture_page(&mut state);
        state.ref_map.add(
            "e1".into(),
            Some(99),
            "textbox",
            "payment card number",
            None,
        );
        let cmd = json!({"id":"ref-field","action":"fill","tab":"t1","selector":"@e1","value":"synthetic"});
        let gate = site_gate(&cmd, "fill", "ref-field", &mut state).await;
        match expected {
            Some(kind) => {
                let gate = gate.unwrap();
                assert_eq!(gate["data"]["reason"], kind, "{gate}");
                assert_eq!(gate["data"]["site"], "fixture.test");
            }
            None => assert!(gate.is_none(), "{gate:?}"),
        }
        let log = commands.lock().unwrap();
        let reads: Vec<_> = log
            .iter()
            .filter(|r| r["method"].as_str().unwrap().starts_with("DOM."))
            .collect();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0]["sessionId"], "frame-a");
        assert_eq!(reads[0]["params"]["backendNodeId"], 41);
        assert_eq!(
            state.browser.as_ref().unwrap().active_target_id().unwrap(),
            "other"
        );
        server.abort();
    }
}

#[tokio::test]
async fn missing_or_unreadable_saved_ref_context_refuses_without_current_tab_fallback() {
    for saved in [false, true] {
        let (mut state, server, commands, _mode) = fixture_with_fields(
            field_policy(),
            "fixture.test",
            "once",
            [("cb-tab-2".into(), json!(["type", "text"]))]
                .into_iter()
                .collect(),
        )
        .await;
        if saved {
            let mut refs = RefMap::new();
            refs.add_with_frame(
                "e1".into(),
                Some(41),
                "textbox",
                "ordinary",
                None,
                Some("child-a"),
            );
            state.tab_states.insert(
                "fixture".into(),
                TabState {
                    ref_map: refs,
                    last_snapshot: None,
                    iframe_sessions: [("child-a".into(), "lost-frame-a".into())]
                        .into_iter()
                        .collect(),
                    active_frame_id: None,
                },
            );
        }
        select_other_fixture_page(&mut state);
        state
            .ref_map
            .add("e1".into(), Some(99), "textbox", "ordinary", None);
        let cmd = json!({"id":"missing-ref","action":"fill","tab":"t1","selector":"@e1","value":"synthetic"});
        let gate = site_gate(&cmd, "fill", "missing-ref", &mut state)
            .await
            .unwrap();
        assert_eq!(gate["success"], false, "{gate}");
        assert!(gate["error"]
            .as_str()
            .unwrap()
            .contains("Cannot classify the intended field"));
        let log = commands.lock().unwrap();
        assert!(log.iter().all(|r| r["sessionId"] != "cb-tab-2"), "{log:?}");
        assert!(!log.iter().any(|r| r["method"] == "ABExt.siteApproval"));
        assert!(state.pending_confirmation.is_none());
        server.abort();
    }
}

#[tokio::test]
async fn managed_domain_denial_precedes_intended_field_reads() {
    let (mut state, server, commands, _mode) =
        fixture(json!({"blockedDomains":["fixture.test"],"ask":["password_input"]})).await;
    let cmd = json!({"id":"blocked-field","action":"fill","selector":"#field","value":"synthetic"});
    let gate = site_gate(&cmd, "fill", "blocked-field", &mut state)
        .await
        .unwrap();
    assert_eq!(gate["success"], false, "{gate}");
    assert!(gate["error"].as_str().unwrap().contains("blocked"));
    assert!(commands
        .lock()
        .unwrap()
        .iter()
        .all(|r| r["method"].as_str().unwrap().starts_with("AB")));
    server.abort();
}

#[tokio::test]
async fn field_policy_read_failure_preserves_kept_ref_no_recovery_contract() {
    for fields in [
        HashMap::new(),
        [("cb-tab-1".into(), Value::Null)].into_iter().collect(),
    ] {
        let (mut state, server, commands, _mode) =
            fixture_with_fields(field_policy(), "fixture.test", "once", fields).await;
        state
            .ref_map
            .add("e1".into(), Some(41), "textbox", "ordinary", None);
        state.ref_map.keep_after_failed_capture(
            super::super::element::DocumentIdentity::default(),
            "post-action capture denied (debugger_access_denied)",
        );
        let cmd = json!({"id":"kept-field","action":"fill","selector":"@e1","value":"synthetic"});
        let gate = site_gate(&cmd, "fill", "kept-field", &mut state)
            .await
            .unwrap();
        assert_eq!(gate["success"], false, "{gate}");
        assert_eq!(gate["code"], "kept_ref_unverified", "{gate}");
        assert_eq!(gate["retryable"], false);
        let error = gate["error"].as_str().unwrap();
        assert!(error.contains("debugger_access_denied"), "{error}");
        assert!(error.contains("Nothing was acted on"), "{error}");
        assert!(commands.lock().unwrap().iter().all(|r| r["method"]
            .as_str()
            .unwrap()
            .starts_with("AB")
            || r["method"] == "DOM.describeNode"));
        server.abort();
    }
}

#[test]
fn opaque_urls_cannot_stand_in_for_a_renderer_origin() {
    for url in [
        "about:blank",
        "about:srcdoc",
        "data:text/html,synthetic",
        "file:///tmp/synthetic.html",
        "null",
    ] {
        assert!(confirmation_origin(url).is_err(), "{url}");
    }
    assert_eq!(
        confirmation_origin("https://fixture.test/editor").unwrap(),
        "https://fixture.test"
    );
    assert_eq!(
        confirmation_origin("https://fixture.test:8443/editor").unwrap(),
        "https://fixture.test:8443"
    );
    assert!(http_resource_command(
        &json!({"action":"read","url":"fixture.test/resource","llms":"full","includeHidden":true})
    ));
    assert!(!http_resource_command(
        &json!({"action":"read","llms":"full"})
    ));
    assert!(!http_resource_command(
        &json!({"action":"read","url":"file:///tmp/synthetic"})
    ));

    for url in ["javascript:void(0)", "data:text/html,x"] {
        assert!(replacing_navigation(&json!({"action":"navigate","url":url})).is_none());
    }
    assert!(replacing_navigation(
        &json!({"action":"navigate","url":"https://fixture.test/","preferSpa":true})
    )
    .is_none());
}

#[tokio::test]
async fn fresh_confirmation_requires_renderer_security_origin_not_only_matching_url() {
    for origin in [None, Some("null".into()), Some("https://other.test".into())] {
        let (mut state, server, commands, _mode) = fixture_with_origin(
            json!({"actionPolicy":{"confirm":["clipboard"]}}),
            "fixture.test",
            "once",
            HashMap::new(),
            origin,
        )
        .await;
        state.confirm_actions = Some(ConfirmActions {
            categories: ["fill".into()].into_iter().collect(),
        });
        let cmd = json!({"id":"actual-origin","action":"fill","selector":"#editor","value":"synthetic","allowClipboardFallback":true});
        let first = execute_command(&cmd, &mut state).await;
        assert_eq!(first["data"]["confirmation_required"], true, "{first}");
        assert!(commands.lock().unwrap().is_empty());
        let error = handle_confirm(&json!({"confirmationId":"actual-origin"}), &mut state)
            .await
            .unwrap_err();
        assert!(error.contains("target or origin changed"), "{error}");
        assert!(!command_approved());
        assert!(state.pending_confirmation.is_none());
        state.confirm_actions = None;
        let gate = site_gate(&cmd, "fill", "actual-origin", &mut state)
            .await
            .unwrap();
        assert_eq!(gate["success"], false, "{gate}");
        assert!(gate["error"]
            .as_str()
            .unwrap()
            .contains("origin could not be verified"));
        assert!(!commands
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "ABExt.siteApproval"));
        server.abort();
    }
}

#[tokio::test]
async fn blank_document_inputs_refuse_but_explicit_https_navigation_can_be_approved() {
    let (mut state, server, commands, _mode) =
        fixture(json!({"actionPolicy":{"confirm":["navigate"]}})).await;
    state.browser.as_mut().unwrap().update_page_target_info(
        &serde_json::from_value(
            json!({"targetId":"fixture","url":"about:blank","title":"Blank","type":"page"}),
        )
        .unwrap(),
    );
    state.confirm_actions = Some(ConfirmActions {
        categories: ["fill".into()].into_iter().collect(),
    });
    let fill = json!({"id":"blank-fill","action":"fill","selector":"#editor","value":"synthetic"});
    let refused = execute_command(&fill, &mut state).await;
    assert_eq!(refused["success"], false, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("opaque"));
    assert!(state.pending_confirmation.is_none());
    assert!(commands.lock().unwrap().is_empty());
    let navigate = json!({"id":"first-open","action":"navigate","url":"https://destination.test/path","waitUntil":"none"});
    let gate = site_gate(&navigate, "navigate", "first-open", &mut state)
        .await
        .unwrap();
    assert_eq!(gate["data"]["approval"], "user", "{gate}");
    assert_eq!(gate["data"]["site"], "destination.test");
    validate_confirmation_target(state.pending_confirmation.as_ref().unwrap(), &state)
        .await
        .unwrap();
    assert!(commands
        .lock()
        .unwrap()
        .iter()
        .all(|r| r["method"].as_str().unwrap().starts_with("AB")));
    server.abort();
}

#[tokio::test]
async fn approved_navigation_refuses_a_missing_original_owned_target() {
    let (mut state, server, commands, _mode) = fixture(json!({})).await;
    let cmd = json!({"id":"nav-a","action":"navigate","url":"https://destination.test/path"});
    let target = confirmation_target(&cmd, &state).unwrap();
    state
        .browser
        .as_mut()
        .unwrap()
        .unown_target("fixture")
        .unwrap();
    select_other_fixture_page(&mut state);
    let pending = PendingConfirmation {
        action: "navigate".into(),
        cmd,
        target,
        site: None,
    };
    let error = validate_confirmation_target(&pending, &state)
        .await
        .unwrap_err();
    assert!(error.contains("target or origin changed"), "{error}");
    assert!(commands.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn independent_http_read_approval_ignores_browser_appearance_and_disappearance() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for initially_connected in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/resource", listener.local_addr().unwrap());
        let http = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            stream.read(&mut request).await.unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 17\r\nConnection: close\r\n\r\nsynthetic receipt").await.unwrap();
        });
        let (mut fixture_state, server, commands, _mode) = fixture(json!({})).await;
        let mut state = DaemonState::new();
        state.policy = None;
        if initially_connected {
            state.browser = fixture_state.browser.take();
        }
        state.confirm_actions = Some(ConfirmActions {
            categories: ["read".into()].into_iter().collect(),
        });
        let cmd = json!({"id":"read-resource","action":"read","url":url,"raw":true,"tab":"t99","forceTab":true});
        let first = execute_command(&cmd, &mut state).await;
        assert_eq!(first["data"]["confirmation_required"], true, "{first}");
        if initially_connected {
            state.browser = None;
        } else {
            state.browser = fixture_state.browser.take();
        }
        let result = execute_command(
            &json!({"id":"approve-read","action":"confirm","confirmationId":"read-resource"}),
            &mut state,
        )
        .await;
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["data"]["confirmed"], true, "{result}");
        let calls = commands.lock().unwrap();
        assert!(
            calls
                .iter()
                .all(|r| r["method"].as_str().unwrap().starts_with("AB")
                    || matches!(
                        r["method"].as_str(),
                        Some("Page.getFrameTree" | "Page.createIsolatedWorld")
                    )),
            "{calls:?}"
        );
        assert_eq!(state.browser.is_some(), !initially_connected);
        http.await.unwrap();
        server.abort();
    }
}

#[tokio::test]
async fn explicit_navigation_target_must_match_the_actual_active_owned_target() {
    let (mut state, server, commands, _mode) = fixture(json!({})).await;
    select_other_fixture_page(&mut state);
    state
        .browser
        .as_mut()
        .unwrap()
        .set_active_for_test("fixture");
    state.confirm_actions = Some(ConfirmActions {
        categories: ["navigate".into()].into_iter().collect(),
    });
    let command = json!({"id":"explicit-mismatch","action":"navigate","tab":"t2","url":"https://destination.test/","headers":{"X-Synthetic":"receipt"}});
    let result = execute_command(&command, &mut state).await;
    assert_eq!(result["success"], false, "{result}");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("chrome-use tab t2"),
        "{result}"
    );
    assert!(state.pending_confirmation.is_none());
    assert!(
        commands.lock().unwrap().is_empty(),
        "neither navigation nor header writes are allowed"
    );
    server.abort();
}

#[tokio::test]
async fn independent_resource_keeps_managed_denials_and_immutable_arguments() {
    let (mut connected, server, commands, _mode) =
        fixture(json!({"actionPolicy":{"deny":["read"]}})).await;
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = Some(ConfirmActions {
        categories: ["read".into()].into_iter().collect(),
    });
    let cmd =
        json!({"id":"read-policy","action":"read","url":"http://127.0.0.1:9/synthetic","raw":true});
    let first = execute_command(&cmd, &mut state).await;
    assert_eq!(first["data"]["confirmation_required"], true, "{first}");
    let mut modified = cmd.clone();
    modified["raw"] = json!(false);
    let pending = PendingConfirmation {
        action: "read".into(),
        target: state.pending_confirmation.as_ref().unwrap().target.clone(),
        cmd: modified,
        site: None,
    };
    assert!(validate_confirmation_target(&pending, &state)
        .await
        .is_err());
    state.browser = connected.browser.take();
    let result = execute_command(
        &json!({"id":"approve-read-policy","action":"confirm","confirmationId":"read-policy"}),
        &mut state,
    )
    .await;
    assert_eq!(result["success"], false, "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("organization"),
        "{result}"
    );
    assert!(commands
        .lock()
        .unwrap()
        .iter()
        .all(|r| r["method"].as_str().unwrap().starts_with("AB")));
    server.abort();
}

#[tokio::test]
async fn cold_http_resource_keeps_file_domain_deny_confirm_and_allow_without_fetching() {
    for rule in ["deny", "confirm", "allow"] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("policy.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({"sites":{(rule):["fixture.test"]}})).unwrap(),
        )
        .unwrap();
        let mut state = DaemonState::new();
        state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());
        state.confirm_actions = None;
        let cmd = json!({"id":"cold-resource-policy","action":"read","url":"https://fixture.test/resource","raw":true});
        let gate = site_gate(&cmd, "read", "cold-resource-policy", &mut state).await;
        match rule {
            "deny" => {
                let response = gate.unwrap();
                assert_eq!(response["success"], false, "{response}");
                assert!(response["error"].as_str().unwrap().contains("blocked"));
                let approved = CONFIRMED_APPROVAL
                    .scope(
                        ConfirmedApproval::Site("fixture.test".into()),
                        site_gate(&cmd, "read", "approved-cold-resource", &mut state),
                    )
                    .await
                    .unwrap();
                assert_eq!(approved["success"], false, "{approved}");
            }
            "confirm" => {
                let response = gate.unwrap();
                assert_eq!(
                    response["data"]["confirmation_required"], true,
                    "{response}"
                );
                assert_eq!(response["data"]["category"], "read");
                assert_eq!(response["data"]["site"], "fixture.test");
                validate_confirmation_target(state.pending_confirmation.as_ref().unwrap(), &state)
                    .await
                    .unwrap();
            }
            _ => assert!(gate.is_none(), "{gate:?}"),
        }
        assert!(state.browser.is_none());
    }
}

#[tokio::test]
async fn new_target_bindings_keep_the_action_and_declared_blank_destination() {
    let state = DaemonState::new();
    for action in ["tab_new", "window_new"] {
        let command = json!({"id":"new-blank","action":action});
        let target = confirmation_target(&command, &state).unwrap();
        assert!(
            matches!(&target,Some(ConfirmationTarget::Navigation {action:bound,destination,new_target:true,target_id:None}) if bound==action && destination=="about:blank")
        );
        let mut pending = PendingConfirmation {
            action: action.into(),
            cmd: command,
            target,
            site: None,
        };
        validate_confirmation_target(&pending, &state)
            .await
            .unwrap();
        pending.cmd["action"] = json!(if action == "tab_new" {
            "window_new"
        } else {
            "tab_new"
        });
        assert!(
            validate_confirmation_target(&pending, &state)
                .await
                .is_err(),
            "approval must not transfer to another creation handler"
        );
    }
    for url in ["javascript:void(0)", "data:text/html,synthetic"] {
        assert!(confirmation_target(&json!({"action":"tab_new","url":url}), &state).is_err());
    }
    assert!(window_creation_destination(
        &json!({"action":"window_new","url":"https://destination.test/"})
    )
    .is_err());
}
