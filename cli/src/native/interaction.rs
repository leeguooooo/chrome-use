use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};

use super::cdp::client::CdpClient;
use super::cdp::types::*;
use super::element::{
    parse_ref, read_editable_value_function, resolve_element_center, resolve_element_object_id,
    RefMap, MONACO_CANDIDATES_FUNCTION,
};
use super::humanize;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardFallback {
    Denied,
    Allowed,
    Used,
}

tokio::task_local! {
    /// Permission is scoped to one fill/get-value command, not the daemon or
    /// process environment. Used records actual entry into the legacy path.
    pub(crate) static MONACO_CLIPBOARD_FALLBACK: std::cell::Cell<ClipboardFallback>;
}

pub(crate) const MONACO_CLIPBOARD_STOPPED: &str =
    "action_outcome_unknown: Monaco clipboard fallback stopped";

pub(crate) const MONACO_CLIPBOARD_WARNING: &str = "Monaco's legacy fallback used the system clipboard temporarily. Clipboard comparison/restoration is not atomic; a concurrent write can be overwritten. Native formats may not be preserved, and context loss can prevent restoration.";

fn require_monaco_clipboard_permission() -> Result<(), String> {
    let allowed = MONACO_CLIPBOARD_FALLBACK
        .try_with(|state| {
            if state.get() == ClipboardFallback::Denied {
                return false;
            }
            state.set(ClipboardFallback::Used);
            true
        })
        .unwrap_or(false);
    if allowed {
        Ok(())
    } else {
        Err("Monaco's exact model is unavailable; clipboard fallback was refused before clipboard access. Use --allow-clipboard-fallback with fill or get value only after accepting temporary system clipboard changes. Comparison/restoration is not atomic and can overwrite a concurrent write.".into())
    }
}

/// How long the cursor is shown travelling to the target before the click fires.
/// Without a lead the overlay and the click land in the same frame and the click
/// reads as instantaneous — you see the aftermath, never the movement.
const CURSOR_LEAD_MS: u64 = 250;

/// Whether the extension's cursor overlay is switched on: 0 = unknown, 1 = on,
/// 2 = off. The overlay is an extension-side setting the daemon can't read, so we
/// learn it from the first `ABExt.driveCursor` reply and then stop paying for the
/// round trip when it's off (the common case). Toggling the setting takes effect
/// on the next daemon start.
static CURSOR_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// True once we've confirmed the overlay is switched off, so callers can skip
/// cursor round trips entirely on the default path.
pub fn cursor_known_off() -> bool {
    CURSOR_STATE.load(std::sync::atomic::Ordering::Relaxed) == 2
}

/// Consecutive inconclusive `ABExt.driveCursor` replies (`no-tab`, `bad-coords`,
/// a shape we don't recognize) before the cursor is treated as off. Those are
/// transient in principle, so one of them must not disable the cursor — but an
/// extension that returns them *every* time would otherwise make every click pay
/// a rect lookup, two round trips and [`CURSOR_LEAD_MS`] forever.
const CURSOR_INCONCLUSIVE_LIMIT: u8 = 3;

static CURSOR_INCONCLUSIVE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// What one `ABExt.driveCursor` reply says about the overlay: `Some(state)` to
/// move [`CURSOR_STATE`] there, `None` when the reply proves nothing.
///
/// Split out from the round trip so the decision table is unit-testable — the
/// caller needs a live CDP client, this doesn't.
fn cursor_state_from_reply(drawn: Option<bool>, reason: Option<&str>) -> Option<u8> {
    match (drawn, reason) {
        (Some(true), _) => Some(1),
        // Only an explicit `disabled` proves the overlay is off. `no-tab` and
        // `bad-coords` are transient — caching them on the first sighting would
        // silently kill the cursor (and the hide-during-screenshot that depends
        // on it) for the daemon's whole life.
        (Some(false), Some("disabled")) => Some(2),
        _ => None,
    }
}

/// Mirror a DOM-dispatched click onto the on-page cursor overlay.
///
/// The extension mirrors `Input.dispatchMouseEvent` automatically, but a relay
/// click goes through the DOM and produces no such event — so with the overlay
/// enabled the pointer sat motionless while things got clicked. Best-effort
/// throughout: a failure here must never fail the click.
async fn drive_cursor(client: &CdpClient, session_id: &str, x: f64, y: f64, click: bool) {
    use std::sync::atomic::Ordering;
    if CURSOR_STATE.load(Ordering::Relaxed) == 2 {
        return;
    }
    let reply = client
        .send_command_typed::<_, serde_json::Value>(
            "ABExt.driveCursor",
            &serde_json::json!({ "sessionId": session_id, "x": x, "y": y, "click": click }),
            None,
        )
        .await;
    match reply {
        Ok(v) => {
            let drawn = v.get("drawn").and_then(serde_json::Value::as_bool);
            let reason = v.get("reason").and_then(serde_json::Value::as_str);
            match cursor_state_from_reply(drawn, reason) {
                Some(next) => {
                    CURSOR_INCONCLUSIVE.store(0, Ordering::Relaxed);
                    CURSOR_STATE.store(next, Ordering::Relaxed);
                }
                // Inconclusive: keep the state, but stop retrying forever.
                None => {
                    let seen = CURSOR_INCONCLUSIVE.fetch_add(1, Ordering::Relaxed) + 1;
                    if seen >= CURSOR_INCONCLUSIVE_LIMIT {
                        let _ = CURSOR_STATE.compare_exchange(
                            0,
                            2,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        );
                    }
                }
            }
        }
        // An extension predating `ABExt.driveCursor` errors every time. Stop
        // paying the rect lookup + two round trips + the lead delay on every
        // click — but only if the cursor has never worked; a hiccup shouldn't
        // disable a cursor we've already seen drawing.
        Err(_) => {
            let _ = CURSOR_STATE.compare_exchange(0, 2, Ordering::Relaxed, Ordering::Relaxed);
        }
    }
}

pub async fn click(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    button: &str,
    click_count: i32,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    // Internal callers (check, download, sign-in) keep the DOM fallback for a
    // covered target: a styled checkbox covering its own hidden input is the
    // normal case there, and they verify the result themselves.
    click_reporting(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        button,
        click_count,
        iframe_sessions,
        false,
    )
    .await
    .map(|_| ())
}

/// How a click reached the page, so the caller can say when it was one a page
/// may ignore (issue #358).
#[derive(Debug)]
pub struct ClickOutcome {
    /// `pointer` (trusted `Input.dispatchMouseEvent`), `keyboard` (trusted
    /// Enter/Space on the focused element) or `dom` (`element.click()`,
    /// `isTrusted: false`).
    pub dispatch: &'static str,
    /// Set whenever the click may not have done what a user's click does.
    pub warning: Option<String>,
}

impl ClickOutcome {
    fn trusted(dispatch: &'static str, warning: Option<String>) -> Self {
        Self { dispatch, warning }
    }

    fn dom(reason: &str, warning: Option<String>) -> Self {
        let dom = format!(
            "the click was dispatched through the DOM (element.click(), isTrusted=false) because \
             {reason}; a page that only honours real input ignores it. If nothing changed, \
             retry with `click --observe` to see whether a request went out"
        );
        Self {
            dispatch: "dom",
            warning: Some(match warning {
                Some(w) => format!("{w}; {dom}"),
                None => dom,
            }),
        }
    }
}

/// The message for a click on a control the browser will not deliver a click
/// to. A disabled `<button>` receives no click event at all, so "clicking" it
/// used to report `✓ Done` while the page did nothing (issue #358: a dialog's
/// Save button that stayed disabled because the page never registered the
/// edit before it).
pub(crate) fn disabled_click_error(selector_or_ref: &str) -> String {
    format!(
        "{selector_or_ref} is disabled, so clicking it does nothing: the browser delivers no \
         click to a disabled control. The page has not enabled it yet. If an earlier fill or \
         type was supposed to enable it, the page did not register that edit: check the \
         field with `get value`, re-enter it with `fill` (trusted input) or `type --key-events`, \
         and snapshot again before clicking"
    )
}

/// `click` that also reports how the click was delivered. A disabled target
/// is refused rather than clicked.
#[allow(clippy::too_many_arguments)]
pub async fn click_reporting(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    button: &str,
    click_count: i32,
    iframe_sessions: &HashMap<String, String>,
    // Refuse a target something else covers (the `click` command), instead of
    // clicking it through the DOM.
    refuse_covered: bool,
) -> Result<ClickOutcome, String> {
    click_reporting_inner(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        button,
        click_count,
        iframe_sessions,
        refuse_covered,
        humanize::active_level() == humanize::HumanizeLevel::Human,
    )
    .await
}

struct ClickAttemptError {
    message: String,
    retry_epoch: Option<(String, ClickEpoch)>,
}

impl From<String> for ClickAttemptError {
    fn from(message: String) -> Self {
        Self {
            message,
            retry_epoch: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn click_reporting_inner(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    button: &str,
    click_count: i32,
    iframe_sessions: &HashMap<String, String>,
    refuse_covered: bool,
    guard_clicks: bool,
) -> Result<ClickOutcome, String> {
    let first = click_reporting_once(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        button,
        click_count,
        iframe_sessions,
        refuse_covered,
        guard_clicks,
        None,
    )
    .await;
    let Err(error) = first else {
        return first.map_err(|e| e.message);
    };
    if !click_stopped_safely_to_retry(&error.message) {
        return Err(error.message);
    }
    let Some((epoch_session, expected_epoch)) = error.retry_epoch else {
        return Err(error.message);
    };
    // Nothing reached the page: the target moved away from the point for a
    // moment (a layout shift, a re-render, a toast sliding past). Try once
    // more after a short, jittered pause, as a person would click again —
    // only while the same document is still loaded.
    let pause = 200 + super::humanize::next_seed() % 200;
    tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
    match read_click_epoch(client, &epoch_session).await {
        Ok(Some(current)) if current == expected_epoch => {}
        _ => {
            return Err(format!(
                "click stopped before press: the original document changed or could not be \
                 confirmed; no mouse button was sent (stopped retry after: {})",
                error.message
            ));
        }
    }
    click_reporting_once(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        button,
        click_count,
        iframe_sessions,
        refuse_covered,
        guard_clicks,
        Some((&epoch_session, &expected_epoch)),
    )
    .await
    .map_err(|again| format!("{} (retried once after: {})", again.message, error.message))
}

/// A click failure that is safe to repeat: the guard stopped it before any
/// mouse button was sent because the target no longer owned the click point.
/// Not when the document changed, or the outcome is unknown.
pub(crate) fn click_stopped_safely_to_retry(error: &str) -> bool {
    error.starts_with("click stopped before press:")
        && error.contains("original target no longer owns the click point")
        && error.contains("no mouse button was sent")
}

#[allow(clippy::too_many_arguments)]
async fn click_reporting_once(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    button: &str,
    click_count: i32,
    iframe_sessions: &HashMap<String, String>,
    refuse_covered: bool,
    guard_clicks: bool,
    expected_epoch: Option<(&str, &ClickEpoch)>,
) -> Result<ClickOutcome, ClickAttemptError> {
    // AGENT_BROWSER_CLICK_MODE: "" (default) = coordinate click; a target that
    // something else covers is refused, other coordinate failures fall back to
    // the DOM; "dom-fallback" (= `click --allow-dom`) = also DOM-dispatch a
    // covered target; "coord" = strict coordinate only (no fallback); "dom" =
    // always dispatch through the DOM.
    let mode = std::env::var("AGENT_BROWSER_CLICK_MODE").unwrap_or_default();
    let refuse_covered = refuse_covered && mode != "dom-fallback";

    // (A) Scroll the target into view first so the computed coordinates land
    // inside the viewport. Without this, an element below the fold (or revealed
    // after scroll/popup) yields off-viewport coordinates and the click lands on
    // whatever currently occupies that point. The same live handle is kept
    // for a final hit-test after a settling gap or sticky-header recovery.
    // The same round trip reports whether the control is disabled.
    let scroll = scroll_into_view_if_needed(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        mode != "dom" && button == "left" && click_count == 1,
    )
    .await?;
    let mut warning = None;
    match scroll.disabled.as_deref() {
        Some("disabled") => return Err(disabled_click_error(selector_or_ref).into()),
        // aria-disabled is advisory: the browser still delivers the click and
        // some pages answer it (a validation message), so warn, don't refuse.
        Some("aria-disabled") => {
            warning = Some(format!(
                "{selector_or_ref} is marked aria-disabled=\"true\": the page says it is not \
                 available yet, so the click probably did nothing. If an earlier fill or type \
                 was supposed to enable it, the page did not register that edit"
            ));
        }
        _ => {}
    }

    if mode == "dom" {
        if let Some((exp_session, exp_epoch)) = expected_epoch {
            verify_expected_click_epoch(client, exp_session, exp_epoch).await?;
        }
        dom_click(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await?;
        return Ok(ClickOutcome::dom(
            "AGENT_BROWSER_CLICK_MODE=dom is set",
            warning,
        ));
    }

    // An element INSIDE an iframe needs a TRUSTED activation: a DOM `.click()` is
    // `isTrusted:false`, which security-sensitive embedded forms reject — Google
    // Payments' enabled `保存` button silently no-ops on a synthetic click (issue
    // #39). A coordinate `Input.dispatchMouseEvent` can't help either: `getBoxModel`
    // for a sub-frame node returns frame-local coordinates that don't compose the
    // iframe's offset, so the click lands in the wrong place. The frame-agnostic
    // trusted path is keyboard activation — focus the element in its own frame, then
    // dispatch a real Enter on the page session; Chrome routes the key to the
    // focused element regardless of frame (same as `type --focused`), and Enter on a
    // focused button/link fires a trusted `click`. `coord` mode opts out.
    //
    // That holds for an out-of-process frame (its own session). A frame that
    // shares the page's process (same-site, cross-origin: login.aliexpress.com
    // inside www.aliexpress.com) shares its session too, and `getBoxModel`
    // there answers in top-frame coordinates, so it gets a real pointer click:
    // Enter does nothing on a custom option (`div role=menuitem`), and a
    // country-code list that only listens to mousedown ignores `.click()`.
    let in_iframe = ref_map.ref_is_in_iframe(selector_or_ref);
    let in_oopif = in_iframe
        && parse_ref(selector_or_ref)
            .and_then(|r| ref_map.get(&r))
            .and_then(|e| e.frame_id.as_deref())
            .is_some_and(|f| iframe_sessions.contains_key(f));
    if mode != "coord" && button == "left" && click_count == 1 && in_oopif {
        if let Some((exp_session, exp_epoch)) = expected_epoch {
            verify_expected_click_epoch(client, exp_session, exp_epoch).await?;
        }
        let keyboard = dom_activate(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await?;
        return Ok(if keyboard {
            ClickOutcome::trusted("keyboard", warning)
        } else {
            ClickOutcome::dom(
                "the target is inside an iframe and has no keyboard-activatable role",
                warning,
            )
        });
    }
    // Coordinate clicks dispatch trusted Input.dispatchMouseEvent events (isTrusted: true),
    // which security-sensitive buttons and forms require. If coordinate resolution fails
    // or the target is occluded, execution automatically falls back to DOM dispatch below.

    // A pointer click may move the pointer off a hover tooltip that covers
    // the target (#847) before the occlusion check gives up.
    let resolved = super::element::resolve_element_center_with(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        true,
    )
    .await;

    match resolved {
        Ok((cx, cy, w, h, effective_session_id)) => {
            // Occlusion guard for the CSS-selector path. `@ref` clicks are already
            // occlusion-checked in resolve_element_center, but a plain selector
            // resolves to coordinates without that check — so an overlay (modal
            // backdrop, sticky banner, the getByText located node sitting under a
            // full-screen layer) would make the coordinate click land on the
            // overlay and still report success. If the click point doesn't hit the
            // target, dispatch through the DOM instead (targets the element
            // directly). Skipped for strict `coord` mode and non-left/multi-clicks.
            let covered = if mode != "coord"
                && button == "left"
                && click_count == 1
                && parse_ref(selector_or_ref).is_none()
            {
                point_misses_element(client, &effective_session_id, selector_or_ref).await?
            } else {
                None
            };
            if let Some(cover) = covered {
                // A DOM `.click()` on a covered target reports success for a click
                // a user could not have made, and the agent then believes it hit
                // the real control. Refuse unless the caller opted in.
                if refuse_covered {
                    return Err(occluded_refusal(selector_or_ref, &cover).into());
                }
                if let Some((exp_session, exp_epoch)) = expected_epoch {
                    verify_expected_click_epoch(client, exp_session, exp_epoch).await?;
                }
                eprintln!(
                    "[click] target occluded at its click point; dispatching through \
                     the DOM (set AGENT_BROWSER_CLICK_MODE=coord to disable)"
                );
                dom_click(
                    client,
                    session_id,
                    ref_map,
                    selector_or_ref,
                    iframe_sessions,
                )
                .await?;
                return Ok(ClickOutcome::dom(
                    "something else covers its click point",
                    warning,
                ));
            }
            // Land on a jittered point inside the element rather than its exact
            // centre (Fast/Human). Zero size or Off → exact centre.
            let (tx, ty) = humanize::landing_point(
                (cx - w / 2.0, cy - h / 2.0, w, h),
                humanize::active_level(),
                humanize::next_seed(),
            );
            if super::element::semantic_pin_active(selector_or_ref) {
                let object =
                    super::element::resolve_semantic_pin(client, &effective_session_id).await?;
                let (ox, oy) =
                    super::element::frame_offset(client, &effective_session_id, &object).await?;
                if let Some(cover) = semantic_hit_test(
                    client,
                    &effective_session_id,
                    &object,
                    Some((tx - ox, ty - oy)),
                )
                .await?
                {
                    return Err(occluded_refusal(selector_or_ref, &cover).into());
                }
            }
            let guarded = scroll.header_recovered || guard_clicks || expected_epoch.is_some();
            let mut target = if guarded {
                match scroll.target {
                    Some(target) => Some(target),
                    None => {
                        let (object_id, session_id) = resolve_element_object_id(
                            client,
                            session_id,
                            ref_map,
                            selector_or_ref,
                            iframe_sessions,
                        )
                        .await?;
                        Some(ClickTargetGuard {
                            object_id,
                            session_id,
                            epoch: None,
                        })
                    }
                }
            } else {
                None
            };
            if let Some(target) = target.as_mut() {
                if let Some((exp_session, exp_epoch)) = expected_epoch {
                    if target.session_id != exp_session {
                        return Err(
                            "click stopped before press: the original document changed or could \
                             not be confirmed; no mouse button was sent"
                                .to_string()
                                .into(),
                        );
                    }
                    target.epoch = Some(exp_epoch.clone());
                } else if target.epoch.is_none() {
                    target.epoch = read_click_epoch(client, &target.session_id).await?;
                }
            }
            if let Err(message) = dispatch_click_guarded(
                client,
                &effective_session_id,
                tx,
                ty,
                button,
                click_count,
                target.as_ref(),
            )
            .await
            {
                // A wheel recovery has already acted on the page. Do not
                // replay that gesture or chase a target that moved after it.
                let retry_epoch = if scroll.header_recovered {
                    None
                } else {
                    target.and_then(|t| t.epoch.map(|e| (t.session_id, e)))
                };
                return Err(ClickAttemptError {
                    message,
                    retry_epoch,
                });
            }
            Ok(ClickOutcome::trusted("pointer", warning))
        }
        Err(e) => {
            if scroll.header_recovered {
                return Err(format!("click stopped before press: coordinate resolution failed after header wheel recovery ({e}); no mouse button was sent").into());
            }
            // (B) The coordinate path failed — typically a persistent overlay
            // failing the occlusion guard, or coordinates that won't resolve.
            // Fall back to a DOM-dispatched `.click()` on the intended element,
            // which targets the element directly instead of a screen point.
            // Skipped for strict "coord" mode and for non-left / multi-clicks
            // (a DOM `.click()` can't express right/middle/double semantics).
            if mode == "coord" || button != "left" || click_count != 1 {
                return Err(e.into());
            }
            // A persistent overlay (the @ref occlusion guard gave up): refuse
            // unless the caller opted in, for the same reason as above.
            if e.contains(" is occluded by ") && refuse_covered {
                return Err(format!(
                    "{e} To click the covered element anyway through the DOM \
                     (element.click(), isTrusted=false), add --allow-dom."
                )
                .into());
            }
            if let Some((exp_session, exp_epoch)) = expected_epoch {
                verify_expected_click_epoch(client, exp_session, exp_epoch).await?;
            }
            // An in-process frame's target the pointer could not reach: the
            // keyboard activation such targets had before.
            // A covered one (`--allow-dom`) takes the DOM click below.
            if in_iframe && !in_oopif && !e.contains(" is occluded by ") {
                let keyboard = dom_activate(
                    client,
                    session_id,
                    ref_map,
                    selector_or_ref,
                    iframe_sessions,
                )
                .await?;
                let first_line = e.lines().next().unwrap_or("").trim().to_string();
                return Ok(if keyboard {
                    ClickOutcome::trusted("keyboard", warning)
                } else {
                    ClickOutcome::dom(
                        &format!("a pointer click could not be placed ({first_line})"),
                        warning,
                    )
                });
            }
            eprintln!(
                "[click] coordinate click failed ({e}); falling back to DOM dispatch \
                 (set AGENT_BROWSER_CLICK_MODE=coord to disable)"
            );
            dom_click(
                client,
                session_id,
                ref_map,
                selector_or_ref,
                iframe_sessions,
            )
            .await
            .map_err(|dom_err| {
                // The same cause (an unknown ref) fails both paths; say it once.
                if dom_err == e {
                    e.clone()
                } else {
                    format!("{e}\n(DOM-dispatch fallback also failed: {dom_err})")
                }
            })?;
            // The daemon's stderr is not the caller's: the reason has to travel
            // in the response or nobody sees that the click was not a real one.
            let first_line = e.lines().next().unwrap_or("").trim().to_string();
            Ok(ClickOutcome::dom(
                &format!("a pointer click could not be placed ({first_line})"),
                warning,
            ))
        }
    }
}

fn occluded_refusal(target: &str, cover: &str) -> String {
    format!(
        "click refused: {target} is covered by {cover} at its click point, so a click there \
         would hit that instead. Dismiss the overlay (a cookie banner, a modal backdrop, a \
         sticky header) and click again, or add --allow-dom to click the covered element \
         through the DOM (element.click(), isTrusted=false; pages that only honour real \
         input ignore it)."
    )
}

const SEMANTIC_HIT_JS: &str = r#"function(x,y) {
    const r = this.getBoundingClientRect();
    if (typeof x !== 'number') x = r.x+r.width/2;
    if (typeof y !== 'number') y = r.y+r.height/2;
    const hit = this.ownerDocument.elementFromPoint(x,y);
    if (hit === this || this.contains(hit)) return true;
    if (!hit) return null;
    let d = '<' + hit.tagName.toLowerCase();
    if (hit.id) d += ' id="' + hit.id.slice(0,80) + '"';
    const cls = typeof hit.className === 'string' ? hit.className.trim().split(/\s+/).slice(0,2).join(' ').slice(0,80) : '';
    if (cls) d += ' class="' + cls + '"';
    d += '>';
    const text = (hit.innerText || '').trim().replace(/\s+/g,' ').slice(0,40);
    return text ? d + ' "' + text + '"' : d;
}"#;

async fn semantic_hit_test(
    client: &CdpClient,
    session: &str,
    object: &str,
    point: Option<(f64, f64)>,
) -> Result<Option<String>, String> {
    let arguments = point
        .map(|(x, y)| serde_json::json!([{"value":x},{"value":y}]))
        .unwrap_or_else(|| serde_json::json!([]));
    let reply = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object, "functionDeclaration": SEMANTIC_HIT_JS,
                "arguments": arguments, "returnByValue": true
            })),
            Some(session),
        )
        .await?;
    if reply["result"]["value"] == true {
        return Ok(None);
    }
    if let Some(cover) = reply["result"]["value"].as_str().filter(|s| !s.is_empty()) {
        return Ok(Some(cover.to_string()));
    }
    Err("semantic hit-test could not confirm the target; refusing click".into())
}

/// What covers the selector's centre, when a coordinate click there would land
/// on something OTHER than the element (an overlay on top). `None` when not
/// occluded, the element is missing, or the probe fails (so we never block a
/// click on a flaky probe — the normal coordinate path runs).
async fn point_misses_element(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
) -> Result<Option<String>, String> {
    if super::element::semantic_pin_active(selector) {
        let object = super::element::resolve_semantic_pin(client, session_id).await?;
        return semantic_hit_test(client, session_id, &object, None).await;
    }
    let js = format!(
        r#"(() => {{
            const el = document.querySelector({sel});
            if (!el) return false;
            const r = el.getBoundingClientRect();
            if (r.width === 0 || r.height === 0) return false;
            const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
            if (!hit) return false;
            // Not occluded if the hit is the element, a descendant, or an ancestor
            // wrapper (clicking those still reaches the element's handlers).
            if (hit === el || el.contains(hit) || hit.contains(el)) return false;
            let d = '<' + hit.tagName.toLowerCase();
            if (hit.id) d += ' id="' + hit.id + '"';
            const cls = typeof hit.className === 'string' ? hit.className.trim().split(/\s+/).slice(0, 2).join(' ') : '';
            if (cls) d += ' class="' + cls + '"';
            d += '>';
            const t = (hit.innerText || '').trim().replace(/\s+/g, ' ').slice(0, 40);
            return t ? d + ' "' + t + '"' : d;
        }})()"#,
        sel = serde_json::to_string(selector).unwrap_or_default()
    );
    Ok(
        match client
            .send_command_typed::<_, EvaluateResult>(
                "Runtime.evaluate",
                &EvaluateParams {
                    expression: js,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await
        {
            Ok(r) => r
                .result
                .value
                .and_then(|v| v.as_str().map(String::from))
                .filter(|s| !s.is_empty()),
            Err(_) => None,
        },
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ClickEpoch {
    frame_id: String,
    loader_id: String,
}

struct ClickTargetGuard {
    object_id: String,
    session_id: String,
    epoch: Option<ClickEpoch>,
}

#[derive(Default)]
struct ScrollBeforeClick {
    disabled: Option<String>,
    target: Option<ClickTargetGuard>,
    header_recovered: bool,
}

struct HeaderScrollPlan {
    x: f64,
    y: f64,
    dy: f64,
}

async fn read_click_epoch(client: &CdpClient, session: &str) -> Result<Option<ClickEpoch>, String> {
    let tree = tokio::time::timeout(
        Duration::from_millis(500),
        client.send_command("Page.getFrameTree", None, Some(session)),
    )
    .await
    .map_err(|_| {
        "click stopped before press: document identity could not be read; no mouse button was sent"
            .to_string()
    })??;
    let frame = &tree["frameTree"]["frame"];
    Ok(match (frame["id"].as_str(), frame["loaderId"].as_str()) {
        (Some(id), Some(loader)) if !id.is_empty() && !loader.is_empty() => Some(ClickEpoch {
            frame_id: id.to_string(),
            loader_id: loader.to_string(),
        }),
        _ => None,
    })
}

async fn verify_expected_click_epoch(
    client: &CdpClient,
    session_id: &str,
    expected: &ClickEpoch,
) -> Result<(), String> {
    if read_click_epoch(client, session_id).await?.as_ref() != Some(expected) {
        return Err("click stopped before press: the original document changed or could not be confirmed; no mouse button was sent".to_string());
    }
    Ok(())
}

async fn verify_click_epoch(client: &CdpClient, target: &ClickTargetGuard) -> Result<(), String> {
    if let Some(expected) = target.epoch.as_ref() {
        verify_expected_click_epoch(client, &target.session_id, expected).await?;
    }
    Ok(())
}

async fn click_guard_value(
    client: &CdpClient,
    target: &ClickTargetGuard,
    function: &str,
    args: Vec<Value>,
) -> Result<Value, String> {
    let reply=tokio::time::timeout(Duration::from_millis(500),client.send_command(
        "Runtime.callFunctionOn",Some(json!({"objectId":target.object_id,"functionDeclaration":function,"arguments":args,"returnByValue":true})),Some(&target.session_id),
    )).await.map_err(|_| "click stopped before press: the original target could not be rechecked; no mouse button was sent".to_string())?
        .map_err(|error|format!("click stopped before press: target check failed ({error}); no mouse button was sent"))?;
    Ok(reply["result"]["value"].clone())
}

async fn recheck_header_wheel_point(
    client: &CdpClient,
    target: &ClickTargetGuard,
    plan: &HeaderScrollPlan,
) -> Result<bool, String> {
    verify_click_epoch(client, target).await?;
    let value = click_guard_value(
        client,
        target,
        SCROLL_AND_PROBE_DISABLED_JS,
        vec![
            json!({"value":true}),
            json!({"value":plan.x}),
            json!({"value":plan.y}),
        ],
    )
    .await?;
    if value.as_str() == Some("ready") {
        return Ok(true);
    }
    if value["header"] == true {
        return Ok(false);
    }
    Err("click stopped before press: the original header wheel context could not be confirmed; no mouse button was sent".to_string())
}

/// Verify the same live node and document at the exact landing point.
async fn verify_live_click_target(
    client: &CdpClient,
    target: &ClickTargetGuard,
    point: Option<(f64, f64)>,
) -> Result<(), String> {
    verify_click_epoch(client, target).await?;
    // The landing point is top-frame; the guard hit-tests in the target's own
    // document (an in-process child frame has its own origin).
    let point = match point {
        Some((x, y)) => {
            let (ox, oy) =
                super::element::frame_offset(client, &target.session_id, &target.object_id)
                    .await
                    .map_err(|e| {
                        format!(
                            "click stopped before press: {e}; no mouse button was sent. \
                             Observe the page before trying again."
                        )
                    })?;
            Some((x - ox, y - oy))
        }
        None => None,
    };
    let args = point
        .map(|(x, y)| vec![json!({"value":x}), json!({"value":y})])
        .unwrap_or_default();
    let value = click_guard_value(client, target, CLICK_TARGET_GUARD_JS, args).await?;
    if value == true {
        return Ok(());
    }
    let reason = value.as_str().unwrap_or("target could not be confirmed");
    Err(format!("click stopped before press: {reason}; no mouse button was sent. Observe the page before trying again."))
}

const CLICK_TARGET_GUARD_JS: &str = r#"function(x,y) {
    if (!this.isConnected || this.ownerDocument.defaultView?.document!==this.ownerDocument) return 'original target context changed';
    const el=this.nodeType===1?this:this.parentElement;
    if (!el) return 'original target has no element';
    if (el.matches(':disabled')) return 'original target is disabled';
    const r=el.getBoundingClientRect();
    if (!(r.width>0 && r.height>0)) return 'original target is not visible';
    if (x===undefined || y===undefined) {x=r.left+r.width/2;y=r.top+r.height/2;}
    let hit=this.ownerDocument.elementFromPoint(x,y);
    while(hit?.shadowRoot) {
        const inner=hit.shadowRoot.elementFromPoint(x,y);
        if(!inner || inner===hit)break;
        hit=inner;
    }
    for(let node=hit;node;node=node.parentNode||node.host)if(node===el)return true;
    return 'original target no longer owns the click point';
}"#;

/// One bounded, acknowledged gesture. A canceled waiter cannot cancel Chrome,
/// so an unfinished gesture never falls back to a DOM scroll or another input.
async fn recover_header_with_wheel(
    client: &CdpClient,
    target: &ClickTargetGuard,
    plan: HeaderScrollPlan,
    budget: Duration,
) -> Result<(), String> {
    let mut input_attempted = false;
    let outcome = tokio::time::timeout(budget, async {
        if recheck_header_wheel_point(client, target, &plan).await? {
            return Ok(());
        }
        input_attempted = true;
        move_pointer(client, &target.session_id, plan.x, plan.y).await?;
        let level = humanize::active_level();
        for (dx, dy, pause) in humanize::scroll_segments(0.0, plan.dy, level, humanize::next_seed())
        {
            if recheck_header_wheel_point(client, target, &plan).await? {
                return Ok(());
            }
            client
                .send_command(
                    "Input.dispatchMouseEvent",
                    Some(
                        json!({"type":"mouseWheel","x":plan.x,"y":plan.y,"deltaX":dx,"deltaY":dy}),
                    ),
                    Some(&target.session_id),
                )
                .await?;
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
        }
        Ok::<(), String>(())
    })
    .await;
    let error = match outcome {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error)) => error,
        Err(_) => format!(
            "header wheel gesture did not finish within {}ms",
            budget.as_millis()
        ),
    };
    Err(if input_attempted {
        format!("action_outcome_unknown: click header recovery stopped after input was attempted ({error}). Chrome may still be handling it; no mouse button was sent. Inspect before trying again.")
    } else {
        format!("click stopped before press: header recovery could not be confirmed ({error}); no mouse button was sent")
    })
}

/// Existing nearest-edge preparation is unchanged. New header recovery uses
/// trusted wheel input only, with the same original handle and document epoch.
async fn scroll_into_view_if_needed(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
    coordinate_click: bool,
) -> Result<ScrollBeforeClick, ClickAttemptError> {
    let Ok((object_id, effective_session_id)) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await
    else {
        return Ok(ScrollBeforeClick::default());
    };
    let allow_header = coordinate_click
        && parse_ref(selector_or_ref).is_some()
        && !ref_map.ref_is_in_iframe(selector_or_ref);
    let epoch = if allow_header {
        read_click_epoch(client, &effective_session_id).await?
    } else {
        None
    };
    let reply = client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: SCROLL_AND_PROBE_DISABLED_JS.to_string(),
                object_id: Some(object_id.clone()),
                arguments: Some(vec![CallArgument {
                    value: Some(json!(allow_header)),
                    object_id: None,
                }]),
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;
    wait_for_paint_settled(client, &effective_session_id).await;
    let value = &reply["result"]["value"];
    let mut target = ClickTargetGuard {
        object_id,
        session_id: effective_session_id,
        epoch: None,
    };
    let mut disabled = None;
    let header_recovered = if value["header"] == true {
        let number = |name: &str| {
            value[name]
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| {
                    "click stopped before press: invalid header wheel geometry".to_string()
                })
        };
        let (x, y, dy, vw, vh) = (
            number("x")?,
            number("y")?,
            number("dy")?,
            number("vw")?,
            number("vh")?,
        );
        if x < 0.0 || y < 0.0 || x >= vw || y >= vh || dy.abs() < 1.0 || dy.abs() > vh + 1.0 {
            return Err(
                "click stopped before press: header wheel point could not be confirmed"
                    .to_string()
                    .into(),
            );
        }
        target.epoch = Some(epoch.ok_or_else(|| {
            "click stopped before press: header recovery requires document identity".to_string()
        })?);
        recover_header_with_wheel(
            client,
            &target,
            HeaderScrollPlan { x, y, dy },
            Duration::from_secs(10),
        )
        .await?;
        wait_for_paint_settled(client, &target.session_id).await;
        verify_live_click_target(client, &target, None).await?;
        true
    } else {
        // Keep the existing optional disabled probe for ordinary clicks.
        // Only an explicit header plan enters the stricter recovery protocol.
        disabled = value
            .as_str()
            .filter(|status| !status.is_empty())
            .map(String::from);
        false
    };
    Ok(ScrollBeforeClick {
        disabled,
        target: Some(target),
        header_recovered,
    })
}

const SCROLL_AND_PROBE_DISABLED_JS: &str = r#"function(allowHeader,wheelX,wheelY) {
    const el=this.nodeType===1?this:this.parentElement;
    if(!el)return '';
    const recheck=Number.isFinite(wheelX)&&Number.isFinite(wheelY);
    if(!recheck){try{el.scrollIntoView({block:'nearest',inline:'nearest',behavior:'instant'});}catch(_){}}
    if(el.matches(':disabled'))return 'disabled';
    if(el.closest('[aria-disabled="true"]'))return 'aria-disabled';
    if(!allowHeader)return '';
    if(!this.isConnected || this.ownerDocument.defaultView?.document!==this.ownerDocument)return {blocked:true};
    const doc=this.ownerDocument,w=doc.defaultView,r=el.getBoundingClientRect();
    if(!(r.width>0&&r.height>0))return recheck?{blocked:true}:'';
    const modal='dialog,[role="dialog"],[role="alertdialog"],[aria-modal="true"],[popover]';
    if(recheck){
        const at=doc.elementFromPoint(wheelX,wheelY);
        if(!at||el.closest(modal)||at.closest(modal)||!at.contains(el))return {blocked:true};
    }
    const hit=doc.elementFromPoint(r.left+r.width/2,r.top+r.height/2);
    if(hit===el||el.contains(hit))return recheck?'ready':'';
    if(!hit||el.closest(modal)||hit.closest(modal))return recheck?{blocked:true}:'';
    for(let bar=hit;bar;bar=bar.parentElement){
        if(bar.contains(el))continue;
        const style=w.getComputedStyle(bar),b=bar.getBoundingClientRect();
        const edge=(b.top<=1&&b.bottom>0)||(b.bottom>=w.innerHeight-1&&b.top<w.innerHeight);
        if(!['sticky','fixed'].includes(style.position)||!edge||b.width<w.innerWidth*.6||b.height>w.innerHeight*.35)continue;
        let scroller=doc.scrollingElement||doc.documentElement;
        for(let p=el.parentElement;p&&p!==doc.documentElement;p=p.parentElement){
            const s=w.getComputedStyle(p);
            if(/(auto|scroll)/.test(s.overflowY)&&p.scrollHeight>p.clientHeight+1){scroller=p;break;}
        }
        const page=scroller===doc.scrollingElement||scroller===doc.documentElement;
        const q=page?{left:0,top:0,right:w.innerWidth,bottom:w.innerHeight}:scroller.getBoundingClientRect();
        const left=Math.max(0,q.left),top=Math.max(0,q.top),right=Math.min(w.innerWidth,q.right),bottom=Math.min(w.innerHeight,q.bottom);
        if(right<=left||bottom<=top)return recheck?{blocked:true}:'';
        const x=recheck?wheelX:(left+right)/2,y=recheck?wheelY:(top+bottom)/2,at=doc.elementFromPoint(x,y);
        const controls='input,textarea,select,button,a,iframe,object,embed,video,audio,canvas,svg,[contenteditable],[role="button"],[role="slider"],[role="spinbutton"],[role="combobox"],[role="application"]';
        if(x<left||x>=right||y<top||y>=bottom||!at||at.closest(modal)||at.closest(controls)||bar.contains(at)||!scroller.contains(at)||!at.contains(el))return recheck?{blocked:true}:'';
        return {header:true,x,y,dy:r.top+r.height/2-(top+bottom)/2,vw:w.innerWidth,vh:w.innerHeight};
    }
    return recheck?{blocked:true}:'';
}"#;

/// A click dispatched in the DOM sends no mouse event for the position marker
/// to follow, so give it the element's centre. Only when the marker is on:
/// the rectangle read is the one extra call it costs, and it runs in the
/// isolated world like every other chrome-use read.
async fn mark_element_centre(client: &CdpClient, session_id: &str, object_id: &str) {
    if !client.position_marker().is_enabled() {
        return;
    }
    let centre = client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { const r = this.getBoundingClientRect(); \
                     return [r.left + r.width / 2, r.top + r.height / 2]; }"
                    .to_string(),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await;
    if let Ok(v) = centre {
        if let (Some(x), Some(y)) = (
            v["result"]["value"][0].as_f64(),
            v["result"]["value"][1].as_f64(),
        ) {
            client.position_marker().mark(session_id, x, y);
        }
    }
}

/// Dispatch a click through the DOM (`element.click()`) instead of via screen
/// coordinates. Targets the intended element directly, so it works when a
/// floating layer occludes the click point or the element sits in a portal that
/// confuses `elementFromPoint`. Used as the fallback for `click` and when
/// `AGENT_BROWSER_CLICK_MODE=dom`.
async fn dom_click(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    show_cursor_travelling_to(client, session_id, &effective_session_id, &object_id).await;
    if effective_session_id == session_id {
        mark_element_centre(client, session_id, &object_id).await;
    }
    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: DOM_CLICK_WITH_FOCUS_JS.to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;
    wait_for_paint_settled(client, &effective_session_id).await;
    Ok(())
}

/// `element.click()` plus the focus move a REAL mouse click performs.
///
/// A synthetic `.click()` fires the click handlers but never moves keyboard
/// focus, so on the relay (where a left click is DOM-dispatched by default)
/// `click <input>` followed by `press Meta+a` / `press Backspace` landed on
/// whichever field was focused BEFORE the click — one step behind, and on a
/// half-filled form that select-all + delete wiped the wrong field (issue #204).
/// Mirror what a trusted click does: focus the nearest focusable element
/// (the input itself, or a focusable ancestor such as a `<label>`'s control /
/// a `[tabindex]` wrapper) unless the click handler already moved focus
/// elsewhere. Focus is deliberately NOT touched when nothing focusable is
/// involved: blurring the current field on a click into empty space would fire
/// blur-validation the page did not ask for.
const DOM_CLICK_WITH_FOCUS_JS: &str = r#"function() {
    const el = this;
    const doc = el.ownerDocument || document;
    const deepActive = () => {
        let ae = doc.activeElement;
        while (ae && ae.shadowRoot && ae.shadowRoot.activeElement) ae = ae.shadowRoot.activeElement;
        return ae;
    };
    const before = deepActive();
    el.click();
    const after = deepActive();
    if (after !== before) return 'moved-by-handler';
    const focusable = el.closest
        ? el.closest('input, textarea, select, button, a[href], [contenteditable=""], [contenteditable="true"], [tabindex], summary')
        : null;
    let target = focusable;
    if (!target && el.tagName === 'LABEL' && el.control) target = el.control;
    if (!target) return 'no-focusable';
    if (target.disabled) return 'disabled';
    if (target === after || (target.contains && target.contains(after))) return 'already';
    try { target.focus({ preventScroll: true }); } catch (e) { return 'focus-failed'; }
    return 'focused';
}"#;

/// Move the on-page cursor onto the element a DOM click is about to hit, then
/// mark the click — the visible half of what `Input.dispatchMouseEvent` gives
/// for free on the coordinate path.
///
/// The centre comes from the object we already resolved for the click, not from
/// a second `resolve_element_center`: that would re-run identity verification
/// and occlusion checks for a purely cosmetic overlay, and could resolve a
/// *different* node than the one being clicked if the page moved in between.
///
/// Skipped for an element inside an iframe: `getBoundingClientRect` there is
/// frame-local, and the overlay lives in the top document, so the cursor would
/// be drawn somewhere the element isn't. Best-effort throughout — no cursor is
/// always better than no click.
async fn show_cursor_travelling_to(
    client: &CdpClient,
    page_session_id: &str,
    effective_session_id: &str,
    object_id: &str,
) {
    // The overlay is an extension feature: on a browser we launched ourselves
    // there is nobody to answer `ABExt.driveCursor`.
    if CURSOR_STATE.load(std::sync::atomic::Ordering::Relaxed) == 2
        || effective_session_id != page_session_id
        || crate::connect::relay_url().is_none()
    {
        return;
    }
    let rect = client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { const r = this.getBoundingClientRect(); \
                     return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; }"
                    .to_string(),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(effective_session_id),
        )
        .await;
    let Some(value) = rect
        .ok()
        .and_then(|v| v.get("result")?.get("value").cloned())
    else {
        return;
    };
    let (Some(x), Some(y)) = (
        value.get("x").and_then(Value::as_f64),
        value.get("y").and_then(Value::as_f64),
    ) else {
        return;
    };
    drive_cursor(client, page_session_id, x, y, false).await;
    tokio::time::sleep(std::time::Duration::from_millis(CURSOR_LEAD_MS)).await;
    drive_cursor(client, page_session_id, x, y, true).await;
}

/// Trusted activation of an element inside an iframe (issue #39). Focuses the
/// element in its own frame session, then dispatches a real Enter/Space on the
/// page session — Chrome routes the key to the focused element across frames, and
/// Enter/Space on a focused button/link/checkbox fires a `click` with
/// `isTrusted: true`, which security-sensitive embedded forms (Google Payments
/// `保存`) require. Non-activatable roles (a `div[onclick]`) can't be keyboard-
/// activated, so they fall back to a DOM `.click()`.
async fn dom_activate(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<bool, String> {
    let role = parse_ref(selector_or_ref)
        .and_then(|r| ref_map.get(&r).map(|e| e.role.clone()))
        .unwrap_or_default();
    // Space toggles checkbox-like controls; Enter activates buttons/links/menus.
    let key = match role.as_str() {
        "checkbox" | "radio" | "switch" | "option" | "menuitemcheckbox" | "menuitemradio" => {
            Some("space")
        }
        "button" | "link" | "menuitem" | "tab" | "treeitem" => Some("enter"),
        _ => None,
    };
    let Some(key) = key else {
        // Not keyboard-activatable — best effort via DOM .click() (untrusted).
        dom_click(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await?;
        return Ok(false);
    };

    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    // Focus the element in its OWN frame session so the keystroke lands on it.
    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { this.focus(); }".to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;
    // Trusted key on the page session — routed to the focused (in-frame) element.
    press_key(client, session_id, key).await?;
    wait_for_paint_settled(client, &effective_session_id).await;
    Ok(true)
}

#[path = "double_click.rs"]
mod double_click;
pub use double_click::dblclick;

/// DOM-dispatch a hover (pointer/mouse enter+move) on the element in its own
/// session. Only for a target no real pointer can be placed on (inside a
/// cross-origin frame whose position the page cannot see): the events are
/// `isTrusted: false`, so JS `mouseover`/`mouseenter` handlers run but CSS
/// `:hover` is never applied. The caller reports that, it never reads as a
/// verified hover (#500).
async fn dom_hover(
    client: &CdpClient,
    object_id: &str,
    effective_session_id: &str,
) -> Result<(), String> {
    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    const r = this.getBoundingClientRect();
                    const cx = r.left + r.width / 2, cy = r.top + r.height / 2;
                    const base = { bubbles: true, cancelable: true, view: window, clientX: cx, clientY: cy };
                    this.dispatchEvent(new PointerEvent('pointerover', base));
                    this.dispatchEvent(new PointerEvent('pointerenter', { ...base, bubbles: false }));
                    this.dispatchEvent(new MouseEvent('mouseover', base));
                    this.dispatchEvent(new MouseEvent('mouseenter', { ...base, bubbles: false }));
                    this.dispatchEvent(new MouseEvent('mousemove', base));
                }"#
                .to_string(),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(effective_session_id),
        )
        .await?;
    Ok(())
}

/// What a `hover` did, and whether the page agrees it happened (#500).
#[derive(Debug, Clone, PartialEq)]
pub struct HoverOutcome {
    /// `pointer` (a trusted `Input.dispatchMouseEvent` move at the element's
    /// hit point) or `dom` (synthetic events, `isTrusted: false`).
    pub dispatch: &'static str,
    /// Where the pointer was put, in top-level viewport CSS pixels.
    pub point: Option<(f64, f64)>,
    /// True only when a trusted pointer/mouse event from the move landed on
    /// the target or a descendant (or, for a `pointer-events: none` target,
    /// on the ancestor under the pointer).
    pub verified: bool,
    /// Set whenever the hover is not verified, or landed on an ancestor.
    pub warning: Option<String>,
    /// For a `pointer-events: none` target: the ancestor that received the
    /// trusted event instead of the target itself.
    pub received_by: Option<String>,
}

/// Scroll the target into view and find a viewport point where a real
/// pointer would land on it (#500).
///
/// The centre is tried first, then a grid inside each of the element's
/// visible boxes, because a sticky header or a cookie banner commonly
/// covers part of an element and not all of it. Each candidate is
/// hit-tested with `elementFromPoint` in the element's own tree scope (a
/// shadow root has its own), so a point counts only when the pointer there
/// would be over the element or one of its descendants.
///
/// Points are returned top-level (`gx`, `gy`, for `Input.dispatchMouseEvent`),
/// composed through every same-origin `frameElement`, and a point counts only
/// when each frame element is itself topmost in its parent there (a parent
/// overlay covering an iframe is a cover like any other). A frame the page
/// cannot see out of (cross-origin) reports `error: "cross-origin-frame"`; a
/// scaled, rotated or zoomed frame reports `error: "transformed-frame"`
/// rather than a guessed point. Up to two points at least 1px apart come
/// back, so a pointer already resting on one can still produce an event.
///
/// A target with `pointer-events: none` can never be under the pointer: the
/// hit goes to whatever is beneath it, usually its own container, which is
/// also where a page that styles `.card:hover .caption` expects the hover.
/// That case returns the point with `ancestor` set, so the caller can verify
/// the ancestor instead and say so.
const HOVER_HIT_POINT_JS: &str = r#"function() {
  const el = this;
  const doc = el.ownerDocument;
  const win = doc && doc.defaultView;
  if (!win) return { error: 'detached' };
  if (!el.isConnected) return { error: 'detached' };
  try {
    el.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'instant' });
  } catch (e) {}
  const describe = (n) => {
    if (!n || !n.tagName) return 'nothing';
    let d = '<' + n.tagName.toLowerCase();
    if (n.id) d += ' id="' + n.id + '"';
    const cls = typeof n.className === 'string' ? n.className.trim().split(/\s+/).slice(0, 2).join(' ') : '';
    if (cls) d += ' class="' + cls + '"';
    d += '>';
    const t = (n.innerText || '').trim().replace(/\s+/g, ' ').slice(0, 40);
    return t ? d + ' "' + t + '"' : d;
  };
  const scopeOf = (n, d) => {
    const root = n.getRootNode ? n.getRootNode() : d;
    return root && typeof root.elementFromPoint === 'function' ? root : d;
  };
  const rects = Array.from(el.getClientRects()).filter((r) => r.width > 0 && r.height > 0);
  if (!rects.length) return { error: 'no-box' };
  // True when `n` or any ancestor in its document (across shadow roots) has
  // a transform, an individual rotate/scale/translate, or a zoom.
  const transformedChain = (n) => {
    for (let x = n; x; x = x.parentElement || (x.getRootNode && x.getRootNode().host) || null) {
      let cs = null;
      try { cs = x.ownerDocument.defaultView.getComputedStyle(x); } catch (e) { return true; }
      if (!cs) continue;
      if (cs.transform && cs.transform !== 'none') return true;
      for (const k of ['rotate', 'scale', 'translate']) {
        if (cs[k] && cs[k] !== 'none') return true;
      }
      if (cs.zoom && cs.zoom !== '1' && cs.zoom !== 'normal') return true;
    }
    return false;
  };
  // The chain of frame elements from this document up to the top one. Each
  // must be same-origin (readable) and untransformed: a scaled, rotated or
  // zoomed frame cannot be mapped to a top-level point without guessing, so
  // it is refused before anything is sent.
  const chain = [];
  try {
    let w = win;
    while (w !== w.top) {
      const fe = w.frameElement;
      if (!fe) return { error: 'cross-origin-frame' };
      const fr = fe.getBoundingClientRect();
      // Any transform, rotate, scale, translate or zoom on the frame element
      // or an ancestor in its document changes the mapping in ways a
      // bounding rect cannot show (a 180deg rotation keeps width and
      // height), so it is refused rather than mapped.
      if (transformedChain(fe)
          || Math.abs(fr.width - fe.offsetWidth) > 0.5 || Math.abs(fr.height - fe.offsetHeight) > 0.5
          || Math.abs(w.innerWidth - fe.clientWidth) > 0.5 || Math.abs(w.innerHeight - fe.clientHeight) > 0.5) {
        return { error: 'transformed-frame', frame: describe(fe) };
      }
      chain.push(fe);
      w = w.parent;
    }
  } catch (e) { return { error: 'cross-origin-frame' }; }
  // Map a point of this document to the top level, hit-testing every frame
  // element on the way: the point must hit the frame element itself in its
  // parent, or a parent overlay would take the real pointer first.
  const lift = (x, y) => {
    for (const fe of chain) {
      const fr = fe.getBoundingClientRect();
      x += fr.left + fe.clientLeft;
      y += fr.top + fe.clientTop;
      const hit = scopeOf(fe, fe.ownerDocument).elementFromPoint(x, y);
      if (hit !== fe) return { cover: describe(hit) };
    }
    return { gx: x, gy: y };
  };
  const scope = scopeOf(el, doc);
  const vw = win.innerWidth, vh = win.innerHeight;
  const grid = [[0.5, 0.5], [0.3, 0.3], [0.7, 0.3], [0.3, 0.7], [0.7, 0.7],
                [0.5, 0.2], [0.5, 0.8], [0.2, 0.5], [0.8, 0.5]];
  let pe = 'auto';
  try { pe = win.getComputedStyle(el).pointerEvents; } catch (e) {}
  // Up to two hit points at least 1px apart, so a pointer already resting on
  // the first one can be moved to the second without leaving the target.
  const points = [];
  const apart = (x, y) => points.every((p) => Math.abs(p.x - x) >= 1 || Math.abs(p.y - y) >= 1);
  let firstMiss = null;
  let ancestorHit = null;
  const consider = (x, y, ok) => {
    if (!ok) return;
    const top = lift(x, y);
    if (top.cover) { if (!firstMiss) firstMiss = { cover: top.cover }; return; }
    if (apart(x, y)) points.push({ x, y, gx: top.gx, gy: top.gy });
  };
  for (const r of rects) {
    const l = Math.max(r.left, 0), t = Math.max(r.top, 0);
    const rr = Math.min(r.right, vw), b = Math.min(r.bottom, vh);
    if (rr - l < 1 || b - t < 1) continue;
    for (const [fx, fy] of grid) {
      if (points.length >= 2) break;
      const x = l + (rr - l) * fx, y = t + (b - t) * fy;
      const hit = scope.elementFromPoint(x, y);
      if (hit && (hit === el || el.contains(hit))) { consider(x, y, true); continue; }
      // pointer-events:none: the hit goes to what is beneath; accept only
      // the target's own (non-root) ancestor, the same one at every point.
      if (pe === 'none' && hit && hit !== doc.documentElement && hit !== doc.body && hit.contains(el)
          && (!ancestorHit || ancestorHit === hit)) {
        ancestorHit = hit;
        consider(x, y, true);
        continue;
      }
      if (!firstMiss) firstMiss = { cover: hit ? describe(hit) : null };
    }
  }
  if (points.length) {
    const out = { points: points.map((p) => ({ gx: p.gx, gy: p.gy })) };
    if (ancestorHit) out.ancestor = describe(ancestorHit);
    return out;
  }
  if (!firstMiss) return { error: 'offscreen' };
  return { error: 'covered', cover: firstMiss.cover || 'nothing at that point' };
}"#;

/// Installed on the target before the move: records the trusted pointer
/// events that reach the page, so the reply can say whether the real
/// pointer landed on the element (#500).
///
/// Why not read `:hover` back: measured on Chrome for Testing (headless and
/// headed), after a real `Input.dispatchMouseEvent` move the `:hover` rule
/// applies (`.b:hover` turns the box red) and trusted `pointerover` /
/// `mouseover` / `mousemove` reach the element, yet `el.matches(':hover')`
/// and `querySelectorAll(':hover')` evaluated over CDP still answer false /
/// empty. A check built on them would refuse every hover that worked. What
/// is checked instead is narrower and directly observable: a trusted
/// pointer/mouse event from the move landed on the element. A synthetic
/// event can never satisfy it. It does not inspect any CSS effect.
///
/// The recorder is held by a CDP remote-object handle, not stored on the
/// page. [`RecorderGuard`] stops and releases it on every exit; the 10s
/// timer only bounds the listener if even that cleanup cannot reach the page.
const HOVER_RECORDER_JS: &str = r#"function() {
  const el = this;
  const doc = el.ownerDocument;
  const rec = { events: [], stop: null };
  const types = ['pointerover', 'pointermove', 'mouseover', 'mousemove'];
  const describe = (n) => (n && n.tagName)
    ? '<' + n.tagName.toLowerCase() + (n.id ? ' id="' + n.id + '"' : '') + '>'
    : 'nothing';
  const on = (e) => {
    if (!e.isTrusted) return;
    const path = e.composedPath ? e.composedPath() : [];
    const t = path.length ? path[0] : e.target;
    if (!t || t.nodeType !== 1) return;
    rec.events.push({
      inside: t === el || el.contains(t),
      ancestor: t !== doc.documentElement && t !== doc.body && t.contains(el),
      under: describe(t),
    });
  };
  for (const ty of types) doc.addEventListener(ty, on, true);
  let timer = 0;
  rec.stop = () => {
    for (const ty of types) doc.removeEventListener(ty, on, true);
    clearTimeout(timer);
  };
  timer = setTimeout(rec.stop, 10000);
  return rec;
}"#;

/// Read a recorder (`this`): did a trusted pointer event land on the target
/// (or, for a `pointer-events: none` target, on the ancestor under the
/// pointer)? `stop` ends the recording.
const HOVER_RECORD_READ_JS: &str = r#"function(ancestorMode, stop) {
  const evs = this.events;
  if (stop) this.stop();
  const hovered = evs.some((e) => e.inside) || (ancestorMode && evs.some((e) => e.ancestor));
  const under = evs.length ? evs[evs.length - 1].under : 'no trusted mouse event reached the page';
  return { hovered, under };
}"#;

/// How long to keep reading the recorder after each move. The move's own
/// reply normally arrives after the page handled it; the retries cover a
/// page that is busy.
const HOVER_VERIFY_ATTEMPTS: u32 = 4;
const HOVER_VERIFY_INTERVAL_MS: u64 = 50;

/// What the verification probe found.
#[derive(Debug, Clone, PartialEq)]
enum HoverCheck {
    Hovered,
    NotHovered {
        under: String,
    },
    /// The probe itself failed: nothing is known either way.
    Unknown(String),
}

fn parse_hover_check(reply: Result<Value, String>) -> HoverCheck {
    let value = match reply {
        Ok(v) => v,
        Err(e) => return HoverCheck::Unknown(e),
    };
    if let Some(ex) = value.get("exceptionDetails") {
        return HoverCheck::Unknown(
            ex.get("text")
                .and_then(Value::as_str)
                .unwrap_or("the probe threw")
                .to_string(),
        );
    }
    let v = value.get("result").and_then(|r| r.get("value"));
    match v.and_then(|v| v.get("hovered")).and_then(Value::as_bool) {
        Some(true) => HoverCheck::Hovered,
        Some(false) => HoverCheck::NotHovered {
            under: v
                .and_then(|v| v.get("under"))
                .and_then(Value::as_str)
                .unwrap_or("nothing")
                .to_string(),
        },
        None => HoverCheck::Unknown("the probe returned no answer".to_string()),
    }
}

/// The message for a hover the hit test refused before anything was
/// dispatched. `None` for a reply that carries a point.
fn hover_refusal(selector_or_ref: &str, reply: &Value) -> Option<String> {
    let error = reply.get("error").and_then(Value::as_str)?;
    Some(match error {
        "no-box" => format!(
            "hover failed: {selector_or_ref} has no visible box (display:none, zero size, or \
             not rendered), so there is no point to put the pointer on. If it appears only \
             after another hover, hover its trigger first"
        ),
        "offscreen" => format!(
            "hover failed: {selector_or_ref} is still outside the viewport after scrolling it \
             into view (a clipped scroll container or a transform), so a pointer cannot reach it"
        ),
        "covered" => format!(
            "hover refused: {selector_or_ref} is covered by {} at every point tried, so the \
             pointer would hover that instead. Dismiss the overlay (a cookie banner, a modal \
             backdrop, a sticky header) and hover again",
            reply
                .get("cover")
                .and_then(Value::as_str)
                .unwrap_or("another element")
        ),
        "detached" => format!(
            "hover failed: {selector_or_ref} is no longer in the page. Take a fresh snapshot"
        ),
        "transformed-frame" => format!(
            "hover refused: {selector_or_ref} is inside a frame that is scaled, rotated or \
             zoomed ({}), so chrome-use cannot map it to a screen point without guessing; \
             nothing was sent",
            reply
                .get("frame")
                .and_then(Value::as_str)
                .unwrap_or("an iframe")
        ),
        other => format!("hover failed: {selector_or_ref}: {other}"),
    })
}

/// Stops and releases a selector or coordinate hover event recorder:
/// normally (`finish`), on an early `?` return, or when the command future is
/// dropped (cancelled). Drop cannot await, so it hands the two CDP calls to a
/// detached task on the current runtime.
struct RecorderGuard {
    client: std::sync::Arc<CdpClient>,
    session: String,
    object_id: Option<String>,
}

impl RecorderGuard {
    async fn release(client: &CdpClient, session: &str, object_id: &str) {
        let _ = client
            .send_command(
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": object_id,
                    "functionDeclaration": "function() { try { this.stop(); } catch (e) {} }",
                })),
                Some(session),
            )
            .await;
        let _ = client
            .send_command(
                "Runtime.releaseObject",
                Some(json!({ "objectId": object_id })),
                Some(session),
            )
            .await;
    }

    /// Stop and release, then disarm. The id stays in the guard until both
    /// calls have completed: if this future is dropped while they are
    /// pending (the command was cancelled mid-cleanup), Drop still finds the
    /// id and runs the backstop release. A second stop/release of the same
    /// object is harmless; a missing one leaks the RemoteObject.
    async fn finish(mut self) {
        if let Some(id) = self.object_id.clone() {
            Self::release(&self.client, &self.session, &id).await;
        }
        self.object_id = None;
    }
}

impl Drop for RecorderGuard {
    fn drop(&mut self) {
        let Some(id) = self.object_id.take() else {
            return;
        };
        let (client, session) = (self.client.clone(), self.session.clone());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { RecorderGuard::release(&client, &session, &id).await });
        }
    }
}

/// The order to try the hit points in. A pointer already resting on the
/// first point would get no event from a move to the same place, so a
/// second hit point, when there is one, goes first then.
fn order_hover_points(points: &[(f64, f64)], resting: Option<(f64, f64)>) -> Vec<(f64, f64)> {
    let at = |p: (f64, f64), q: (f64, f64)| (p.0 - q.0).abs() < 0.5 && (p.1 - q.1).abs() < 0.5;
    let mut out: Vec<(f64, f64)> = points.to_vec();
    if let (Some(r), true) = (resting, out.len() > 1) {
        if at(out[0], r) {
            out.swap(0, 1);
        }
    }
    out
}

/// Hover an element the way a user does, and report only what the page
/// confirms (#500).
///
/// The old relay path dispatched synthetic `mouseover`/`mouseenter` events
/// and returned success. Those events are `isTrusted: false`, and Chrome
/// never applies CSS `:hover` for them, so a caption styled
/// `.figure:hover .figcaption { display: block }` stayed hidden while the
/// command printed `✓ Done`.
///
/// Steps: scroll into view, find hit points where the pointer is over the
/// element through every frame level (refusing when something covers it or a
/// frame is transformed), move the real pointer there, then confirm a
/// trusted pointer event from the move landed on the element (see
/// [`HOVER_RECORDER_JS`]; this is the guarantee, not any CSS effect). A move
/// the page does not confirm is an error. A target no real pointer can reach
/// (inside a cross-origin frame) gets synthetic events and a warning that
/// the effect is unknown.
///
/// `resting` is where the daemon last put the pointer; `moved_to` is set to
/// every point actually dispatched, so the caller's mouse state follows the
/// real pointer even when this returns an error.
pub async fn hover_reporting(
    client: &std::sync::Arc<CdpClient>,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
    resting: Option<(f64, f64)>,
    moved_to: &mut Option<(f64, f64)>,
) -> Result<HoverOutcome, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    let reply = client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: HOVER_HIT_POINT_JS.to_string(),
                object_id: Some(object_id.clone()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;
    let point = reply
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(Value::Null);

    if point.get("error").and_then(Value::as_str) == Some("cross-origin-frame") {
        dom_hover(client, &object_id, &effective_session_id).await?;
        return Ok(HoverOutcome {
            dispatch: "dom",
            point: None,
            verified: false,
            received_by: None,
            warning: Some(format!(
                "hover unverified: {selector_or_ref} is inside a cross-origin frame, where \
                 chrome-use cannot place a real pointer, so it sent synthetic \
                 mouseover/mouseenter events (isTrusted=false). Whether the page reacted to them \
                 is unknown, and CSS :hover is never applied by them. Check the effect with \
                 `snapshot` before relying on it"
            )),
        });
    }
    if let Some(refusal) = hover_refusal(selector_or_ref, &point) {
        return Err(refusal);
    }
    let points: Vec<(f64, f64)> = point
        .get("points")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|p| Some((p.get("gx")?.as_f64()?, p.get("gy")?.as_f64()?)))
                .collect()
        })
        .unwrap_or_default();
    if points.is_empty() {
        return Err(format!(
            "hover failed: could not compute a point on {selector_or_ref} (the page returned \
             {point})"
        ));
    }
    let ancestor = point
        .get("ancestor")
        .and_then(Value::as_str)
        .map(String::from);

    let recorder = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": object_id,
                "functionDeclaration": HOVER_RECORDER_JS,
                "returnByValue": false,
            })),
            Some(&effective_session_id),
        )
        .await
        .ok()
        .and_then(|r| r.get("result")?.get("objectId")?.as_str().map(String::from));
    // From here on every exit, including `?` and cancellation, stops and
    // releases the recorder.
    let guard = RecorderGuard {
        client: client.clone(),
        session: effective_session_id.clone(),
        object_id: recorder.clone(),
    };

    restore_rendering_if_hidden(client, session_id).await;
    let order = order_hover_points(&points, resting);
    let mut check =
        HoverCheck::Unknown("the event recorder could not be installed on the element".to_string());
    let mut last = order[0];
    for &(mx, my) in &order {
        // Top-level coordinates go to the page session: Chrome hit-tests
        // them through every frame, the same as a user's pointer. Same
        // parameters as `mouse move`.
        client
            .send_command_typed::<_, Value>(
                "Input.dispatchMouseEvent",
                &DispatchMouseEventParams {
                    event_type: "mouseMoved".to_string(),
                    x: mx,
                    y: my,
                    button: Some("none".to_string()),
                    buttons: Some(0),
                    click_count: None,
                    delta_x: None,
                    delta_y: None,
                    modifiers: None,
                    force: None,
                },
                Some(session_id),
            )
            .await?;
        client.position_marker().mark(session_id, mx, my);
        last = (mx, my);
        *moved_to = Some(last);
        let Some(rec) = recorder.as_deref() else {
            break;
        };
        for attempt in 0..HOVER_VERIFY_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(HOVER_VERIFY_INTERVAL_MS))
                    .await;
            }
            check = parse_hover_check(
                client
                    .send_command(
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": rec,
                            "functionDeclaration": HOVER_RECORD_READ_JS,
                            "arguments": [{ "value": ancestor.is_some() }, { "value": false }],
                            "returnByValue": true,
                        })),
                        Some(&effective_session_id),
                    )
                    .await,
            );
            if check == HoverCheck::Hovered || matches!(check, HoverCheck::Unknown(_)) {
                break;
            }
        }
        if check == HoverCheck::Hovered || matches!(check, HoverCheck::Unknown(_)) {
            break;
        }
    }
    guard.finish().await;
    // A pointer that was already resting on the only hit point gets no new
    // event from a move to the same place: that proves nothing either way.
    let resting_on_only_point = order.len() == 1
        && resting.is_some_and(|r| (r.0 - last.0).abs() < 0.5 && (r.1 - last.1).abs() < 0.5);
    if resting_on_only_point && matches!(check, HoverCheck::NotHovered { .. }) {
        check = HoverCheck::Unknown(
            "the pointer was already resting on the only point inside the target, so the move \
             produced no new event to confirm"
                .to_string(),
        );
    }
    hover_outcome(selector_or_ref, last, ancestor.as_deref(), check)
}

/// Records the first trusted pointer/mouse move the top document sees, and
/// what is under it; read back by [`HOVER_POINT_READ_JS`]. The recorder is
/// held only through its remote object handle, with no named page property.
/// The guard requests listener cleanup on every command exit; the timer bounds
/// their lifetime if cleanup cannot reach a still-running document.
const HOVER_POINT_PROBE_JS: &str = r#"(() => {
  const describe = (n) => {
    if (!n || !n.tagName) return 'nothing';
    let d = '<' + n.tagName.toLowerCase();
    if (n.id) d += ' id="' + n.id + '"';
    const cls = typeof n.className === 'string' ? n.className.trim().split(/\s+/).slice(0, 2).join(' ') : '';
    if (cls) d += ' class="' + cls + '"';
    d += '>';
    const t = (n.innerText || '').trim().replace(/\s+/g, ' ').slice(0, 40);
    return t ? d + ' "' + t + '"' : d;
  };
  const seen = { hit: null };
  const record = (e) => { if (e.isTrusted && !seen.hit) seen.hit = describe(e.composedPath ? e.composedPath()[0] : e.target); };
  addEventListener('pointermove', record, true);
  addEventListener('mousemove', record, true);
  let timer = 0;
  const stop = () => {
    removeEventListener('pointermove', record, true);
    removeEventListener('mousemove', record, true);
    clearTimeout(timer);
  };
  timer = setTimeout(stop, 10000);
  return {
    seen,
    describe,
    stop,
  };
})()"#;

/// Called on the recorder: what it saw, and the element under (x, y).
const HOVER_POINT_READ_JS: &str = r#"function(x, y) {
  const under = document.elementFromPoint(x, y);
  const frame = !!under && /^(IFRAME|FRAME)$/.test(under.tagName);
  return { probe: true, hit: this.seen.hit, under: this.describe(under), frame };
}"#;

/// Hover a viewport point (`hover <x> <y>`, #662): a trusted pointer move to
/// (x, y) in top-level CSS pixels, the same event a selector hover sends.
/// Verified when the top document saw a trusted move; a point inside a
/// cross-origin frame is moved to but cannot be confirmed from here.
pub async fn hover_point(
    client: &std::sync::Arc<CdpClient>,
    session_id: &str,
    x: f64,
    y: f64,
    resting: Option<(f64, f64)>,
) -> Result<HoverOutcome, String> {
    let recorder = client
        .send_command(
            "Runtime.evaluate",
            Some(json!({ "expression": HOVER_POINT_PROBE_JS, "returnByValue": false })),
            Some(session_id),
        )
        .await
        .ok()
        .filter(|r| r.get("exceptionDetails").is_none())
        .and_then(|r| r.get("result")?.get("objectId")?.as_str().map(String::from));
    let guard = RecorderGuard {
        client: client.clone(),
        session: session_id.to_string(),
        object_id: recorder.clone(),
    };
    let probe = recorder.is_some();
    restore_rendering_if_hidden(client, session_id).await;
    // A move to where the pointer already rests produces no event: step off
    // by one pixel first so the page sees an arrival at the point.
    let mut moves = Vec::new();
    if resting.is_some_and(|(rx, ry)| (rx - x).abs() < 0.5 && (ry - y).abs() < 0.5) {
        moves.push((if x >= 1.0 { x - 1.0 } else { x + 1.0 }, y));
    }
    moves.push((x, y));
    for (mx, my) in moves {
        client
            .send_command_typed::<_, Value>(
                "Input.dispatchMouseEvent",
                &DispatchMouseEventParams {
                    event_type: "mouseMoved".to_string(),
                    x: mx,
                    y: my,
                    button: Some("none".to_string()),
                    buttons: Some(0),
                    click_count: None,
                    delta_x: None,
                    delta_y: None,
                    modifiers: None,
                    force: None,
                },
                Some(session_id),
            )
            .await?;
        client.position_marker().mark(session_id, mx, my);
    }
    let mut read = Value::Null;
    if let Some(recorder) = recorder.as_deref() {
        for attempt in 0..HOVER_VERIFY_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(HOVER_VERIFY_INTERVAL_MS))
                    .await;
            }
            read = client
                .send_command(
                    "Runtime.callFunctionOn",
                    Some(json!({
                        "objectId": recorder,
                        "functionDeclaration": HOVER_POINT_READ_JS,
                        "arguments": [{ "value": x }, { "value": y }],
                        "returnByValue": true,
                    })),
                    Some(session_id),
                )
                .await
                .ok()
                .and_then(|r| r.get("result")?.get("value").cloned())
                .unwrap_or(Value::Null);
            if read.get("hit").is_some_and(|h| !h.is_null()) {
                break;
            }
        }
    }
    guard.finish().await;
    Ok(hover_point_outcome(x, y, probe, &read))
}

#[cfg(test)]
#[path = "hover_point_tests.rs"]
mod hover_point_tests;

/// The reply for a coordinate hover, from what the page reported.
fn hover_point_outcome(x: f64, y: f64, probe: bool, read: &Value) -> HoverOutcome {
    let point = Some((x, y));
    let hit = read.get("hit").and_then(Value::as_str).map(String::from);
    let under = read.get("under").and_then(Value::as_str).map(String::from);
    if let Some(hit) = hit {
        return HoverOutcome {
            dispatch: "pointer",
            point,
            verified: true,
            warning: None,
            received_by: Some(hit),
        };
    }
    let why = if !probe {
        "the event check could not be installed on the page".to_string()
    } else if read.get("frame") == Some(&Value::Bool(true)) {
        format!(
            "the point is inside a frame ({}), whose events the page's top document does not \
             see",
            under.as_deref().unwrap_or("an iframe")
        )
    } else {
        format!(
            "no trusted pointer event reached the page there (the element under it is {})",
            under.as_deref().unwrap_or("unknown")
        )
    };
    HoverOutcome {
        dispatch: "pointer",
        point,
        verified: false,
        warning: Some(format!(
            "hover unverified: a real mouse move was dispatched at ({x:.0}, {y:.0}), but {why}. \
             Check the effect with `snapshot` before relying on it"
        )),
        received_by: under,
    }
}

/// Turn the verification result into the reply: confirmed is success,
/// contradicted is an error, unknown is success with a warning that says so.
fn hover_outcome(
    selector_or_ref: &str,
    (gx, gy): (f64, f64),
    ancestor: Option<&str>,
    check: HoverCheck,
) -> Result<HoverOutcome, String> {
    let point = Some((gx, gy));
    match check {
        HoverCheck::Hovered => Ok(HoverOutcome {
            dispatch: "pointer",
            point,
            verified: true,
            warning: ancestor.map(|a| {
                format!(
                    "{selector_or_ref} has pointer-events:none, so no pointer event can land on \
                     it; the trusted event landed on its ancestor {a} instead"
                )
            }),
            received_by: ancestor.map(String::from),
        }),
        HoverCheck::NotHovered { under } => Err(format!(
            "hover did not take effect: a real mouse move was dispatched at ({gx:.0}, {gy:.0}), \
             but no trusted pointer event reached {} (last one went to: {under}). The page may \
             have moved or re-rendered the element, or this tab is not receiving input. Take a \
             fresh snapshot and hover again; `mouse move <x> <y>` places the pointer by hand",
            ancestor.unwrap_or(selector_or_ref)
        )),
        HoverCheck::Unknown(why) => Ok(HoverOutcome {
            dispatch: "pointer",
            point,
            verified: false,
            warning: Some(format!(
                "hover unverified: a real mouse move was dispatched at ({gx:.0}, {gy:.0}), but \
                 whether a trusted event landed on the element is unknown ({why}). Check the \
                 effect with `snapshot` before relying on it"
            )),
            received_by: None,
        }),
    }
}

/// DOM-dispatch an HTML5 drag-and-drop from `source` to `target` in their shared
/// session — the relay/iframe-safe counterpart to the coordinate drag, which
/// drifts to the foreground tab over the relay and can't reach an OOPIF (issues
/// #31/#36). Covers HTML5 DnD (sortable lists, file/card boards); pointer-driven
/// drag (canvas, sliders) still needs the coordinate path. Errors if source and
/// target live in different frames — a synthetic cross-frame DnD isn't reliable.
pub async fn dom_drag(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    source: &str,
    target: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (src_obj, src_session) =
        resolve_element_object_id(client, session_id, ref_map, source, iframe_sessions).await?;
    let (tgt_obj, tgt_session) =
        resolve_element_object_id(client, session_id, ref_map, target, iframe_sessions).await?;
    if src_session != tgt_session {
        return Err(
            "drag source and target are in different frames; cross-frame drag-and-drop over the \
             relay isn't supported — drag within a single frame, or use a launched browser with \
             AGENT_BROWSER_CLICK_MODE=coord"
                .to_string(),
        );
    }
    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function(target) {
                    const dt = new DataTransfer();
                    const ev = (type, el) => el.dispatchEvent(
                        new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer: dt }));
                    ev('dragstart', this);
                    ev('drag', this);
                    ev('dragenter', target);
                    ev('dragover', target);
                    ev('drop', target);
                    ev('dragend', this);
                }"#
                .to_string(),
                object_id: Some(src_obj),
                arguments: Some(vec![CallArgument {
                    value: None,
                    object_id: Some(tgt_obj),
                }]),
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&src_session),
        )
        .await?;
    wait_for_paint_settled(client, &src_session).await;
    Ok(())
}

pub async fn fill(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    value: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    fill_reporting(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        value,
        iframe_sessions,
    )
    .await
    .map(|outcome| outcome.engine)
}

/// What `fill` did, beyond "the field now holds the value".
pub struct FillOutcome {
    /// The path that wrote the value (`input`, `contenteditable`, `monaco`, ...).
    pub engine: String,
    /// Set when the value is in the field but was written in a way some pages
    /// do not register (issue #358): the caller must surface it, not print `✓`.
    pub warning: Option<String>,
}

/// Input types whose value a trusted `Input.insertText` can replace: they
/// support `select()` and take typed text. Date/time/color/range pickers,
/// checkboxes and file inputs have no text to select, so they keep the
/// native-setter path.
const TRUSTED_FILL_INPUT_TYPES: &str =
    "['text', 'search', 'url', 'tel', 'email', 'password', 'number']";

/// `fill` for plain `<input>`/`<textarea>` used to write the value with the
/// prototype setter and dispatch synthetic `input`/`change` events. Those
/// events carry `isTrusted: false`. React and Vue accept them, but a page that
/// only honours real input (checks `event.isTrusted`, or listens for
/// `beforeinput`, which the old path never fired) saw nothing: the field
/// displayed the new text, the read-back matched, `fill` printed `✓`, and the
/// page's own state (the dialog's Save button, the value it submits) never
/// changed (issue #358, LinkedIn's edit-intro dialog).
///
/// So the text-like fields now go the way a user's edit goes: focus, select
/// the current value, then CDP `Input.insertText`, which replaces the
/// selection and fires trusted `beforeinput` + `input`; the blur that follows
/// fires a trusted `change`. The synthetic path remains the fallback when the
/// trusted insert does not produce the value (a `maxlength` shorter than the
/// value, an input mask), and then the caller is told.
pub async fn fill_reporting(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    value: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<FillOutcome, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    let first = fill_object(client, &effective_session_id, &object_id, value).await;
    let err = match first {
        Err(e) if is_stale_object_error(&e) => e,
        other => return other,
    };

    // The remote object the fill was working on stopped existing part-way
    // through (observed on the relay as "Could not find object with given id"
    // after the trusted insert had already landed). The fill may or may not
    // have written the value, so a blind replay could type it twice. Re-resolve
    // the element once and READ it first: if the value is already there,
    // report that instead of touching the field again; only a field that does
    // not hold it gets one more fill, on the fresh handle.
    let (fresh_id, fresh_session) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await
    .map_err(|e2| {
        format!("{err} (the element handle went stale mid-fill; re-resolving it failed: {e2})")
    })?;
    let note = "the element handle went stale mid-fill (the page's remote object was \
                discarded); the element was re-resolved";
    match read_value_of(client, &fresh_session, &fresh_id).await {
        Some(current) if current == value => Ok(FillOutcome {
            // Nothing was written on this pass; the value was read back.
            engine: "reread".to_string(),
            warning: Some(format!(
                "{note} and already holds the requested value, so it was not re-typed. \
                 Confirm any page state that depends on the input events before relying on it"
            )),
        }),
        // Unknown is not "different": a field that cannot be read back may
        // already hold the value, and writing again could type it twice.
        None => Err(format!(
            "{err} (the element handle went stale mid-fill; the field's value is unknown: it \
             could not be read back after the element was re-resolved, so nothing was written \
             again. Check it with `get value {selector_or_ref}` before repeating the fill)"
        )),
        Some(_) => {
            let mut outcome = fill_object(client, &fresh_session, &fresh_id, value)
                .await
                .map_err(|e2| format!("{err} (re-resolved once and filled again: {e2})"))?;
            outcome.warning = Some(join_warnings(
                format!("{note}, did not hold the value, and was filled once more"),
                outcome.warning.take(),
            ));
            Ok(outcome)
        }
    }
}

/// Elements are resolved in the isolated world (`quiet_dom`), where the
/// page's own JS is out of reach. Monaco, CodeMirror and Ace keep their model
/// in page JS (`window.monaco`, the `CodeMirror` instance, Ace's `env.editor`
/// on its container), so `fill` has to
/// reach them from the main world: the same element's main-world handle, or
/// None to keep the one we have.
pub(crate) async fn rich_editor_main_twin(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
) -> Option<String> {
    let probe = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": object_id,
                "functionDeclaration": "function () { const s = '.monaco-editor, .CodeMirror, .cm-editor, .ace_editor'; return !!((this.closest && this.closest(s)) || (this.querySelector && this.querySelector(s))); }",
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await
        .ok()?;
    if probe.pointer("/result/value").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let node = client
        .send_command(
            "DOM.describeNode",
            Some(json!({ "objectId": object_id })),
            Some(session_id),
        )
        .await
        .ok()?;
    let backend = node
        .pointer("/node/backendNodeId")
        .and_then(|v| v.as_i64())?;
    let main = client
        .send_command(
            "DOM.resolveNode",
            Some(json!({ "backendNodeId": backend, "__cuMain": true })),
            Some(session_id),
        )
        .await
        .ok()?;
    main.pointer("/object/objectId")
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// A CDP error meaning a remote object id we hold is no longer valid: the
/// inspector session or execution context that minted it is gone. The element
/// itself may well still be there under a fresh handle.
pub fn is_stale_object_error(e: &str) -> bool {
    e.contains("Could not find object with given id") || e.contains("Invalid remote object id")
}

/// [`fill_reporting`] for an element already resolved to a remote object on
/// `session_id`, e.g. one found in a child frame's isolated world (`auth
/// login` in a sign-in iframe, #449).
pub async fn fill_object(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    value: &str,
) -> Result<FillOutcome, String> {
    let object_id = rich_editor_main_twin(client, session_id, object_id)
        .await
        .unwrap_or_else(|| object_id.to_string());
    let effective_session_id = session_id.to_string();
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: fill_function(value, true),
                object_id: Some(object_id.clone()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    if let Some(ex) = result.exception_details {
        return Err(format!("fill failed: {}", ex.text));
    }

    let mut engine = result
        .result
        .value
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "input".to_string());

    let range_commit = match engine.as_str() {
        "input-date-range-tab" => Some("tab"),
        "input-date-range-button" => Some("button"),
        _ => None,
    };
    if engine == "input-trusted" || range_commit.is_some() {
        if range_commit.is_some() {
            wait_for_paint_settled(client, &effective_session_id).await;
            let prepared = call_on(
                client,
                &effective_session_id,
                &object_id,
                PREPARE_RANGE_DATE_JS,
            )
            .await?;
            if prepared.result.value != Some(json!(true)) {
                return Err("date range input is read-only, disabled, detached or did not keep focus; confirm the other bound or use the picker".to_string());
            }
            if range_commit == Some("button") {
                // rc-picker 2.x opens its editor from a key event, not focus
                // alone. This navigation key enters editing without submitting.
                press_key(client, &effective_session_id, "ArrowRight").await?;
                wait_for_paint_settled(client, &effective_session_id).await;
                if call_on(
                    client,
                    &effective_session_id,
                    &object_id,
                    PREPARE_RANGE_DATE_JS,
                )
                .await?
                .result
                .value
                    != Some(json!(true))
                {
                    return Err(
                        "date range input did not stay editable after opening its picker"
                            .to_string(),
                    );
                }
            }
        }
        return fill_input_trusted(
            client,
            &effective_session_id,
            &object_id,
            value,
            range_commit,
        )
        .await;
    }

    finish_fill(
        client,
        &effective_session_id,
        &object_id,
        value,
        &mut engine,
    )
    .await
    .map(|warning| FillOutcome { engine, warning })
}

/// The trusted half of [`fill_reporting`] for a text `<input>`/`<textarea>`
/// that the page script has already focused and selected.
async fn fill_input_trusted(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    value: &str,
    range_commit: Option<&str>,
) -> Result<FillOutcome, String> {
    let inserted = client
        .send_command_typed::<_, Value>(
            "Input.insertText",
            &InsertTextParams {
                text: value.to_string(),
            },
            Some(session_id),
        )
        .await;
    // An empty insert does not delete a selection; Delete does, with the same
    // trusted beforeinput/input a user's key produces.
    let inserted = match inserted {
        Ok(_) if value.is_empty() => press_key(client, session_id, "Delete").await,
        other => other.map(|_| ()),
    };
    if let Some(commit) = range_commit {
        inserted.map_err(|e| format!("date range input insert failed: {e}"))?;
        // rc-picker requires confirmation before focus leaves an uncommitted
        // bound. Tab confirms that bound without submitting the surrounding form.
        // Never blur/refocus or replay a rejected date with synthetic events.
        verify_fill_value(client, session_id, object_id, value, "input-date-range").await?;
        if commit == "tab" {
            press_key(client, session_id, "Tab").await?;
        } else {
            confirm_range_date_button(client, session_id, object_id, value).await?;
        }
        let actual =
            verify_fill_value(client, session_id, object_id, value, "input-date-range").await?;
        return Ok(FillOutcome {
            engine: "input-date-range".to_string(),
            warning: Some(join_warnings(
                "the picker confirmed this date bound; focus may have moved to the next field. Verify both dates before running the query".to_string(),
                reformatted_warning(value, &actual, "input-date-range"),
            )),
        });
    }
    if inserted.is_ok() {
        let _ = call_on(client, session_id, object_id, FILL_TRUSTED_TAIL_JS).await;
        if let Ok(actual) = verify_fill_value(client, session_id, object_id, value, "input").await {
            return Ok(FillOutcome {
                engine: "input".to_string(),
                warning: reformatted_warning(value, &actual, "input"),
            });
        }
    }
    let trusted_read = read_value_of(client, session_id, object_id).await;

    // The trusted insert did not leave the value in the field. Write it the
    // old way so the field still ends up holding what was asked for, but say
    // so: a page that ignores untrusted input will not have registered it.
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: fill_function(value, false),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;
    if let Some(ex) = result.exception_details {
        return Err(format!("fill failed: {}", ex.text));
    }
    if result.result.value.as_ref().and_then(Value::as_str) == Some("input-range-no-fallback") {
        return Err("the control became a date range picker during fill; no synthetic overwrite was attempted".to_string());
    }
    let mut engine = "input".to_string();
    let formatted = finish_fill(client, session_id, object_id, value, &mut engine).await?;
    // Never echo a card number or password in the explanation (#372).
    let sensitive = Box::pin(super::sensitive::is_sensitive_object(
        client, session_id, object_id,
    ))
    .await;
    let why = match (&inserted, trusted_read) {
        (Err(e), _) => format!("the trusted insert failed ({e})"),
        (Ok(()), Some(actual)) => format!(
            "typing it the way a user does left {} in the field (a maxlength, mask or \
             formatter rewrote it)",
            if sensitive {
                super::sensitive::masked(&actual)
            } else {
                quote_short(&actual)
            }
        ),
        (Ok(()), None) => "typing it the way a user does did not produce it".to_string(),
    };
    Ok(FillOutcome {
        engine: format!("{engine}-synthetic"),
        warning: Some(join_warnings(
            format!(
            "the field holds the value, but {why}, so it was written with the value setter and \
             synthetic events (isTrusted=false). A page that only honours real input will not \
             have registered it; check the page's own state (e.g. a Save button enabling) \
             before relying on it"
            ),
            formatted,
        )),
    })
}

/// Recognize public Ant Design / rc-picker range markup with two picker inputs.
/// Newer fields expose their bound; older controls use a confirmation popup.
/// Ordinary Ant Design text inputs retain the normal fill path.
const RANGE_DATE_INPUT_JS: &str = r#"function() {
    const range = this.closest('.ant-picker-range, .rc-picker-range');
    if (this.tagName !== 'INPUT' || !range
        || !this.closest('.ant-picker-input, .rc-picker-input')
        || range.querySelectorAll('.ant-picker-input input, .rc-picker-input input').length !== 2) return '';
    return this.hasAttribute('date-range') ? 'input-date-range-tab' : 'input-date-range-button';
}"#;

// Older rc-picker inputs are initially read-only. React makes them editable
// after focus; wait for that render instead of overwriting the readOnly flag.
const PREPARE_RANGE_DATE_JS: &str = r#"function() {
    let active = this.ownerDocument.activeElement;
    while (active && active.shadowRoot && active.shadowRoot.activeElement) active = active.shadowRoot.activeElement;
    if (!this.isConnected || this.readOnly || this.disabled || active !== this) return false;
    this.select();
    return true;
}"#;

/// rc-picker 2.x confirms a time range with its popup's OK button. Only a unique,
/// visible, enabled type=button in a range popup is eligible; never press Enter
/// into the containing form or fall back to a synthetic click.
async fn confirm_range_date_button(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    expected: &str,
) -> Result<(), String> {
    const FIND: &str = r#"function() {
        const doc = this.ownerDocument;
        const visible = el => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el); return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none' && Number(s.opacity || '1') > 0 && (!el.checkVisibility || el.checkVisibility({opacityProperty:true, visibilityProperty:true})); };
        if (doc.activeElement !== this) return {error:'date input lost focus before confirmation'};
        const panels = [...doc.querySelectorAll('.ant-picker-dropdown-range:not(.ant-picker-dropdown-hidden), .rc-picker-dropdown-range:not(.rc-picker-dropdown-hidden)')].filter(visible);
        if (!panels.length) return {retry:true};
        if (panels.length !== 1) return {error:'no unique visible date range popup'};
        // Only popup motion affects geometry; a previous button's ripple must not block the next bound.
        if (panels[0].getAnimations().some(a => a.playState === 'running')) return {retry:true};
        const allButtons = [...panels[0].querySelectorAll('.ant-picker-ok button, .rc-picker-ok button')];
        if (!allButtons.length) return {blur:true};
        if (doc.defaultView !== doc.defaultView.top) return {error:'date popup confirmation in a child frame requires explicit picker interaction'};
        const buttons = allButtons.filter(b => b.type === 'button' && !b.disabled && visible(b));
        if (buttons.length !== 1) return {error:'no unique enabled date confirmation button'};
        const button = buttons[0], r = button.getBoundingClientRect();
        const x = r.left+r.width/2, y = r.top+r.height/2, hit = doc.elementFromPoint(x,y);
        if (hit !== button && !button.contains(hit)) return {error:'date confirmation button is covered'};
        return {x,y};
    }"#;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        let data = call_on(client, session_id, object_id, FIND)
            .await?
            .result
            .value
            .unwrap_or(Value::Null);
        if data["retry"].as_bool() == Some(true) && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            continue;
        }
        if data["blur"].as_bool() == Some(true) {
            call_on(
                client,
                session_id,
                object_id,
                "function() { this.blur(); return true; }",
            )
            .await?;
            return Ok(());
        }
        let (Some(x), Some(y)) = (data["x"].as_f64(), data["y"].as_f64()) else {
            return Err(format!(
                "date range confirmation failed: {}",
                data["error"]
                    .as_str()
                    .unwrap_or("popup did not become ready")
            ));
        };
        move_pointer(client, session_id, x, y).await?;
        verify_fill_value(client, session_id, object_id, expected, "input-date-range").await?;
        // Hover and popup motion can move the button. Recheck the target after
        // pointer travel, and refuse instead of clicking a time cell by mistake.
        let current = call_on(client, session_id, object_id, FIND)
            .await?
            .result
            .value
            .unwrap_or(Value::Null);
        if current["x"].as_f64() != Some(x) || current["y"].as_f64() != Some(y) {
            if std::time::Instant::now() < deadline {
                continue;
            }
            return Err("date range confirmation button moved before the click".to_string());
        }
        return dispatch_click(client, session_id, x, y, "left", 1).await;
    }
}

/// After a trusted insert: leave the field the way a user leaving it would.
/// `blur()` fires a trusted `change` + `focusout` (the value changed since
/// focus), which is what blur-triggered validation and lookups listen for;
/// then focus goes back to the field when the blur left it on `<body>`, so a
/// following `press Enter` still reaches it (#167).
const FILL_TRUSTED_TAIL_JS: &str = r#"function() {
    const el = this;
    try { el.blur(); } catch (e) {}
    try {
        const doc = el.ownerDocument;
        let ae = doc && doc.activeElement;
        while (ae && ae.shadowRoot && ae.shadowRoot.activeElement) ae = ae.shadowRoot.activeElement;
        if (!ae || ae === doc.body || ae === doc.documentElement) el.focus({ preventScroll: true });
    } catch (e) {}
    return true;
}"#;

async fn call_on(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    function_declaration: &str,
) -> Result<EvaluateResult, String> {
    client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: function_declaration.to_string(),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await
}

async fn read_value_of(client: &CdpClient, session_id: &str, object_id: &str) -> Option<String> {
    let twin = rich_editor_main_twin(client, session_id, object_id).await;
    let object_id = twin.as_deref().unwrap_or(object_id);
    let result = call_on(
        client,
        session_id,
        object_id,
        &read_editable_value_function(),
    )
    .await
    .ok()?;
    let data = result.result.value?;
    if !data.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    Some(data.get("value").and_then(Value::as_str)?.to_string())
}

/// The page-side half of `fill`. With `allow_trusted`, a text-like
/// `<input>`/`<textarea>` is only focused and selected and `'input-trusted'`
/// comes back, telling the caller to insert the text through CDP; without it,
/// the value goes in through the prototype setter and synthetic events.
fn fill_function(value: &str, allow_trusted: bool) -> String {
    // Emulate a real edit so framework-controlled inputs (React/Vue) and
    // site-side listeners actually see the change (issue #25): set the value
    // through the element's PROTOTYPE setter (which React's _valueTracker hooks),
    // then dispatch input → change → blur/focusout. Beyond plain inputs, detect
    // rich editors and use their own API/events (issue #41): CodeMirror 5 and
    // Monaco have a model that `.value`/`textContent` can't touch; ProseMirror /
    // contenteditable need `execCommand('insertText')` so beforeinput/input fire
    // (a raw `textContent =` corrupts PM's doc and skips React composers).
    // Returns the engine used so the caller can report it. `type <sel> <text>`
    // remains for sites that need per-keystroke events.
    format!(
        r#"function() {{
            let el = this;
            const v = {val};
            const monacoCandidates = {monaco_candidates};
            const monacoRoot = (el.closest && el.closest('.monaco-editor'))
                || (el.querySelector && el.querySelector('.monaco-editor'));

            // Monaco: only use its authoritative model API. The hidden
            // textarea.inputarea surfaced by the accessibility tree is an input
            // transport, not the model. Synthetic paste events on it are untrusted
            // and may be ignored while still looking successful (#138).
            if (monacoRoot) {{
                for (const api of monacoCandidates()) {{
                    try {{
                        const editors = api.getEditors ? api.getEditors() : [];
                        const editor = editors.find(candidate => {{
                            const node = candidate.getDomNode && candidate.getDomNode();
                            return node && (node === monacoRoot || node.contains(el));
                        }});
                        if (editor && editor.setValue && editor.getValue) {{
                            editor.setValue(v);
                            return 'monaco';
                        }}

                        const models = api.getModels ? api.getModels() : [];
                        const roots = document.querySelectorAll('.monaco-editor');
                        if (models.length === 1 && roots.length === 1
                            && models[0].setValue && models[0].getValue) {{
                            models[0].setValue(v);
                            return 'monaco';
                        }}
                    }} catch (e) {{}}
                }}
                return 'monaco-unsupported';
            }}

            // If the ref anchored a WRAPPER rather than the field itself (common when
            // a controlled input lives inside a shadow/portal and snapshot pinned the
            // host), retarget to the nested editable so the native setter lands on the
            // real input instead of no-op'ing on a div (#105.2).
            const editable = n => n && (n.tagName === 'INPUT' || n.tagName === 'TEXTAREA' || n.tagName === 'SELECT' || n.isContentEditable);
            if (!editable(el) && el.querySelector) {{
                const inner = el.querySelector('input, textarea, select, [contenteditable]');
                if (inner) el = inner;
            }}
            const tag = el.tagName;
            try {{ el.focus(); }} catch (e) {{}}
            const fire = (type, ctor) => el.dispatchEvent(new (ctor || Event)(type, {{ bubbles: true }}));

            // CodeMirror 5: a hidden <textarea> inside .CodeMirror with a live instance.
            const cm5 = el.closest && el.closest('.CodeMirror');
            if (cm5 && cm5.CodeMirror) {{ cm5.CodeMirror.setValue(v); return 'codemirror5'; }}

            // Ace: its hidden textarea.ace_text-input is an input transport;
            // text inserted there is added at the cursor, never replacing the
            // document (#745). `ace.edit()` leaves the editor on its container
            // as `env.editor`. Without it there is no model to write, and
            // `ace.edit(container)` would build a second editor, so refuse.
            // Only Ace's own input or container: a find/replace box inside
            // the editor is an ordinary input.
            const aceRoot = el.classList && (el.classList.contains('ace_text-input')
                || el.classList.contains('ace_editor')) ? el.closest('.ace_editor') : null;
            if (aceRoot) {{
                const ace = aceRoot.env && aceRoot.env.editor;
                if (ace && ace.setValue && ace.getValue) {{ ace.setValue(v, 1); return 'ace'; }}
                return 'ace-unsupported';
            }}

            if (tag === 'SELECT') {{ el.value = v; fire('input'); fire('change'); return 'select'; }}

            if (el.isContentEditable) {{
                // Rich React composers (DraftJS / Lexical / ProseMirror) only commit
                // an edit — and only flip their send button to enabled — from a
                // TRUSTED beforeinput/input. execCommand('insertText') fires UNtrusted
                // events: the text appears but the editor's model (and React's button
                // state) never updates, so e.g. X's "Post" / Reddit's submit stay
                // disabled. So here we just focus + select-all; the Rust caller follows
                // up with CDP Input.insertText (trusted), which replaces the selection
                // and fires the events these editors honor. Returns 'contenteditable'
                // to signal the caller to do the trusted insert.
                try {{
                    const sel = window.getSelection();
                    const range = document.createRange();
                    range.selectNodeContents(el);
                    sel.removeAllRanges();
                    sel.addRange(range);
                }} catch (e) {{}}
                return 'contenteditable';
            }}

            const rangeDateEngine = ({range_date_input}).call(el);
            if (rangeDateEngine) return {allow_trusted} ? rangeDateEngine : 'input-range-no-fallback';

            // A user's edit: select what is there so the caller's trusted
            // Input.insertText replaces it (issue #358). Read-only and disabled
            // fields take no typed input, so they keep the setter path below.
            const kind = tag === 'TEXTAREA' ? 'textarea' : String(el.type || 'text').toLowerCase();
            // Input.insertText goes to whatever has focus, so only take this
            // path when the focus call above actually left focus on the field;
            // a focus handler that moves it (a combobox popping a search box)
            // would otherwise receive the text.
            let deep = el.ownerDocument && el.ownerDocument.activeElement;
            while (deep && deep.shadowRoot && deep.shadowRoot.activeElement) deep = deep.shadowRoot.activeElement;
            if ({allow_trusted} && (tag === 'TEXTAREA' || {trusted_types}.includes(kind))
                && !el.readOnly && !el.disabled && deep === el) {{
                try {{ el.select(); }} catch (e) {{}}
                return 'input-trusted';
            }}

            const proto = tag === 'TEXTAREA' ? window.HTMLTextAreaElement.prototype
                                             : window.HTMLInputElement.prototype;
            const desc = Object.getOwnPropertyDescriptor(proto, 'value');
            const set = desc && desc.set ? (x) => desc.set.call(el, x) : (x) => {{ el.value = x; }};
            set('');                                   // reset the framework tracker
            fire('input', window.InputEvent || Event);
            set(v);                                    // native setter → React/Vue registers
            fire('input', window.InputEvent || Event);
            fire('change');
            try {{ el.blur(); }} catch (e) {{}}
            fire('focusout');                          // blur-triggered lookups/validation
            // ...then put focus BACK on the field. The blur above left
            // document.activeElement on <body>, so the very next `press Enter`
            // was dispatched at the document and the form never submitted —
            // while press still reported success (#167). Only restore when the
            // blur didn't hand focus to something else: a page that
            // deliberately advances focus on blur keeps its own target.
            // Resolve the DEEPEST active element from the document, not from
            // el's own root: a blur handler that moves focus into a *different*
            // shadow root leaves el's root empty, and restoring off that would
            // steal the focus the page just placed.
            try {{
                const doc = el.ownerDocument;
                let ae = doc && doc.activeElement;
                while (ae && ae.shadowRoot && ae.shadowRoot.activeElement) {{
                    ae = ae.shadowRoot.activeElement;
                }}
                if (!ae || ae === doc.body || ae === doc.documentElement) {{
                    el.focus({{ preventScroll: true }});
                }}
            }} catch (e) {{}}
            return 'input';
        }}"#,
        val = serde_json::to_string(value).unwrap_or_default(),
        monaco_candidates = MONACO_CANDIDATES_FUNCTION,
        allow_trusted = allow_trusted,
        trusted_types = TRUSTED_FILL_INPUT_TYPES,
        range_date_input = RANGE_DATE_INPUT_JS,
    )
}

/// The state of the control that would commit a field's form or dialog —
/// its Save / Submit / 保存 button — as seen from that field.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitControl {
    /// The button's accessible-ish name (text, `aria-label` or `value`).
    pub name: String,
    pub disabled: bool,
    /// Other required fields in the same container that are still empty. A
    /// Save that waits on those is disabled for a reason unrelated to the fill.
    pub other_empty_required: u64,
}

/// Find the field's form or dialog and its commit button. Returns `null` when
/// the field is in neither, or no button there looks like a commit.
const COMMIT_CONTROL_JS: &str = r#"function() {
    const field = this;
    const box = field.closest && field.closest('form, dialog, [role="dialog"], [role="alertdialog"], [aria-modal="true"]');
    if (!box) return null;
    const label = b => ((b.getAttribute('aria-label') || b.textContent || b.value || '') + '').replace(/\s+/g, ' ').trim();
    const commit = /^(save|submit|done|apply|update|confirm|post|send|publish|保存|提交|完成|确定|确认|应用|更新|发布|发送|送信|完了|登録)/i;
    const visible = b => { const r = b.getBoundingClientRect(); return r.width > 0 && r.height > 0; };
    const buttons = Array.from(box.querySelectorAll('button, input[type="submit"], [role="button"]')).filter(visible);
    const pick = buttons.find(b => (b.type === 'submit' && b.tagName !== 'BUTTON') || commit.test(label(b)))
        || buttons.find(b => b.getAttribute('type') === 'submit');
    if (!pick) return null;
    const disabled = !!((pick.matches && pick.matches(':disabled')) || pick.getAttribute('aria-disabled') === 'true');
    let otherEmpty = 0;
    for (const f of box.querySelectorAll('input, textarea, select, [contenteditable="true"]')) {
        if (f === field || !visible(f)) continue;
        const required = f.required || f.getAttribute('aria-required') === 'true';
        const value = f.isContentEditable ? f.textContent : f.value;
        if (required && !(value || '').trim()) otherEmpty++;
    }
    return { name: label(pick).slice(0, 80), disabled, otherEmptyRequired: otherEmpty };
}"#;

/// Read [`CommitControl`] for the field `selector_or_ref` names. `None` when
/// there is no such control or the probe fails — the diagnostic is
/// best-effort and must never fail the fill it annotates.
pub async fn commit_control_state(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Option<CommitControl> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await
    .ok()?;
    let result = call_on(client, &effective_session_id, &object_id, COMMIT_CONTROL_JS)
        .await
        .ok()?;
    let v = result.result.value?;
    Some(CommitControl {
        name: sanitize_descriptor(v.get("name")?.as_str()?),
        disabled: v.get("disabled")?.as_bool()?,
        other_empty_required: v.get("otherEmptyRequired")?.as_u64()?,
    })
}

/// The warning `fill` attaches when the field now holds the value but the
/// form's commit button did not react: disabled before, still disabled after,
/// with no other required field left empty to explain it. That is the
/// signature of a page whose own state never saw the edit (issue #358).
pub(crate) fn commit_control_warning(
    before: Option<&CommitControl>,
    after: Option<&CommitControl>,
) -> Option<String> {
    let (before, after) = (before?, after?);
    if !(before.disabled && after.disabled) || after.other_empty_required > 0 {
        return None;
    }
    Some(format!(
        "the field holds the value, but {:?} in the same form/dialog was disabled before the fill \
         and still is: the page did not react to the edit, so its own state may not hold the \
         value and saving will do nothing. Try `type --key-events`, and check the button again \
         with `snapshot` before clicking it",
        after.name
    ))
}

/// `fill` on an Ace editor whose instance the page did not leave on its
/// container. Typing into its textarea would add to the document, not replace
/// it (#745), so nothing is written.
const ACE_UNSUPPORTED: &str = "fill: this is an Ace code editor, and its editor instance \
    is not reachable from the page (no `env.editor` on the .ace_editor element), so nothing \
    was written: typing into it would add to the existing text instead of replacing it. Set \
    it with `eval` through an editor object the page already holds (its own variable for that \
    editor), calling `setValue(<json string>, 1)` on it. Do not call `ace.edit()` on the \
    container: without an existing instance it builds a second editor.";

/// Everything `fill` does after the page script ran: clipboard-free Monaco
/// model access when discoverable, an explicitly permitted clipboard fallback, the trusted
/// contenteditable insert, and the read-back. Successful
/// native contenteditable insertion preserves focus and does not fabricate
/// change/focusout events or overwrite a value rejected by the editor.
async fn finish_fill(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    value: &str,
    engine: &mut String,
) -> Result<Option<String>, String> {
    let effective_session_id = session_id.to_string();
    let object_id = object_id.to_string();
    if engine.as_str() == "monaco-unsupported" {
        if super::monaco_model::access(client, session_id, &object_id, Some(value))
            .await?
            .is_some()
        {
            *engine = "monaco-native".into();
            return Ok(None);
        }
        *engine =
            fill_monaco_via_clipboard(client, &effective_session_id, &object_id, value).await?;
        return Ok(None);
    }
    if engine.as_str() == "ace-unsupported" {
        return Err(ACE_UNSUPPORTED.to_string());
    }

    // Contenteditable rich editors (DraftJS / Lexical / ProseMirror): the JS above
    // only focused + selected-all. Do the actual edit through CDP so the events are
    // TRUSTED — that is what flips X's "Post" / Reddit's submit out of the disabled
    // state (execCommand's untrusted events don't). Input.insertText replaces the
    // selected (all) content; an empty value replaces the selection with nothing,
    // i.e. clears the field (verified: fill replaces, and fill "" clears).
    if engine.as_str() == "contenteditable" {
        // Trusted insert replaces the (all-)selected content. An empty value
        // replaces the selection with nothing, i.e. clears the field.
        let inserted = client
            .send_command_typed::<_, Value>(
                "Input.insertText",
                &InsertTextParams {
                    text: value.to_string(),
                },
                Some(&effective_session_id),
            )
            .await
            .map(|_| ());

        match inserted {
            Ok(()) => {
                // Chrome already delivered the edit's native events. Keep the
                // composer focused: fabricating focusout both exposed synthetic
                // input and told the page focus had moved when it had not (#729).
                // Verify directly rather than entering the generic refocus-reset
                // retry below: contenteditable did not blur/refocus, and replacing
                // its DOM on an empty read would bypass the editor's own model.
                let actual = verify_fill_value(
                    client,
                    &effective_session_id,
                    &object_id,
                    value,
                    engine.as_str(),
                )
                .await?;
                return Ok(reformatted_warning(value, &actual, engine.as_str()));
            }
            Err(_) => {
                // CDP insert unavailable (rare: some Electron webviews). Fall back to
                // the old untrusted execCommand path so the field still fills.
                let fallback_js = format!(
                    r#"function() {{
                        const el = this; const v = {val};
                        let ok = false;
                        try {{ ok = document.execCommand('insertText', false, v); }} catch (e) {{}}
                        if (!ok) {{ el.textContent = v; el.dispatchEvent(new (window.InputEvent || Event)('input', {{ bubbles: true }})); }}
                        el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                        return ok ? 'contenteditable' : 'contenteditable-fallback';
                    }}"#,
                    val = serde_json::to_string(value).unwrap_or_default()
                );
                let fb: EvaluateResult = client
                    .send_command_typed(
                        "Runtime.callFunctionOn",
                        &CallFunctionOnParams {
                            function_declaration: fallback_js,
                            object_id: Some(object_id.clone()),
                            arguments: None,
                            return_by_value: Some(true),
                            await_promise: Some(false),
                        },
                        Some(&effective_session_id),
                    )
                    .await?;
                *engine = fb
                    .result
                    .value
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_else(|| "contenteditable-fallback".to_string());
            }
        }
    }

    // A control whose `onFocus` resets its own state wipes what we just wrote.
    // The fill path deliberately blurs (so blur-triggered validation and
    // lookups run) and then restores focus (#167) — and that restore is what
    // re-fires `onFocus`. On a hand-rolled combobox that clears its query on
    // focus, the value is gone by the time we read it back (issue #280).
    //
    // So: one re-apply, without touching focus, and then the SAME verification.
    // Nothing is reported as filled that the field does not actually hold.
    match verify_fill_value(
        client,
        &effective_session_id,
        &object_id,
        value,
        engine.as_str(),
    )
    .await
    {
        Ok(actual) => Ok(reformatted_warning(value, &actual, engine.as_str())),
        Err(first) => {
            // The re-apply writes the DOM directly, which would bypass (and
            // break) an Ace editor's model.
            if engine.as_str() == "ace" {
                return Err(first);
            }
            if !value.is_empty() && first.contains("read back an empty value") {
                let reapplied = reapply_value_without_focus_change(
                    client,
                    &effective_session_id,
                    &object_id,
                    value,
                )
                .await
                .is_ok();
                if !reapplied {
                    return Err(first);
                }
                let actual = verify_fill_value(
                    client,
                    &effective_session_id,
                    &object_id,
                    value,
                    engine.as_str(),
                )
                .await?;
                // Say which path produced the value: a control that needed this is
                // one whose focus handler fights writes, and the caller may need to
                // know that before pressing Enter into it.
                *engine = format!("{engine}+refocus-reset");
                return Ok(reformatted_warning(value, &actual, engine.as_str()));
            }
            Err(first)
        }
    }
}

/// Write the value once more with the native setter, firing `input`/`change`
/// and leaving focus exactly where it is.
///
/// Deliberately no blur and no focus restore: those already ran once, and
/// repeating them is what erased the value in the first place.
async fn reapply_value_without_focus_change(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    value: &str,
) -> Result<(), String> {
    let js = format!(
        r#"function() {{
            const el = this;
            const v = {v};
            const tag = el.tagName;
            if (tag !== 'INPUT' && tag !== 'TEXTAREA') {{
                el.textContent = v;
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                return true;
            }}
            const proto = tag === 'TEXTAREA' ? window.HTMLTextAreaElement.prototype
                                             : window.HTMLInputElement.prototype;
            const desc = Object.getOwnPropertyDescriptor(proto, 'value');
            if (desc && desc.set) {{ desc.set.call(el, v); }} else {{ el.value = v; }}
            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return true;
        }}"#,
        v = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string()),
    );
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js,
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await
        .map_err(|e| e.to_string())?;
    if let Some(ex) = result.exception_details {
        return Err(ex.text);
    }
    Ok(())
}

/// Independent Blob-backed clipboard items live in a private remote-object
/// closure; browser-backed items may expire after staging. Restore success is
/// verified by reading the saved formats back. Normal
/// returns finish/release it; a page-side lease handles abandoned commands while
/// the document survives. Context loss can prevent restoration. The Clipboard
/// API has no atomic compare/write: concurrent writes remain a documented limit.
async fn monaco_clipboard_call(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    function: String,
) -> Result<Value, String> {
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: function,
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(true),
            },
            Some(session_id),
        )
        .await?;
    if let Some(ex) = result.exception_details {
        return Err(format!("Monaco clipboard transaction failed: {}", ex.text));
    }
    Ok(result.result.value.unwrap_or(Value::Null))
}

async fn begin_monaco_clipboard(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    value: Option<&str>,
) -> Result<String, String> {
    require_monaco_clipboard_permission()?;
    // Obtain the handle before backup, staging or focus can fail. A setup
    // exception therefore still has a reachable finish method.
    let created: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: include_str!("monaco_clipboard.js").to_string(),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(false),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;
    if let Some(ex) = created.exception_details {
        return Err(format!("Monaco clipboard setup failed: {}", ex.text));
    }
    let id = created
        .result
        .object_id
        .ok_or("Monaco clipboard setup returned no handle")?;
    let prepared = monaco_clipboard_call(
        client,
        session_id,
        &id,
        format!(
            "function() {{ return this.start({}); }}",
            serde_json::to_string(&value).unwrap()
        ),
    )
    .await;
    let error = match prepared {
        Ok(data) if data.get("ok").and_then(Value::as_bool) == Some(true) => return Ok(id),
        Ok(data) => data
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("setup failed")
            .to_string(),
        Err(error) => error,
    };
    let cleanup = finish_monaco_clipboard(client, session_id, &id).await;
    Err(match cleanup {
        Ok(()) => format!("Monaco clipboard setup failed: {error}"),
        Err(cleanup) => format!("Monaco clipboard setup failed: {error}; {cleanup}"),
    })
}

async fn finish_monaco_clipboard(
    client: &CdpClient,
    session_id: &str,
    id: &str,
) -> Result<(), String> {
    let restored = monaco_clipboard_call(
        client,
        session_id,
        id,
        "function() { return this.finish(); }".to_string(),
    )
    .await;
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(json!({"objectId": id})),
            Some(session_id),
        )
        .await;
    let data = restored?;
    if data.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    Err(format!(
        "Monaco clipboard cleanup failed: {}",
        data.get("error")
            .and_then(Value::as_str)
            .unwrap_or("restoration could not be verified")
    ))
}

fn combine_monaco_result<T>(
    operation: Result<T, String>,
    cleanup: Result<(), String>,
) -> Result<T, String> {
    match (operation, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(operation), Err(cleanup)) => Err(format!("{operation}; {cleanup}")),
    }
}

async fn fill_monaco_via_clipboard(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    expected: &str,
) -> Result<String, String> {
    let transaction_id =
        begin_monaco_clipboard(client, session_id, object_id, Some(expected)).await?;
    let modifier = if cfg!(target_os = "macos") { 4 } else { 2 };
    let operation = async {
        monaco_editor_command(
            client,
            session_id,
            &transaction_id,
            "a",
            modifier,
            "selectAll",
        )
        .await?;
        monaco_editor_command(client, session_id, &transaction_id, "v", modifier, "paste").await?;
        wait_for_paint_settled(client, session_id).await;

        let paste_check: EvaluateResult = client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: "function() { return this.check(\"paste\"); }"
                        .to_string(),
                    object_id: Some(transaction_id.clone()),
                    arguments: None,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await?;
        let paste = paste_check.result.value.unwrap_or(Value::Null);
        if !paste
            .get("trusted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || !paste
                .get("prevented")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            return Err(format!(
                "Monaco clipboard paste was not handled as a trusted editor operation \
                 (trusted={}, prevented={})",
                paste
                    .get("trusted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                paste
                    .get("prevented")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            ));
        }

        monaco_editor_command(
            client,
            session_id,
            &transaction_id,
            "a",
            modifier,
            "selectAll",
        )
        .await?;
        monaco_editor_command(client, session_id, &transaction_id, "c", modifier, "copy").await?;

        let copy_check: EvaluateResult = client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: "function() { return this.check(\"copy\"); }".to_string(),
                    object_id: Some(transaction_id.clone()),
                    arguments: None,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await?;
        let copy = copy_check.result.value.unwrap_or(Value::Null);
        if !copy
            .get("trusted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || !copy
                .get("prevented")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            return Err(
                "Monaco clipboard readback was not produced by the editor model".to_string(),
            );
        }

        let actual = copy.get("text").and_then(Value::as_str).unwrap_or("");
        let normalized_expected = expected.replace("\r\n", "\n");
        let normalized_actual = actual.replace("\r\n", "\n");
        if normalized_actual != normalized_expected {
            let detail = if actual.is_empty() && !expected.is_empty() {
                "read back an empty value".to_string()
            } else {
                format!(
                    "read back {} characters after writing {}",
                    actual.chars().count(),
                    expected.chars().count()
                )
            };
            return Err(format!(
                "fill verification failed for monaco-clipboard: {detail}"
            ));
        }

        Ok(())
    }
    .await;

    let cleanup = finish_monaco_clipboard(client, session_id, &transaction_id).await;
    combine_monaco_result(operation, cleanup)?;
    Ok("monaco-clipboard".to_string())
}

/// Prefer a public API recovered from module scopes before using the shared
/// clipboard. Without an exact API, clipboard access requires this command's
/// explicit permission. A discovered model's errors never fall through to another edit.
pub(crate) async fn read_hidden_monaco(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
) -> Result<String, String> {
    if let Some(value) = super::monaco_model::access(client, session_id, object_id, None).await? {
        return Ok(value);
    }
    read_monaco_via_clipboard(client, session_id, object_id).await
}

pub(crate) async fn read_monaco_via_clipboard(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
) -> Result<String, String> {
    let transaction_id = begin_monaco_clipboard(client, session_id, object_id, None).await?;
    let modifier = if cfg!(target_os = "macos") { 4 } else { 2 };
    let operation = async {
        monaco_editor_command(
            client,
            session_id,
            &transaction_id,
            "a",
            modifier,
            "selectAll",
        )
        .await?;
        monaco_editor_command(client, session_id, &transaction_id, "c", modifier, "copy").await?;

        let copy_check: EvaluateResult = client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: "function() { return this.check(\"copy\"); }".to_string(),
                    object_id: Some(transaction_id.clone()),
                    arguments: None,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await?;
        let copy = copy_check.result.value.unwrap_or(Value::Null);
        if !copy
            .get("trusted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || !copy
                .get("prevented")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            return Err(
                "Monaco clipboard readback was not produced by the editor model".to_string(),
            );
        }

        Ok(copy
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace("\r\n", "\n"))
    }
    .await;

    let cleanup = finish_monaco_clipboard(client, session_id, &transaction_id).await;
    combine_monaco_result(operation, cleanup)
}

/// Renew the cleanup lease immediately before input. An already-expired
/// transaction must never paste from a clipboard it may already have restored.
async fn monaco_editor_command(
    client: &CdpClient,
    session_id: &str,
    transaction_id: &str,
    key: &str,
    modifiers: i32,
    command: &str,
) -> Result<(), String> {
    let active = monaco_clipboard_call(
        client,
        session_id,
        transaction_id,
        "function() { return this.active(); }".to_string(),
    )
    .await?;
    if active.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!(
            "Monaco clipboard transaction refused input: {}; inspect the editor before retrying",
            active
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("transaction is no longer active")
        ));
    }
    dispatch_editor_command(client, session_id, key, modifiers, command).await
}

async fn dispatch_editor_command(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    modifiers: i32,
    command: &str,
) -> Result<(), String> {
    let (key_name, code, key_code) = named_key_info(key);
    client
        .send_command(
            "Input.dispatchKeyEvent",
            Some(serde_json::json!({
                "type": "keyDown",
                "key": key_name,
                "code": code,
                "windowsVirtualKeyCode": key_code,
                "nativeVirtualKeyCode": key_code,
                "modifiers": modifiers,
                "commands": [command],
            })),
            Some(session_id),
        )
        .await?;
    client
        .send_command(
            "Input.dispatchKeyEvent",
            Some(serde_json::json!({
                "type": "keyUp",
                "key": key_name,
                "code": code,
                "windowsVirtualKeyCode": key_code,
                "nativeVirtualKeyCode": key_code,
                "modifiers": modifiers,
            })),
            Some(session_id),
        )
        .await?;
    Ok(())
}

async fn verify_fill_value(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    expected: &str,
    engine: &str,
) -> Result<String, String> {
    // Let framework-controlled inputs and editor models finish their synchronous
    // update plus the next paint before reading the authoritative value back.
    wait_for_paint_settled(client, session_id).await;
    let twin = rich_editor_main_twin(client, session_id, object_id).await;
    let object_id = twin.as_deref().unwrap_or(object_id);

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: read_editable_value_function(),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;

    if let Some(ex) = result.exception_details {
        return Err(format!(
            "fill verification failed for {engine}: {}",
            ex.text
        ));
    }

    let data = result.result.value.unwrap_or(Value::Null);
    if !data.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let reason = data
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the edited value could not be read back");
        return Err(format!("fill verification failed for {engine}: {reason}"));
    }

    let actual = data
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("fill verification failed for {engine}: no text was read back"))?;

    // HTML text controls normalize CRLF to LF. Compare that standardized form
    // while preserving every other byte, including leading spaces in YAML.
    if !fill_values_match(expected, actual, engine) {
        // Card numbers, CVCs and passwords stay out of the error text (#372).
        let detail = if actual.is_empty() && !expected.is_empty() {
            // Keep this marker: `finish_fill` keys its refocus-reset recovery
            // on it. It carries no value.
            format!(
                "read back an empty value after writing (value hidden). {READBACK_MISMATCH_ADVICE}"
            )
        } else if Box::pin(super::sensitive::is_sensitive_object(
            client, session_id, object_id,
        ))
        .await
        {
            format!(
                "the field holds {} chars after writing {} (values hidden: card / password field). {READBACK_MISMATCH_ADVICE}",
                actual.chars().count(),
                expected.chars().count()
            )
        } else {
            fill_mismatch_detail(expected, actual)
        };
        return Err(format!("fill verification failed for {engine}: {detail}"));
    }

    Ok(actual.to_string())
}

/// Whether `actual` is `expected` as a formatting input shows it: the same
/// characters once spaces and the usual separators are dropped. Stripe turns
/// an expiry `1234` into `12 / 34` and a card number into groups of four
/// (#374); the value took, the field only displays it differently.
///
/// Single-line inputs only, and only when the page ADDED separators: a field
/// that lost characters (YAML indentation, a newline in an editor) is still a
/// failed fill.
fn same_after_formatting(expected: &str, actual: &str, engine: &str) -> bool {
    // Single-line only, on both sides: a newline the page inserted is a
    // change to the content, not formatting.
    if !engine.starts_with("input")
        || expected.contains(['\n', '\r'])
        || actual.contains(['\n', '\r'])
        || expected.is_empty()
    {
        return false;
    }
    let is_sep = |c: char| c.is_whitespace() || matches!(c, '/' | '-' | '.' | '(' | ')');
    // Every requested character must still be there, in order; the only
    // extra characters allowed are separators the page inserted. A dropped
    // sign or decimal point cannot be made up for by an added space.
    let mut want = expected.chars().peekable();
    for c in actual.chars() {
        if want.peek() == Some(&c) {
            want.next();
        } else if !is_sep(c) {
            return false;
        }
    }
    want.peek().is_none()
}

/// The synthetic-write note plus a reformatting note, when there is one.
fn join_warnings(main: String, extra: Option<String>) -> String {
    match extra {
        Some(e) => format!("{main}. Also: {e}"),
        None => main,
    }
}

/// A note for a fill the page reformatted, without echoing either value.
fn reformatted_warning(expected: &str, actual: &str, engine: &str) -> Option<String> {
    (expected.replace("\r\n", "\n") != actual.replace("\r\n", "\n")).then(|| {
        if engine.starts_with("contenteditable") {
            // Douyin's editor ends every line with U+200B and wraps a topic
            // in NBSPs: the words took, the markup around them is the editor's.
            return format!(
                "the editor formatted the text ({} chars written, it holds {}: invisible \
                 characters, spacing or line breaks of its own); compared as visible text",
                expected.chars().count(),
                actual.chars().count()
            );
        }
        format!(
            "the page reformatted the value ({} chars written, the field shows {}); \
             compared ignoring spaces and separators",
            expected.chars().count(),
            actual.chars().count()
        )
    })
}

const READBACK_MISMATCH_ADVICE: &str = "Inspect the field before retrying or changing the text; readback alone does not establish whether the page rejected it";

/// Describe the requested text and the observed readback without inferring
/// why they differ. Rich editors can retain characters in inline elements
/// that their plain-text readback omits.
pub(crate) fn fill_mismatch_detail(expected: &str, actual: &str) -> String {
    let detail = if actual.is_empty() && !expected.is_empty() {
        format!(
            "read back an empty value after writing {}",
            quote_short(expected)
        )
    } else {
        format!(
            "read back {} ({} chars) after writing {} ({} chars)",
            quote_short(actual),
            actual.chars().count(),
            quote_short(expected),
            expected.chars().count()
        )
    };
    format!("{detail}. {READBACK_MISMATCH_ADVICE}")
}

fn quote_short(s: &str) -> String {
    const MAX: usize = 60;
    if s.chars().count() <= MAX {
        format!("{s:?}")
    } else {
        let head: String = s.chars().take(MAX).collect();
        format!("{:?}…", head)
    }
}

/// How long `type` waits before reading the field a second time. A form that
/// is still hydrating right after load re-renders its inputs from state and
/// wipes what was just typed; the first read, one paint later, still shows the
/// text (zhihu.com/signin, #355).
const TYPE_REREAD_DELAY_MS: u64 = 250;

/// Verify a `type` against the field it targeted, filling `readBack` (and a
/// soft `warning`) into `out`. Silent when the value can't be read
/// (non-editable target, probe failure). `type` appends, so "holds what was
/// typed" is containment, not equality.
///
/// `before` is the field's value before typing (`Some("")` when the field was
/// cleared first). For ordinary text, a mismatch with empty or unchanged
/// readback is an error rather than a warning (#355). Other mismatches remain
/// warnings (#203). These checks describe text readback only: inline elements
/// can retain content that the probe omits, so neither outcome proves rejection.
#[allow(clippy::too_many_arguments)]
pub async fn verify_type_read_back(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    typed: &str,
    before: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
    out: &mut Value,
) -> Result<(), String> {
    if typed.trim().is_empty() {
        return Ok(());
    }
    let Some(first) = read_editable_value(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await
    else {
        return Ok(());
    };
    let first_held = type_read_back_warning(typed, &first).is_none();
    let actual = if first_held {
        tokio::time::sleep(std::time::Duration::from_millis(TYPE_REREAD_DELAY_MS)).await;
        read_editable_value(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await
        .unwrap_or_else(|| first.clone())
    } else {
        first.clone()
    };
    out["readBack"] = json!(actual);

    let Some(warning) = type_read_back_warning(typed, &actual) else {
        return Ok(());
    };
    if type_left_field_unchanged(typed, before, &actual) {
        let focus = active_element_descriptor(client, session_id).await;
        return Err(type_not_kept_error(
            selector_or_ref,
            typed,
            &actual,
            first_held,
            focus.as_deref(),
        ));
    }
    out["warning"] = json!(warning);
    Ok(())
}

/// True when the field holds exactly what it held before `type` ran (or is
/// empty). This does not prove that input was lost: inline elements may be
/// omitted from text readback. Text carrying Enter/Tab is
/// exempt: those keys can legitimately submit a form or move focus, and a
/// field that clears on submit is not a failure.
pub(crate) fn type_left_field_unchanged(typed: &str, before: Option<&str>, actual: &str) -> bool {
    if typed.contains(['\n', '\r', '\t']) {
        return false;
    }
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let a = norm(actual);
    a.is_empty() || before.is_some_and(|b| norm(b) == a)
}

/// Describe a failed text readback without claiming input was lost or unchanged.
/// Values stay hidden, including when a password field clears itself. Focus and
/// delayed-read observations are evidence, not a diagnosis of the editor.
pub(crate) fn type_not_kept_error(
    selector_or_ref: &str,
    typed: &str,
    actual: &str,
    appeared_then_cleared: bool,
    focus: Option<&str>,
) -> String {
    let what = if actual.is_empty() {
        format!(
            "read back an empty value after typing {} chars (value hidden)",
            typed.chars().count()
        )
    } else {
        format!(
            "read back a value of {} chars after typing {} chars (values hidden)",
            actual.chars().count(),
            typed.chars().count()
        )
    };
    let observation = if appeared_then_cleared {
        " The first readback contained the typed text; the later readback did not.".to_string()
    } else {
        match focus {
            Some("none") => " No focused element was observed after typing.".to_string(),
            Some(f) => format!(" Keyboard focus was observed on <{f}> after typing."),
            None => String::new(),
        }
    };
    format!(
        "type verification failed for {selector_or_ref}: {what}.{observation} {READBACK_MISMATCH_ADVICE}"
    )
}

/// The field's current value as `get value` would report it (input/textarea/
/// select value, contenteditable text, Monaco/CodeMirror model). `None` when the
/// target is not editable or cannot be resolved.
pub async fn read_editable_value(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Option<String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await
    .ok()?;
    wait_for_paint_settled(client, &effective_session_id).await;
    let object_id = rich_editor_main_twin(client, &effective_session_id, &object_id)
        .await
        .unwrap_or(object_id);
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: read_editable_value_function(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await
        .ok()?;
    if result.exception_details.is_some() {
        return None;
    }
    let data = result.result.value?;
    if !data.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    Some(data.get("value").and_then(Value::as_str)?.to_string())
}

/// The warning `type` attaches when the field does not hold what was typed.
/// Whitespace is normalized (textarea/contenteditable read-backs fold it), and
/// a CRLF/LF difference never counts.
pub(crate) fn type_read_back_warning(typed: &str, actual: &str) -> Option<String> {
    // Zero-width characters are dropped too: rich editors put U+200B around
    // the nodes they convert a typed `#topic ` into, which split the typed
    // words apart in the read-back although every one of them is there.
    let norm = |s: &str| super::element::visible_text(s);
    let t = norm(typed);
    let a = norm(actual);
    if t.is_empty() || a.contains(&t) {
        return None;
    }
    Some(format!(
        "the text readback does not contain what was typed: {}",
        fill_mismatch_detail(typed, actual)
    ))
}

fn fill_values_match(expected: &str, actual: &str, engine: &str) -> bool {
    let normalized_expected = expected.replace("\r\n", "\n");
    let normalized_actual = actual.replace("\r\n", "\n");
    if engine.starts_with("contenteditable") {
        // Rich editors may render text as nested blocks, and innerText follows
        // layout whitespace rules. Validate the same non-whitespace content and
        // ordering without rejecting a successful edit over cosmetic line breaks.
        // Zero-width characters are not whitespace to Rust, so an editor that
        // pads each line with U+200B glued it to the last word and failed a
        // write that took (Douyin's description editor).
        super::element::visible_text(&normalized_actual)
            == super::element::visible_text(&normalized_expected)
    } else {
        normalized_actual == normalized_expected
            || same_after_formatting(&normalized_expected, &normalized_actual, engine)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn type_text(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    text: &str,
    clear: bool,
    delay_ms: Option<u64>,
    iframe_sessions: &HashMap<String, String>,
    key_events: bool,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    // Focus
    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { this.focus(); }".to_string(),
                object_id: Some(object_id.clone()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    if clear {
        // Clear the way a user does — select everything, then a trusted Delete
        // — so a page that ignores synthetic input sees the field emptied
        // (issue #358). Only when that leaves text behind (no selection API on
        // this control) fall back to the value setter.
        let selected = call_on(
            client,
            &effective_session_id,
            &object_id,
            r#"function() {
                try {
                    if (typeof this.select === 'function') { this.select(); return true; }
                    if (this.isContentEditable) {
                        const r = document.createRange();
                        r.selectNodeContents(this);
                        const s = window.getSelection();
                        s.removeAllRanges();
                        s.addRange(r);
                        return true;
                    }
                } catch (e) {}
                return false;
            }"#,
        )
        .await?
        .result
        .value
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
        if selected {
            press_key(client, session_id, "Delete").await?;
        }
        let left = read_value_of(client, &effective_session_id, &object_id).await;
        if left.as_deref().is_some_and(|v| !v.is_empty()) {
            call_on(
                client,
                &effective_session_id,
                &object_id,
                r#"function() {
                    this.value = '';
                    this.dispatchEvent(new Event('input', { bubbles: true }));
                }"#,
            )
            .await?;
        }
    }

    type_text_into_active_context(client, session_id, text, delay_ms, key_events).await
}

pub async fn type_text_into_active_context(
    client: &CdpClient,
    session_id: &str,
    text: &str,
    delay_ms: Option<u64>,
    key_events: bool,
) -> Result<(), String> {
    // Typing with key events goes the way a person types: ASCII as key
    // presses, other text (Chinese, emoji) through an IME composition, a few
    // characters per commit.
    if key_events && !text.is_ascii() {
        for (run, ascii) in split_ascii_runs(text) {
            if ascii {
                type_chars(client, session_id, &run, delay_ms, true).await?;
            } else {
                for chunk in ime_chunks(&run, humanize::next_seed()) {
                    ime_commit(client, session_id, &chunk).await?;
                }
            }
        }
        return Ok(());
    }
    type_chars(client, session_id, text, delay_ms, key_events).await
}

/// Split text into runs of ASCII and non-ASCII characters, in order.
pub fn split_ascii_runs(text: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for ch in text.chars() {
        let ascii = ch.is_ascii();
        match out.last_mut() {
            Some((run, a)) if *a == ascii => run.push(ch),
            _ => out.push((ch.to_string(), ascii)),
        }
    }
    out
}

/// One IME commit the way an input method sends it: a key press the page
/// sees as `Process` (keyCode 229) per composition step, the composition
/// growing (compositionstart / compositionupdate), then the commit
/// (compositionend, insertFromComposition-style input), after a pause that
/// grows with the chunk while the candidate is picked.
pub async fn ime_commit(client: &CdpClient, session_id: &str, chunk: &str) -> Result<(), String> {
    let chars: Vec<char> = chunk.chars().collect();
    for i in 1..=chars.len() {
        let partial: String = chars[..i].iter().collect();
        let mut dwell = std::time::Duration::ZERO;
        for kind in ["rawKeyDown", "keyUp"] {
            if kind == "keyUp" {
                dwell = hold_key().await;
            }
            client
                .send_command(
                    "Input.dispatchKeyEvent",
                    Some(json!({
                        "type": kind,
                        "key": "Process",
                        "code": "",
                        "windowsVirtualKeyCode": 229,
                        "nativeVirtualKeyCode": 229,
                    })),
                    Some(session_id),
                )
                .await?;
        }
        let n = partial.chars().count() as i64;
        client
            .send_command(
                "Input.imeSetComposition",
                Some(json!({ "text": partial, "selectionStart": n, "selectionEnd": n })),
                Some(session_id),
            )
            .await?;
        tokio::time::sleep(pause_ms(90, 220).saturating_sub(dwell)).await;
    }
    let n = chars.len() as u64;
    tokio::time::sleep(pause_ms(120 + 60 * n, 260 + 120 * n)).await;
    client
        .send_command(
            "Input.insertText",
            Some(json!({ "text": chunk })),
            Some(session_id),
        )
        .await?;
    Ok(())
}

/// Split non-ASCII text into IME-sized commits of 1-4 characters; whitespace
/// and punctuation end a commit.
pub fn ime_chunks(run: &str, seed: u64) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut s = seed;
    let mut want = 1 + (s % 4) as usize;
    for ch in run.chars() {
        cur.push(ch);
        if !ch.is_alphanumeric() || cur.chars().count() >= want {
            out.push(std::mem::take(&mut cur));
            s = s.rotate_left(13) ^ 0x9E37_79B9;
            want = 1 + (s % 4) as usize;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn pause_ms(lo: u64, hi: u64) -> std::time::Duration {
    std::time::Duration::from_millis(lo + humanize::next_seed() % (hi - lo + 1))
}

/// Hold the key that just went down for a humanized dwell before its keyUp
/// (zero at HumanizeLevel::Off), and return how long it was held.
async fn hold_key() -> std::time::Duration {
    let dwell = humanize::key_dwell(humanize::active_level(), humanize::next_seed());
    if !dwell.is_zero() {
        tokio::time::sleep(dwell).await;
    }
    dwell
}

async fn type_chars(
    client: &CdpClient,
    session_id: &str,
    text: &str,
    delay_ms: Option<u64>,
    key_events: bool,
) -> Result<(), String> {
    // Per-character timing: an explicit `delay_ms` wins (caller asked for a
    // fixed cadence); otherwise fall back to humanize — variable, human-like
    // inter-keystroke gaps at Fast/Human, all-zero (instant) at Off.
    let chars: Vec<char> = text.chars().collect();
    let cadence: Vec<std::time::Duration> = match delay_ms {
        Some(d) => vec![std::time::Duration::from_millis(d); chars.len()],
        None => {
            humanize::keystroke_delays(chars.len(), humanize::active_level(), humanize::next_seed())
        }
    };

    for (i, ch) in chars.into_iter().enumerate() {
        // How long this character's key was held; it comes out of the gap
        // that follows so the cadence stays the same.
        let mut dwell = std::time::Duration::ZERO;
        if matches!(ch, '\n' | '\r' | '\t') {
            let (key, code, key_code) = char_to_key_info(ch);
            let text_str = key_text(&key);
            client
                .send_command_typed::<_, Value>(
                    "Input.dispatchKeyEvent",
                    &DispatchKeyEventParams {
                        event_type: "keyDown".to_string(),
                        key: Some(key.clone()),
                        code: Some(code.clone()),
                        text: text_str.clone(),
                        unmodified_text: text_str,
                        windows_virtual_key_code: Some(key_code),
                        native_virtual_key_code: Some(key_code),
                        modifiers: None,
                    },
                    Some(session_id),
                )
                .await?;
            dwell = hold_key().await;

            client
                .send_command_typed::<_, Value>(
                    "Input.dispatchKeyEvent",
                    &DispatchKeyEventParams {
                        event_type: "keyUp".to_string(),
                        key: Some(key),
                        code: Some(code),
                        text: None,
                        unmodified_text: None,
                        windows_virtual_key_code: Some(key_code),
                        native_virtual_key_code: Some(key_code),
                        modifiers: None,
                    },
                    Some(session_id),
                )
                .await?;
        } else if key_events {
            // Real keystrokes (keyDown+keyUp carrying `text`) for autocomplete /
            // combobox widgets that only react to key events and ignore the
            // `input` that `Input.insertText` fires — e.g. Google's address
            // postal-code → city/prefecture lookup (issue #36 / #4). The keyDown's
            // `text` still inserts the character, so the field also fills.
            let (key, code, key_code) = char_to_key_info(ch);
            let s = ch.to_string();
            // Capitals and shifted symbols come with Shift held, as from a
            // keyboard: a "#" keydown with shiftKey false is a tell.
            let shift = needs_shift(ch);
            let modifiers = shift.then_some(8);
            if shift {
                shift_key(client, session_id, true).await?;
                // A finger reaches for the key after Shift is down: not 3 ms
                // later, which is what back-to-back events give.
                shift_gap(humanize::active_level(), 45, 130).await;
            }
            client
                .send_command_typed::<_, Value>(
                    "Input.dispatchKeyEvent",
                    &DispatchKeyEventParams {
                        event_type: "keyDown".to_string(),
                        key: Some(key.clone()),
                        code: Some(code.clone()),
                        text: Some(s.clone()),
                        unmodified_text: Some(s),
                        windows_virtual_key_code: Some(key_code),
                        native_virtual_key_code: Some(key_code),
                        modifiers,
                    },
                    Some(session_id),
                )
                .await?;
            dwell = hold_key().await;
            client
                .send_command_typed::<_, Value>(
                    "Input.dispatchKeyEvent",
                    &DispatchKeyEventParams {
                        event_type: "keyUp".to_string(),
                        key: Some(key),
                        code: Some(code),
                        text: None,
                        unmodified_text: None,
                        windows_virtual_key_code: Some(key_code),
                        native_virtual_key_code: Some(key_code),
                        modifiers,
                    },
                    Some(session_id),
                )
                .await?;
            if shift {
                shift_gap(humanize::active_level(), 15, 70).await;
                shift_key(client, session_id, false).await?;
            }
        } else {
            // VS Code/Electron webviews reject repeated dispatchKeyEvent calls
            // carrying printable `text`. Insert printable characters directly
            // and reserve key events for controls like Enter and Tab.
            client
                .send_command_typed::<_, Value>(
                    "Input.insertText",
                    &InsertTextParams {
                        text: ch.to_string(),
                    },
                    Some(session_id),
                )
                .await?;
        }

        let gap = humanize::flight_after_dwell(
            cadence[i],
            dwell,
            humanize::active_level(),
            humanize::next_seed(),
        );
        if !gap.is_zero() {
            tokio::time::sleep(gap).await;
        }
    }

    Ok(())
}

/// Commit the value just typed into an async-autocomplete / tag widget by pressing
/// Enter (issue #50: juejin's 「添加标签」 input). Such widgets query their suggestion
/// list off the per-character key events `type --key-events` fires, but the
/// dropdown lands a tick later — so we let the page settle (RAF + microtask) so the
/// candidate is mounted/highlighted before the Enter, which the widget reads as
/// "accept the current candidate". Used by `type --enter`, which forces key-events
/// typing on (a bulk insertText never triggers the dropdown Enter would commit).
pub async fn commit_with_enter(client: &CdpClient, session_id: &str) -> Result<(), String> {
    wait_for_paint_settled(client, session_id).await;
    press_key(client, session_id, "enter").await?;
    wait_for_paint_settled(client, session_id).await;
    Ok(())
}

/// The CDP modifier bit for the platform's command key: Meta (Cmd) on macOS,
/// Control elsewhere.
pub fn platform_command_modifier() -> i32 {
    if cfg!(target_os = "macos") {
        4
    } else {
        2
    }
}

/// Is this chord the platform's select-all — Cmd+A on macOS, Ctrl+A elsewhere,
/// with no other modifier held?
///
/// Deliberately exact. Ctrl+A on macOS is not select-all (it moves to the start
/// of the line in a text field), Cmd+Shift+A is a different chord, and only the
/// one command whose failure was observed is mapped: copy, paste, cut and undo
/// may well have the same macOS gap, but they touch the clipboard and history,
/// and changing them without a reproduction would be a guess.
fn is_platform_select_all(key: &str, modifiers: Option<i32>) -> bool {
    key.eq_ignore_ascii_case("a") && modifiers == Some(platform_command_modifier())
}

pub async fn press_key(client: &CdpClient, session_id: &str, key: &str) -> Result<(), String> {
    press_key_with_modifiers(client, session_id, key, None).await
}

/// `press_key` for a key whose key-down submits something (Enter in a login
/// form). Once the key-down was delivered, a failed key-up is not reported:
/// the caller must not press the key a second time (#449).
pub async fn press_key_once(client: &CdpClient, session_id: &str, key: &str) -> Result<(), String> {
    let (key_name, code, key_code) = named_key_info(key);
    let text = key_text(&key_name);
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchKeyEvent",
            &DispatchKeyEventParams {
                event_type: "keyDown".to_string(),
                key: Some(key_name.clone()),
                code: Some(code.clone()),
                text: text.clone(),
                unmodified_text: text,
                windows_virtual_key_code: Some(key_code),
                native_virtual_key_code: Some(key_code),
                modifiers: None,
            },
            Some(session_id),
        )
        .await?;
    hold_key().await;
    let _ = client
        .send_command_typed::<_, Value>(
            "Input.dispatchKeyEvent",
            &DispatchKeyEventParams {
                event_type: "keyUp".to_string(),
                key: Some(key_name),
                code: Some(code),
                text: None,
                unmodified_text: None,
                windows_virtual_key_code: Some(key_code),
                native_virtual_key_code: Some(key_code),
                modifiers: None,
            },
            Some(session_id),
        )
        .await;
    Ok(())
}

/// Dispatch a keyDown+keyUp sequence for `key` with an optional CDP modifier bitmask.
///
/// Modifier values follow the CDP `Input.dispatchKeyEvent` spec:
/// 1 = Alt, 2 = Control, 4 = Meta (Cmd), 8 = Shift.
///
/// Callers that need a platform-appropriate modifier (e.g. Cmd on macOS,
/// Ctrl elsewhere) must choose the value themselves -- see `cfg!(target_os)`.
pub async fn press_key_with_modifiers(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    modifiers: Option<i32>,
) -> Result<(), String> {
    // The platform's select-all chord has to carry the editing command. On macOS
    // Chrome resolves Cmd+A through the OS text system, which a synthetic CDP key
    // event never reaches: the keyDown is delivered, nothing is selected, and the
    // caret stays where it was. The next `insertText` then appends instead of
    // replacing — observed through `jev run`, where re-filling a field that
    // already read `casey@example.test` produced
    // `casey@example.testcasey@example.test`, and every attempt to correct it
    // appended again until the run gave up. `commands: ["selectAll"]` is how CDP
    // asks the editor itself to select, and fill's own select-all already uses it.
    if is_platform_select_all(key, modifiers) {
        return dispatch_editor_command(
            client,
            session_id,
            "a",
            platform_command_modifier(),
            "selectAll",
        )
        .await;
    }
    let (key_name, code, key_code) = named_key_info(key);

    // Suppress text insertion when Control (2) or Meta (4) modifiers are active,
    // since these are command chords (e.g. Ctrl+A = select-all), not text input.
    let has_command_modifier = modifiers.is_some_and(|m| m & (2 | 4) != 0);
    let text = if has_command_modifier {
        None
    } else {
        key_text(&key_name)
    };

    client
        .send_command_typed::<_, Value>(
            "Input.dispatchKeyEvent",
            &DispatchKeyEventParams {
                event_type: "keyDown".to_string(),
                key: Some(key_name.clone()),
                code: Some(code.clone()),
                text: text.clone(),
                unmodified_text: text.clone(),
                windows_virtual_key_code: Some(key_code),
                native_virtual_key_code: Some(key_code),
                modifiers,
            },
            Some(session_id),
        )
        .await?;
    hold_key().await;

    client
        .send_command_typed::<_, Value>(
            "Input.dispatchKeyEvent",
            &DispatchKeyEventParams {
                event_type: "keyUp".to_string(),
                key: Some(key_name),
                code: Some(code),
                text: None,
                unmodified_text: None,
                windows_virtual_key_code: Some(key_code),
                native_virtual_key_code: Some(key_code),
                modifiers,
            },
            Some(session_id),
        )
        .await?;

    Ok(())
}

/// Dispatch a SINGLE key event (`keyDown` or `keyUp`) carrying the full key
/// descriptor — `key`, `code`, `windowsVirtualKeyCode`/`nativeVirtualKeyCode`,
/// and (on key-down) printable `text`. Powers the `keydown`/`keyup` commands.
///
/// The previous implementation sent only `{key}`, so games and shortcut handlers
/// that read `event.code` (e.g. `"KeyD"`, `"ArrowRight"`) or `event.keyCode` saw
/// nothing — a held key set no movement flag and did nothing (dogfood: holding a
/// direction in a canvas platformer barely nudged the player). Sending the same
/// descriptor `press` uses makes hold-to-move work regardless of which field the
/// page keys off.
pub async fn dispatch_single_key(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    event_type: &str,
) -> Result<(), String> {
    dispatch_single_key_with_modifiers(client, session_id, key, event_type, None).await
}

/// [`dispatch_single_key`] carrying a CDP modifier bitmask (1 = Alt, 2 = Control,
/// 4 = Meta, 8 = Shift).
///
/// `press <chord> --hold` used to drop the chord's modifiers, so
/// `press Control+a --hold 500` held a plain `a` while still reporting the chord
/// back as pressed.
pub async fn dispatch_single_key_with_modifiers(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    event_type: &str,
    modifiers: Option<i32>,
) -> Result<(), String> {
    let (key_name, code, key_code) = named_key_info(key);
    // Printable text is only meaningful on key-down; key-up never inserts. A
    // Control/Meta chord is a command (Ctrl+A = select-all), not text input, so
    // it carries no text either — same rule as `press_key_with_modifiers`.
    let has_command_modifier = modifiers.is_some_and(|m| m & (2 | 4) != 0);
    let text = if event_type == "keyDown" && !has_command_modifier {
        key_text(&key_name)
    } else {
        None
    };
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchKeyEvent",
            &DispatchKeyEventParams {
                event_type: event_type.to_string(),
                key: Some(key_name),
                code: Some(code),
                text: text.clone(),
                unmodified_text: text,
                windows_virtual_key_code: Some(key_code),
                native_virtual_key_code: Some(key_code),
                modifiers,
            },
            Some(session_id),
        )
        .await?;
    Ok(())
}

/// Scroll instantly and report whether the position changed (false at a boundary).
pub async fn scroll(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: Option<&str>,
    delta_x: f64,
    delta_y: f64,
    iframe_sessions: &HashMap<String, String>,
) -> Result<bool, String> {
    if let Some(sel) = selector_or_ref {
        let (object_id, effective_session_id) =
            resolve_element_object_id(client, session_id, ref_map, sel, iframe_sessions).await?;
        let js = "function(dx, dy) { const x = this.scrollLeft, y = this.scrollTop; this.scrollBy({left: dx, top: dy, behavior: 'instant'}); return this.scrollLeft !== x || this.scrollTop !== y; }".to_string();
        let reply = client
            .send_command_typed::<_, Value>(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: js,
                    object_id: Some(object_id),
                    arguments: Some(vec![
                        CallArgument {
                            value: Some(serde_json::json!(delta_x)),
                            object_id: None,
                        },
                        CallArgument {
                            value: Some(serde_json::json!(delta_y)),
                            object_id: None,
                        },
                    ]),
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(&effective_session_id),
            )
            .await?;
        reply["result"]["value"]
            .as_bool()
            .ok_or_else(|| "scroll position could not be verified".to_string())
    } else {
        let js = format!("(() => {{ const x = scrollX, y = scrollY; window.scrollBy({{left: {}, top: {}, behavior: 'instant'}}); return scrollX !== x || scrollY !== y; }})()", delta_x, delta_y);
        let reply = client
            .send_command_typed::<_, Value>(
                "Runtime.evaluate",
                &EvaluateParams {
                    expression: js,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await?;
        reply["result"]["value"]
            .as_bool()
            .ok_or_else(|| "scroll position could not be verified".to_string())
    }
}

/// How `select` set the value.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectOutcome {
    /// `keyboard`: trusted type-ahead keys on the focused native `<select>`,
    /// so Chrome itself fired trusted `input`/`change`. `unchanged`: the
    /// option was already selected and nothing was sent. `setter`: the value
    /// setter plus synthetic `input`/`change` (`isTrusted: false`), for a
    /// `<select multiple>`, a non-web page, or a fallback. `custom`: a
    /// non-native combobox opened and clicked through the DOM.
    pub engine: &'static str,
    /// Set when the trusted path was expected but the setter had to be used:
    /// a page that checks `isTrusted` may ignore the change.
    pub warning: Option<String>,
}

/// One type-ahead keypress on a closed menu-list `<select>`, the way Blink's
/// `TypeAhead::HandleEvent` handles it (kMatchPrefix | kCycleFirstChar):
/// the typed character joins the buffer; repeating the buffer's only
/// character cycles to the next option starting with it; otherwise the whole
/// buffer is a prefix searched from the selected option (from the one after
/// it for a buffer of one character). Matching skips disabled options
/// (`None`), ignores leading whitespace and case. Measured on macOS Chrome:
/// `t` from Tokyo goes to Tokyo West (a disabled Tottori between is skipped),
/// `t` again wraps back to Tokyo.
struct TypeAhead {
    buffer: String,
    repeating: Option<char>,
}

impl TypeAhead {
    fn press(
        &mut self,
        labels: &[Option<String>],
        selected: Option<usize>,
        c: char,
    ) -> Option<usize> {
        self.buffer.push(c);
        let (prefix, offset) = if self.repeating == Some(c) {
            (c.to_string(), 1)
        } else if self.buffer.chars().count() > 1 {
            self.repeating = None;
            (self.buffer.clone(), 0)
        } else {
            self.repeating = Some(c);
            (self.buffer.clone(), 1)
        };
        let n = labels.len();
        if n == 0 {
            return selected;
        }
        let prefix = prefix.to_lowercase();
        let start = (selected.unwrap_or(0) + offset) % n;
        (0..n)
            .map(|i| (start + i) % n)
            .find(|&i| {
                labels[i]
                    .as_deref()
                    .is_some_and(|l| l.trim_start().to_lowercase().starts_with(&prefix))
            })
            .or(selected)
    }
}

/// Where a burst of type-ahead `keys` leaves a closed `<select>` whose
/// options read `labels` (`None` = disabled) and whose selected index is
/// `selected`.
pub fn typeahead_lands_on(
    labels: &[Option<String>],
    selected: Option<usize>,
    keys: &str,
) -> Option<usize> {
    let mut ta = TypeAhead {
        buffer: String::new(),
        repeating: None,
    };
    let mut sel = selected;
    for c in keys.chars() {
        sel = ta.press(labels, sel, c);
    }
    sel
}

/// The shortest burst of type-ahead keys that moves a closed `<select>` from
/// `selected` to `target`, typed as a person would: a prefix of the option's
/// label, or its first letter pressed repeatedly to cycle. Lowercase (the
/// match ignores case, so no Shift). Only printable ASCII: other text would
/// need an IME, which does not feed type-ahead. A space only after the first
/// key (a space with no type-ahead session opens the popup), and only when
/// nothing without one works. `None` when no burst reaches the option.
pub fn typeahead_keys(
    labels: &[Option<String>],
    selected: Option<usize>,
    target: usize,
) -> Option<String> {
    let label = labels.get(target)?.as_deref()?.trim_start().to_lowercase();
    let first = label.chars().next()?;
    let typable = |c: char| c.is_ascii_graphic() || c == ' ';
    let mut candidates: Vec<String> = Vec::new();
    let mut prefix = String::new();
    for c in label.chars() {
        if !typable(c) {
            break;
        }
        prefix.push(c);
        candidates.push(prefix.clone());
    }
    if first.is_ascii_graphic() {
        for k in 2..=labels.len() {
            candidates.push(std::iter::repeat_n(first, k).collect());
        }
    }
    candidates
        .into_iter()
        .filter(|keys| !keys.starts_with(' '))
        .filter(|keys| typeahead_lands_on(labels, selected, keys) == Some(target))
        .min_by_key(|keys| (keys.contains(' '), keys.chars().count()))
}

/// Blink's type-ahead timeout (`kTypeAheadTimeout`, 1 s) plus a margin.
const TYPEAHEAD_SESSION: std::time::Duration = std::time::Duration::from_millis(1100);
/// When `select` last typed type-ahead keys.
static TYPEAHEAD_LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Drive a closed native `<select>` to option `plan.index` with trusted
/// input: focus it through CDP (no page script, no click, which would open
/// the native popup on macOS), type the type-ahead keys, and read the result
/// back. `Err(reason)` when the option was not reached; the caller falls back.
async fn select_by_typeahead(
    client: &CdpClient,
    session_id: &str,
    element_session_id: &str,
    object_id: &str,
    plan: &Value,
) -> Result<(), String> {
    let index = plan
        .get("index")
        .and_then(Value::as_u64)
        .ok_or("no target index")? as usize;
    let selected = plan
        .get("selected")
        .and_then(Value::as_i64)
        .and_then(|i| usize::try_from(i).ok());
    let labels: Vec<Option<String>> = plan
        .get("labels")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|l| l.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if plan.get("disabled").and_then(Value::as_bool) == Some(true) {
        return Err("the <select> is disabled".to_string());
    }
    let keys = typeahead_keys(&labels, selected, index).ok_or_else(|| {
        "no type-ahead keys reach the option (disabled, a non-ASCII label, or one an earlier \
         option shadows)"
            .to_string()
    })?;

    client
        .send_command(
            "DOM.focus",
            Some(json!({ "objectId": object_id })),
            Some(element_session_id),
        )
        .await
        .map_err(|e| format!("could not focus the <select>: {e}"))?;
    const STATE: &str = r#"function() {
        let open = false;
        try { open = this.matches(':open'); } catch (e) {}
        return { focused: this.getRootNode().activeElement === this, open,
                 index: this.selectedIndex, value: this.value };
    }"#;
    let focused = call_on(client, element_session_id, object_id, STATE)
        .await?
        .result
        .value
        .unwrap_or(Value::Null);
    if focused.get("focused").and_then(Value::as_bool) != Some(true) {
        return Err("the <select> did not take focus".to_string());
    }

    // Chrome keeps a type-ahead buffer for a second after the last key: a
    // second `select` straight after the first would extend it ("tt" + "na"
    // matches nothing) instead of starting over. Let it lapse, as a person
    // pausing between two choices does.
    let lapse = TYPEAHEAD_LAST
        .lock()
        .unwrap()
        .map(|t| TYPEAHEAD_SESSION.saturating_sub(t.elapsed()))
        .unwrap_or_default();
    if !lapse.is_zero() {
        tokio::time::sleep(lapse).await;
    }
    // Keys go to the page session: Chrome routes them to the focused frame,
    // as `type` does.
    let typed = type_chars(client, session_id, &keys, None, true).await;
    *TYPEAHEAD_LAST.lock().unwrap() = Some(std::time::Instant::now());
    typed?;

    let after = call_on(client, element_session_id, object_id, STATE)
        .await?
        .result
        .value
        .unwrap_or(Value::Null);
    if after.get("open").and_then(Value::as_bool) == Some(true) {
        return Err("the native option popup opened".to_string());
    }
    let want = plan.get("value").and_then(Value::as_str);
    if after.get("index").and_then(Value::as_u64) == Some(index as u64)
        && after.get("value").and_then(Value::as_str) == want
    {
        Ok(())
    } else {
        Err(format!(
            "type-ahead {keys:?} left option {} selected",
            after.get("index").cloned().unwrap_or(Value::Null)
        ))
    }
}

/// `select`: choose `values` in a native `<select>` or a custom combobox.
///
/// A native single `<select>` on a web page (`trusted_input`) is driven with
/// trusted type-ahead keys, so the page sees the `input`/`change` Chrome
/// fires for a person (`isTrusted: true`). The value setter plus synthetic
/// events is kept for `<select multiple>`, non-web pages, and as a reported
/// fallback.
pub async fn select_option(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    values: &[String],
    iframe_sessions: &HashMap<String, String>,
    trusted_input: bool,
) -> Result<SelectOutcome, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    // Count matches so an unmatched value is a loud error (with the available
    // options) instead of a silent no-op. (Ported from vercel-labs/agent-browser #1432.)
    //
    // Native <select>: set the matching <option> + dispatch change. For a CUSTOM
    // combobox (react-select / ARIA listbox that is a <div>, not a <select>), the
    // old `Array.from(this.options)` threw (a div has no `.options`) — and because
    // the caller never inspected `exceptionDetails`, `select` returned a SILENT
    // success while nothing was selected (#105.1). Now non-<select> targets fall
    // through to the same portal-aware open→poll→click routine `pick` uses, so
    // `select @ref "Pageview"` actually lands on react-select and friends.
    let js = r#"async function(vals, plan) {
            // Zero-width characters out, any whitespace run (NBSP included)
            // to one space: a label that reads "Tokyo" must match "Tokyo"
            // (after upstream vercel-labs/agent-browser #1736).
            const norm = s => String(s ?? '')
                .replace(/[\u200B\u200C\u200D\u2060\uFEFF]/g, '')
                .replace(/\s+/g, ' ')
                .trim();
            const el = this;

            if (el.tagName === 'SELECT') {
                const options = Array.from(el.options);
                const matches = [];
                for (const v of vals) {
                    // An exact value wins: the native setter selects by value,
                    // and one option's label may equal another's value.
                    let found = options.filter(opt => v === opt.value);
                    if (found.length === 0) {
                        found = options.filter(opt =>
                            v === opt.label.trim() || v === opt.textContent.trim()
                        );
                    }
                    if (found.length === 0) {
                        const nv = norm(v);
                        // The label is what the option shows (it defaults to
                        // the text; a `label` attribute overrides it).
                        found = options.filter(opt => norm(opt.label) === nv);
                        // Two options that only differ in whitespace: picking
                        // either would be a guess.
                        if (found.length > 1) {
                            return { ok: false, kind: 'select', ambiguous: v,
                                     available: options.map(o => ({ value: o.value, label: norm(o.label) })) };
                        }
                    }
                    // Every requested value has to match: selecting the ones
                    // that did and reporting success hides the missing one.
                    if (found.length === 0) {
                        return { ok: false, kind: 'select', missing: v,
                                 available: options.map(o => ({ value: o.value, label: norm(o.label) })) };
                    }
                    for (const opt of found) if (!matches.includes(opt)) matches.push(opt);
                }
                if (matches.length === 0) {
                    return { ok: false, kind: 'select', available: options.map(o => ({ value: o.value, label: norm(o.textContent) })) };
                }

                // Trusted path: hand the caller what type-ahead needs and
                // change nothing here.
                if (plan && !el.multiple) {
                    const index = options.indexOf(matches[0]);
                    const wantValue = matches[0].value;
                    return { ok: true, kind: 'select', plan: {
                        index,
                        selected: el.selectedIndex,
                        value: wantValue,
                        label: norm(matches[0].label || matches[0].text),
                        text: norm(matches[0].textContent),
                        duplicateValue: options.filter(o => o.value === wantValue).length > 1,
                        disabled: el.matches(':disabled'),
                        labels: options.map(o => o.matches(':disabled') ? null : norm(o.label || o.text)),
                    } };
                }

                // Use the platform setters, not an instance-level `.value =` /
                // `.selected =`. React installs value trackers on controlled
                // controls; calling an instance setter can update that tracker
                // before the event arrives, making React conclude that nothing
                // changed. The native setters mutate the DOM while leaving the
                // framework tracker stale, exactly like a user selection.
                if (el.multiple) {
                    const selectedSetter = Object.getOwnPropertyDescriptor(
                        window.HTMLOptionElement.prototype, 'selected'
                    )?.set;
                    for (const opt of options) {
                        const selected = matches.includes(opt);
                        if (selectedSetter) selectedSetter.call(opt, selected);
                        else opt.selected = selected;
                    }
                } else {
                    const valueSetter = Object.getOwnPropertyDescriptor(
                        window.HTMLSelectElement.prototype, 'value'
                    )?.set;
                    const value = matches[0].value;
                    if (valueSetter) valueSetter.call(el, value);
                    else el.value = value;
                }

                // React, Vue and browser-native listeners differ on which event
                // they observe. Fire both after the native mutation.
                el.dispatchEvent(new Event('input', { bubbles: true }));
                el.dispatchEvent(new Event('change', { bubbles: true }));
                return { ok: true, matched: el.multiple ? matches.length : 1, kind: 'select', value: el.value };
            }

            // Custom combobox: open the control (so a portalled menu mounts), poll
            // for the option by visible text anywhere in the document, then click it.
            const want = norm(vals[0] || '');
            const matches = o => norm(o.textContent).toLowerCase().includes(want.toLowerCase());
            const fire = (n, t) => n.dispatchEvent(new MouseEvent(t, { bubbles: true, cancelable: true, view: window }));
            (el.focus && el.focus());
            ['pointerdown', 'mousedown', 'mouseup', 'click'].forEach(t => fire(el, t));
            const sel = '[role=option], [role=listbox] [role=option], li[role=option], [class*=option], [class*=item]';
            const find = () => [...document.querySelectorAll(sel)].find(o => o.offsetParent !== null && matches(o));
            const deadline = Date.now() + 2500;
            let opt = find();
            while (!opt && Date.now() < deadline) { await new Promise(r => setTimeout(r, 80)); opt = find(); }
            if (!opt) {
                const seen = [...document.querySelectorAll(sel)].filter(o => o.offsetParent !== null).map(o => norm(o.textContent)).filter(Boolean);
                return { ok: false, kind: 'custom', available: [...new Set(seen)].map(t => ({ value: '', label: t })) };
            }
            (opt.scrollIntoView && opt.scrollIntoView({ block: 'center' }));
            ['pointermove', 'pointerover', 'mouseover', 'pointerdown', 'mousedown', 'mouseup', 'click'].forEach(t => fire(opt, t));
            return { ok: true, matched: 1, kind: 'custom', picked: norm(opt.textContent) };
        }"#
    .to_string();

    let params = |plan: bool| CallFunctionOnParams {
        function_declaration: js.clone(),
        object_id: Some(object_id.clone()),
        arguments: Some(vec![
            CallArgument {
                value: Some(serde_json::json!(values)),
                object_id: None,
            },
            CallArgument {
                value: Some(serde_json::json!(plan)),
                object_id: None,
            },
        ]),
        return_by_value: Some(true),
        await_promise: Some(true),
    };
    let mut resp = client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &params(trusted_input),
            Some(&effective_session_id),
        )
        .await?;
    let mut fallback: Option<String> = None;
    // The option type-ahead was asked to reach, for the read-back after the
    // setter fallback.
    let mut planned: Option<PlannedSelectOption> = None;
    if let Some(plan) = resp.pointer("/result/value/plan").cloned() {
        let index = plan.get("index").and_then(Value::as_i64);
        if index.is_some() && index == plan.get("selected").and_then(Value::as_i64) {
            // Already selected: a person would not touch it, and no event fires.
            return Ok(SelectOutcome {
                engine: "unchanged",
                warning: None,
            });
        }
        match select_by_typeahead(client, session_id, &effective_session_id, &object_id, &plan)
            .await
        {
            Ok(()) => {
                return Ok(SelectOutcome {
                    engine: "keyboard",
                    warning: None,
                })
            }
            Err(reason) => {
                fallback = Some(reason);
                planned = PlannedSelectOption::from_plan(&plan);
            }
        }
        resp = client
            .send_command_typed::<_, Value>(
                "Runtime.callFunctionOn",
                &params(false),
                Some(&effective_session_id),
            )
            .await?;
    }

    // A thrown exception (or a missing result) must be a loud error, never a silent
    // success — this is what let the old `select` no-op on custom comboboxes (#105.1).
    if let Some(ex) = resp.get("exceptionDetails") {
        let text = ex
            .get("exception")
            .and_then(|e| e.get("description"))
            .and_then(|d| d.as_str())
            .or_else(|| ex.get("text").and_then(|t| t.as_str()))
            .unwrap_or("select failed");
        return Err(format!("select {:?} failed: {}", values, text));
    }
    let result = resp.get("result").and_then(|r| r.get("value"));
    let ok = result
        .and_then(|v| v.get("ok"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !ok {
        let avail = result
            .and_then(|v| v.get("available"))
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|o| {
                        let val = o.get("value").and_then(|v| v.as_str()).unwrap_or("");
                        let label = o.get("label").and_then(|v| v.as_str()).unwrap_or("");
                        if val.is_empty() && label.is_empty() {
                            None
                        } else if label.is_empty() || label == val {
                            Some(val.to_string())
                        } else {
                            Some(format!("{} ({})", val, label))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        if let Some(v) = result
            .and_then(|v| v.get("ambiguous"))
            .and_then(|v| v.as_str())
        {
            return Err(format!(
                "Multiple options matched {v:?} after whitespace normalization; pass the \
                 option's value instead. available options: {avail}"
            ));
        }
        let what = "No option matched";
        let custom = result.and_then(|v| v.get("kind")).and_then(|v| v.as_str()) == Some("custom");
        if custom {
            // Not a native <select>: `select` only opens it and looks. An
            // autocomplete field lists nothing until typed into, and `pick`
            // is the verb that types, waits for suggestions and clicks one.
            let first = values.first().map(String::as_str).unwrap_or("<text>");
            return Err(format!(
                "{} {:?}: {} is not a native <select>, so `select` can only open it and look \
                 (visible options: {}). For a custom or autocomplete (type-to-search) combobox use \
                 `pick {} --option {:?}`: it types the text, waits for the suggestions and clicks \
                 the match",
                what,
                values,
                selector_or_ref,
                if avail.is_empty() { "none" } else { &avail },
                selector_or_ref,
                first
            ));
        }
        return Err(format!(
            "{} {:?}. available options: {}",
            what, values, avail
        ));
    }

    // The setter fallback runs after trusted type-ahead already moved the
    // <select> (and fired a trusted change) to another option. A framework
    // that keeps its own state can ignore the synthetic events and render that
    // option back on its next turn: "United Arab Emirates" came out as "U.S.
    // Outlying Islands" with `⚠ Done`. Read the control back in a later
    // evaluation, after such a re-render, and fail unless it shows the option
    // asked for.
    if let (Some(_), Some(want)) = (&fallback, &planned) {
        let delay = 300 + humanize::next_seed() % 51;
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        const SHOWN: &str = r#"function() {
            if (!this.isConnected) return null;
            const norm = s => String(s ?? '')
                .replace(/[\u200B\u200C\u200D\u2060\uFEFF]/g, '')
                .replace(/\s+/g, ' ')
                .trim();
            const o = this.options[this.selectedIndex];
            return {
                value: this.value,
                index: this.selectedIndex,
                label: o ? (o.label || o.text || "").trim() : "",
                normLabel: o ? norm(o.label || o.text) : "",
                text: o ? norm(o.textContent) : "",
                duplicateValue: Array.from(this.options).filter(x => x.value === this.value).length > 1,
            };
        }"#;
        let shown = call_on(client, &effective_session_id, &object_id, SHOWN)
            .await
            .ok()
            .and_then(|r| r.result.value)
            .unwrap_or(Value::Null);
        if let Some(error) = select_readback_error(want, &shown) {
            return Err(error);
        }
    }

    let custom = result.and_then(|v| v.get("kind")).and_then(|v| v.as_str()) == Some("custom");
    Ok(SelectOutcome {
        engine: if custom { "custom" } else { "setter" },
        warning: fallback.map(|reason| {
            format!(
                "selected with the value setter and synthetic input/change events \
                 (isTrusted false), because trusted type-ahead did not reach the option: \
                 {reason}. A page that checks isTrusted may ignore the change"
            )
        }),
    })
}

/// The native `<option>` that `select` planned to choose before falling back
/// to the value setter.
struct PlannedSelectOption {
    value: String,
    label: String,
    text: String,
    duplicate_value: bool,
}

impl PlannedSelectOption {
    fn from_plan(plan: &Value) -> Option<Self> {
        let value = plan.get("value").and_then(Value::as_str)?;
        let label = plan
            .get("label")
            .and_then(Value::as_str)
            .or_else(|| {
                plan.get("index")
                    .and_then(Value::as_u64)
                    .and_then(|i| plan.get("labels")?.get(i as usize)?.as_str())
            })
            .unwrap_or(value);
        let text = plan.get("text").and_then(Value::as_str).unwrap_or(label);
        let duplicate_value = plan
            .get("duplicateValue")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Some(Self {
            value: value.to_string(),
            label: label.to_string(),
            text: text.to_string(),
            duplicate_value,
        })
    }
}

/// Why a `select` that fell back to the value setter did not end on the option
/// asked for, read from the live control (`{value, label, ...}`, or null when
/// the element was replaced). `None` when it shows that option.
fn select_readback_error(want: &PlannedSelectOption, shown: &Value) -> Option<String> {
    let want_label = &want.label;
    let Some(value) = shown.get("value").and_then(Value::as_str) else {
        return Some(format!(
            "select_unconfirmed: trusted type-ahead did not reach \"{want_label}\", the value \
             setter was used instead, and the page then replaced the <select>, so whether it \
             kept \"{want_label}\" is unknown. Run `snapshot` and check the field before going on"
        ));
    };
    if shown.get("index").and_then(Value::as_i64) == Some(-1) {
        return Some(format!(
            "select_wrong_option: asked for \"{want_label}\", but no option is selected after \
             the value-setter fallback. Choose it another way (`click` the field, then the \
             option, or `pick`)"
        ));
    }
    let display_label = shown.get("label").and_then(Value::as_str).unwrap_or(value);
    if value != want.value {
        return Some(format!(
            "select_wrong_option: asked for \"{want_label}\", but the field shows \
             \"{display_label}\": trusted type-ahead stopped on that option (the page saw it), \
             and the page ignored the value-setter fallback. Nothing was confirmed; choose it \
             another way (`click` the field, then the option, or `pick`)"
        ));
    }
    let duplicate_value = want.duplicate_value
        || shown
            .get("duplicateValue")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if !duplicate_value {
        return None;
    }
    let shown_norm_label = shown
        .get("normLabel")
        .and_then(Value::as_str)
        .unwrap_or(display_label);
    let text_matches = shown
        .get("text")
        .and_then(Value::as_str)
        .is_none_or(|t| t == want.text);
    if shown_norm_label == want.label && text_matches {
        return None;
    }
    Some(format!(
        "select_wrong_option: asked for \"{want_label}\", but the field shows \"{display_label}\" \
         (multiple options share value \"{value}\", so the value-setter fallback selected another \
         option). Choose it another way (`click` the field, then the option, or `pick`)"
    ))
}

pub async fn check(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let is_checked = super::element::is_element_checked(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    if !is_checked {
        click(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            "left",
            1,
            iframe_sessions,
        )
        .await?;

        // Verify the click changed the state (Playwright parity: _setChecked re-checks).
        // If the coordinate-based click missed (e.g. hidden input, overlay), retry
        // with a JS .click() on the element and its associated input.
        if !super::element::is_element_checked(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await?
        {
            js_click_checkbox(
                client,
                session_id,
                ref_map,
                selector_or_ref,
                iframe_sessions,
            )
            .await?;
        }
    }
    Ok(())
}

pub async fn uncheck(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let is_checked = super::element::is_element_checked(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    if is_checked {
        click(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            "left",
            1,
            iframe_sessions,
        )
        .await?;

        // Same verify-and-retry as check().
        if super::element::is_element_checked(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await?
        {
            js_click_checkbox(
                client,
                session_id,
                ref_map,
                selector_or_ref,
                iframe_sessions,
            )
            .await?;
        }
    }
    Ok(())
}

/// Fallback for when the coordinate-based CDP click did not toggle the
/// checkbox/radio state. This mirrors how Playwright dispatches clicks
/// through the DOM rather than via raw Input.dispatchMouseEvent coordinates.
///
/// Uses the same follow-label resolution as `is_element_checked`:
/// 1. If the element is a native input → `.click()` it directly.
/// 2. If the element is inside a `<label>` → `.click()` the label's `.control`.
/// 3. If the element has a nested `<input>` → `.click()` that input.
/// 4. Otherwise → `.click()` the element itself (handles ARIA role controls).
async fn js_click_checkbox(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let js = r#"function() {
            var el = this;
            var tag = el.tagName && el.tagName.toUpperCase();
            // 1. Native input — click it directly
            if (tag === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) {
                el.click();
                return;
            }
            // 2. Follow label → control association
            var label = tag === 'LABEL' ? el : (el.closest && el.closest('label'));
            if (label && label.tagName && label.tagName.toUpperCase() === 'LABEL' && label.control) {
                label.control.click();
                return;
            }
            // 3. Nested native input
            var input = el.querySelector && el.querySelector('input[type="checkbox"], input[type="radio"]');
            if (input) {
                input.click();
                return;
            }
            // 4. ARIA role control — click the element itself
            el.click();
        }"#;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js.to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn focus(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    focus_reporting_session(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await
    .map(|_| ())
}

/// Focus an element and return the CDP session it resolved in.
///
/// Callers that follow the focus with an input event — `press --selector` — need
/// the frame's session so the key is dispatched where the element actually
/// lives, not at the main frame (#167).
pub async fn focus_reporting_session(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { this.focus(); }".to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(effective_session_id)
}

/// A short CSS-ish descriptor of `document.activeElement` — `textarea[name="q"]`,
/// `button#send`, or `body` when nothing is focused.
///
/// Keyboard events go to whatever holds focus, so a key command that reports
/// success tells the agent nothing about *where* the key landed. Reporting the
/// target turns a silent no-op into an observable one (#167).
pub async fn active_element_descriptor(client: &CdpClient, session_id: &str) -> Option<String> {
    let js = r#"(() => {
        // Walk into shadow roots: document.activeElement stops at the host.
        let el = document.activeElement;
        while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
        if (!el) return 'none';
        let out = el.tagName ? el.tagName.toLowerCase() : String(el);
        if (el.id) out += '#' + el.id;
        const name = el.getAttribute && el.getAttribute('name');
        if (name) out += '[name="' + name + '"]';
        return out;
    })()"#;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: js.to_string(),
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await
        .ok()?;

    if result.exception_details.is_some() {
        return None;
    }
    result.result.value?.as_str().map(sanitize_descriptor)
}

/// The element keyboard input goes to, followed through shadow roots and
/// same-origin iframes, with its editable value when it has one.
#[derive(Debug, Clone, PartialEq)]
pub struct FocusedField {
    /// `tag#id[name="…"]`, sanitized.
    pub descriptor: String,
    /// `Some` when the focused element is a text field or contenteditable.
    pub value: Option<String>,
}

const FOCUSED_FIELD_JS: &str = r#"(() => {
    let doc = document;
    let el = doc.activeElement;
    for (let i = 0; i < 16 && el; i++) {
        if (el.shadowRoot && el.shadowRoot.activeElement) { el = el.shadowRoot.activeElement; continue; }
        if ((el.tagName === 'IFRAME' || el.tagName === 'FRAME')) {
            let inner = null;
            try { inner = el.contentDocument; } catch (e) {}
            if (inner && inner.activeElement) { doc = inner; el = inner.activeElement; continue; }
        }
        break;
    }
    if (!el || el === doc.body || el === doc.documentElement) return { descriptor: 'none', value: null };
    let d = el.tagName ? el.tagName.toLowerCase() : String(el);
    if (el.id) d += '#' + el.id;
    const n = el.getAttribute && el.getAttribute('name');
    if (n) d += '[name="' + n + '"]';
    // A cross-origin frame, or an editor whose model is not its input
    // transport's .value (Monaco, CodeMirror), hides the edited value: no
    // verdict can be drawn from it.
    const opaque = el.tagName === 'IFRAME' || el.tagName === 'FRAME'
        || !!(el.closest && el.closest('.monaco-editor, .CodeMirror'));
    if (opaque) return { descriptor: d, value: null, opaque: true };
    const textInput = el.tagName === 'TEXTAREA'
        || (el.tagName === 'INPUT' && !['checkbox', 'radio', 'button', 'submit', 'reset', 'file', 'image', 'range', 'color', 'hidden'].includes(String(el.type).toLowerCase()));
    const value = textInput ? String(el.value) : (el.isContentEditable ? (el.innerText || el.textContent || '') : null);
    return { descriptor: d, value };
})()"#;

/// What has keyboard focus right now. `None` when the probe fails.
pub async fn focused_field(client: &CdpClient, session_id: &str) -> Option<FocusedField> {
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: FOCUSED_FIELD_JS.to_string(),
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await
        .ok()?;
    if result.exception_details.is_some() {
        return None;
    }
    let v = result.result.value?;
    if v.get("opaque").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    Some(FocusedField {
        descriptor: sanitize_descriptor(v.get("descriptor")?.as_str()?),
        value: v.get("value").and_then(Value::as_str).map(String::from),
    })
}

/// The attributes `sensitive::sensitive_by_attributes` judges, of the element
/// keyboard input goes to, followed as `FOCUSED_FIELD_JS` follows it: `null`
/// for a cross-origin frame, whose element cannot be read, and an empty list
/// when nothing has focus.
const FOCUSED_ATTRIBUTES_JS: &str = r#"(() => {
    let doc = document;
    let el = doc.activeElement;
    for (let i = 0; i < 16 && el; i++) {
        if (el.shadowRoot && el.shadowRoot.activeElement) { el = el.shadowRoot.activeElement; continue; }
        if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') {
            let inner = null;
            try { inner = el.contentDocument; } catch (e) {}
            if (inner && inner.activeElement) { doc = inner; el = inner.activeElement; continue; }
            return null;
        }
        break;
    }
    if (!el || el === doc.body || el === doc.documentElement || !el.getAttribute) return [];
    const out = [];
    for (const k of ['type', 'autocomplete', 'name', 'id', 'aria-label', 'placeholder', 'title',
                     'data-elements-stable-field-name']) {
        const v = el.getAttribute(k);
        if (v != null) out.push(k, String(v));
    }
    return out;
})()"#;

/// Whether the element keyboard input goes to is a card, password or
/// one-time-code field (#372). Deny by default: a cross-origin frame, or a
/// probe that fails, counts as one.
pub async fn focused_field_is_sensitive(client: &CdpClient, session_id: &str) -> bool {
    if super::sensitive::secret_command() {
        return true;
    }
    let result: Option<EvaluateResult> = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: FOCUSED_ATTRIBUTES_JS.to_string(),
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await
        .ok();
    let attrs = result
        .filter(|r| r.exception_details.is_none())
        .and_then(|r| r.result.value);
    match attrs {
        Some(Value::Array(attrs)) => super::sensitive::sensitive_by_attributes(
            &attrs
                .iter()
                .filter_map(|a| a.as_str().map(str::to_string))
                .collect::<Vec<_>>(),
        ),
        _ => true,
    }
}

/// Judge a `keyboard type` against where focus was before and after it
/// (issue #358: `keyboard type` into a dialog field changed nothing and
/// printed `✓ Done`). `Err` when a text field had focus and its value is
/// exactly what it was, `Ok(Some(warning))` when nothing editable had focus,
/// `Ok(None)` when the text landed or there is nothing to judge (Enter/Tab
/// in the text, whitespace only, a probe that failed).
pub(crate) fn keyboard_type_verdict(
    typed: &str,
    before: Option<&FocusedField>,
    after: Option<&FocusedField>,
) -> Result<Option<String>, String> {
    if typed.trim().is_empty() || typed.contains(['\n', '\r', '\t']) {
        return Ok(None);
    }
    let (Some(before), Some(after)) = (before, after) else {
        return Ok(None);
    };
    match (&before.value, &after.value) {
        (Some(b), Some(a)) if before.descriptor == after.descriptor && a == b => Err(format!(
            "keyboard type did not take: <{}> had focus and still holds {} after typing {}. The \
             keystrokes were delivered but the field did not change (the page rejects this input, \
             or focus is on a field that ignores it). Use `fill <ref> <text>` or \
             `type <ref> <text> --key-events`, which target the field and verify it",
            after.descriptor,
            quote_short(a),
            quote_short(typed)
        )),
        (None, _) => Ok(Some(if before.descriptor == "none" {
            "nothing had keyboard focus, so the keystrokes went nowhere. Click the field first, \
             or use `type <ref> <text>`, which focuses it"
                .to_string()
        } else {
            format!(
                "keyboard focus was on <{}>, which is not a text field, so no text was entered. \
                 Click the field first, or use `type <ref> <text>`, which focuses it",
                before.descriptor
            )
        })),
        _ => Ok(None),
    }
}

/// Strip control characters out of a descriptor built from page attributes.
///
/// `id` and `name` are whatever the page put there, and the descriptor is
/// printed straight to a terminal in a warning. An ANSI escape in an iframe's
/// name could otherwise rewrite the line around it -- repainting a warning as a
/// success is precisely the outcome every other change here exists to prevent.
/// Length is capped for the same reason: a descriptor is an identifier, not a
/// payload.
fn sanitize_descriptor(raw: &str) -> String {
    const MAX: usize = 200;
    let mut out: String = raw
        .chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .take(MAX)
        .collect();
    if raw.chars().count() > MAX {
        out.push('\u{2026}');
    }
    out
}

/// Does a key landing on `<body>` mean it provably did nothing?
///
/// Enter is the one key with no document-level default action: with nothing
/// focused it neither submits, activates, nor scrolls. Arrows scroll, Tab moves
/// focus, Backspace navigates back — those are all legitimate on `<body>`, so
/// warning about them would be noise (#167).
pub fn key_needs_focus(key_name: &str) -> bool {
    key_name.eq_ignore_ascii_case("enter") || key_name.eq_ignore_ascii_case("return")
}

/// Is `descriptor` (from [`active_element_descriptor`]) a "nothing is focused" value?
pub fn descriptor_is_unfocused(descriptor: &str) -> bool {
    matches!(descriptor, "body" | "html" | "none")
}

/// Whether a focus/press landed on an `<iframe>` element itself.
///
/// Focus stops at the frame boundary: giving an `<iframe>` focus does not focus
/// anything inside it, and keystrokes dispatched afterwards go to the container,
/// not to the control the caller could see through it (issue #218). The command
/// still "worked" by every check we had — an element was focused, a key was
/// dispatched — which is exactly what makes it a silent wrong target.
pub fn descriptor_is_iframe(descriptor: &str) -> bool {
    let tag = descriptor
        .split(['[', '#', '.', ':'])
        .next()
        .unwrap_or(descriptor)
        .trim();
    tag.eq_ignore_ascii_case("iframe") || tag.eq_ignore_ascii_case("frame")
}

/// What to say when a key or a focus landed on a frame container.
pub fn frame_boundary_warning(action: &str, descriptor: &str) -> String {
    format!(
        "{action} landed on <{descriptor}>, the frame element itself — focus and keystrokes do \
         not cross into a frame, so nothing inside it received this. List the frames with \
         `frames`, then drive the element inside: `frame <id>` switches the session into it \
         (`snapshot -i` / `click` / `fill` then act inside), or `eval --frame <id>` for a \
         one-off. A cross-origin overlay (a bank/branch picker, a payment field) is always a \
         separate frame like this."
    )
}

/// Would this key do anything app-visible ONLY if the page listens for it?
///
/// Arrow/Home/End/Page keys on a text field just move the caret, Escape has no
/// default, and Enter outside a form/button/textarea submits nothing — so on a
/// target with no key listener they provably no-op (issue #202). Keys with a
/// real browser default (Tab moves focus, Backspace deletes, printable keys
/// insert, Enter in a `<form>` submits) are left alone, as are command chords
/// (Ctrl/Meta + key): select-all/copy work without any listener.
pub fn key_effect_depends_on_listeners(
    key_name: &str,
    modifiers: Option<i32>,
    target_descriptor: Option<&str>,
) -> bool {
    if modifiers.is_some_and(|m| m & (2 | 4) != 0) {
        return false;
    }
    let Some(target) = target_descriptor else {
        return false;
    };
    if descriptor_is_unfocused(target) {
        // Nothing focused: `press_result` already warns for Enter; arrows scroll.
        return false;
    }
    let tag = target.split(['#', '[', '.']).next().unwrap_or("");
    let text_like = matches!(tag, "input" | "textarea") || target.contains("contenteditable");
    match key_name.to_ascii_lowercase().as_str() {
        "arrowup" | "arrowdown" | "arrowleft" | "arrowright" | "home" | "end" | "pageup"
        | "pagedown" => text_like && tag != "select",
        "escape" => true,
        // Enter: a textarea inserts a newline, a button/link activates, and a
        // field inside a <form> submits — only a bare input has no default. The
        // form membership isn't in the descriptor, so the probe below also
        // reports it and the caller stays quiet when a form would submit.
        "enter" => tag == "input",
        _ => false,
    }
}

/// Count keydown/keyup/keypress listeners reachable from the focused element:
/// on the element itself, every ancestor (React 17+ delegates at the root
/// container, older React and jQuery at `document`), the document and the
/// window. Uses `DOMDebugger.getEventListeners`, which sees `addEventListener`
/// registrations AND `onkeydown` attributes/properties. Returns `None` when the
/// probe can't run (no focused element, budget exhausted) or when the element
/// is inside a `<form>` where Enter has a submit default — the caller then
/// stays silent rather than guessing. Best-effort and capped: one
/// `getEventListeners` per ancestor, at most ~40 calls, 1.5s overall.
pub async fn count_key_listeners_on_active_element(
    client: &CdpClient,
    session_id: &str,
) -> Option<usize> {
    tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        count_key_listeners_inner(client, session_id),
    )
    .await
    .ok()
    .flatten()
}

async fn count_key_listeners_inner(client: &CdpClient, session_id: &str) -> Option<usize> {
    // Collect [active element, ...ancestors, document, window] as ONE remote
    // array so the listener walk needs no per-node DOM traversal round-trips.
    let chain: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: r#"(() => {
                    let el = document.activeElement;
                    while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
                    if (!el || el === document.body || el === document.documentElement) return null;
                    if (el.form || (el.closest && el.closest('form'))) return null;
                    const out = [];
                    let n = el;
                    while (n && out.length < 40) {
                        out.push(n);
                        n = n.parentNode || (n.host ? n.host : null);
                        if (n && n.nodeType === 11) n = n.host;
                    }
                    if (!out.includes(document)) out.push(document);
                    out.push(window);
                    return out;
                })()"#
                    .to_string(),
                return_by_value: Some(false),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await
        .ok()?;
    if chain.exception_details.is_some() {
        return None;
    }
    let array_id = chain.result.object_id?;
    let props: Value = client
        .send_command(
            "Runtime.getProperties",
            Some(json!({ "objectId": array_id, "ownProperties": true })),
            Some(session_id),
        )
        .await
        .ok()?;
    let mut node_ids: Vec<String> = Vec::new();
    for p in props.get("result").and_then(Value::as_array)? {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("");
        if name.parse::<usize>().is_err() {
            continue;
        }
        if let Some(oid) = p
            .get("value")
            .and_then(|v| v.get("objectId"))
            .and_then(Value::as_str)
        {
            node_ids.push(oid.to_string());
        }
    }
    if node_ids.is_empty() {
        return None;
    }
    let mut found = 0usize;
    for oid in node_ids {
        let listeners: Value = client
            .send_command(
                "DOMDebugger.getEventListeners",
                Some(json!({ "objectId": oid })),
                Some(session_id),
            )
            .await
            .ok()?;
        if let Some(list) = listeners.get("listeners").and_then(Value::as_array) {
            found += list
                .iter()
                .filter(|l| {
                    matches!(
                        l.get("type").and_then(Value::as_str),
                        Some("keydown") | Some("keyup") | Some("keypress")
                    )
                })
                .count();
        }
        if found > 0 {
            break;
        }
    }
    Some(found)
}

pub async fn clear(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    this.focus();
                    this.value = '';
                    this.dispatchEvent(new Event('input', { bubbles: true }));
                    this.dispatchEvent(new Event('change', { bubbles: true }));
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn select_all(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    this.focus();
                    if (typeof this.select === 'function') {
                        this.select();
                    } else {
                        const range = document.createRange();
                        range.selectNodeContents(this);
                        const sel = window.getSelection();
                        sel.removeAllRanges();
                        sel.addRange(range);
                    }
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn scroll_into_view(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let reply = client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration:
                    "function() { this.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); const r = this.getBoundingClientRect(); const w = this.ownerDocument.defaultView; return r.width > 0 && r.height > 0 && r.bottom > 0 && r.right > 0 && r.top < w.innerHeight && r.left < w.innerWidth; }"
                        .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    if reply["result"]["value"].as_bool() != Some(true) {
        return Err("scrollintoview could not bring the target into the viewport".to_string());
    }
    Ok(())
}

pub async fn dispatch_event(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    event_type: &str,
    event_init: Option<&Value>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let init_json = event_init
        .map(|v| serde_json::to_string(v).unwrap_or("{}".to_string()))
        .unwrap_or_else(|| "{ bubbles: true }".to_string());

    let js = format!(
        "function() {{ this.dispatchEvent(new Event({}, {})); }}",
        serde_json::to_string(event_type).unwrap_or_default(),
        init_json
    );

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js,
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn highlight(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    this.style.outline = '2px solid red';
                    this.style.outlineOffset = '2px';
                    const el = this;
                    setTimeout(() => {
                        el.style.outline = '';
                        el.style.outlineOffset = '';
                    }, 3000);
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn tap_touch(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (x, y, _w, _h, effective_session_id) = resolve_element_center(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(serde_json::json!({
                "type": "touchStart",
                "touchPoints": [{ "x": x, "y": y }],
            })),
            Some(&effective_session_id),
        )
        .await?;

    client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(serde_json::json!({
                "type": "touchEnd",
                "touchPoints": [],
            })),
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

/// After a click is dispatched, give the page two animation frames + a
/// microtask boundary to let React/Vue/Svelte commit any state update
/// scheduled by the click handler. Without this wait, follow-up commands
/// (e.g. `inserttext` against the textbox the click was supposed to mount)
/// race the renderer and can land on stale or wrong elements.
///
/// The wait is bounded to ~33ms in the common case (two RAFs at 60fps) and
/// returns immediately on any error — never an exception path.
///
/// Set `AGENT_BROWSER_CLICK_WAIT_STABLE=0` to disable for perf-sensitive
/// scripts that don't drive SPA UIs.
async fn wait_for_paint_settled(client: &CdpClient, session_id: &str) {
    if std::env::var("AGENT_BROWSER_CLICK_WAIT_STABLE").as_deref() == Ok("0") {
        return;
    }
    let script = "document.hidden ? Promise.resolve(true) : new Promise(resolve => \
        requestAnimationFrame(() => \
            requestAnimationFrame(() => \
                queueMicrotask(() => resolve(true)))))";
    // Tight 500ms timeout. RAF normally fires at 16ms, two RAFs total ~33ms.
    // If the tab is hidden / throttled / page is doing something pathological
    // and RAF doesn't fire in 500ms, we'd rather return now than stall the
    // user's click. Without this cap, a stuck RAF inherited the default 30s
    // CDP timeout and was the main contributor to the "click hangs 5+ min"
    // user report.
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        client.send_command_typed::<_, Value>(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: script.to_string(),
                return_by_value: Some(true),
                await_promise: Some(true),
            },
            Some(session_id),
        ),
    )
    .await;
}

/// Whether a `document.visibilityState` reply says the page is hidden.
/// Anything else (visible, prerender, an unreadable reply) leaves the page
/// alone: re-asserting focus emulation is only worth it for a hidden page.
fn visibility_reply_is_hidden(reply: &Value) -> bool {
    reply
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        == Some("hidden")
}

/// Make a hidden page render again before a coordinate mouse event.
///
/// Background tabs are kept rendering by `Emulation.setFocusEmulationEnabled`
/// (see `enable_domains`): Chrome then counts the tab as captured, so it stays
/// `visible` while it is not the tab in front. That state does not always
/// last. On a login page in a profile with Bitwarden installed, the page went
/// `hidden` the moment `fill` focused the email field (the same `fill` on a
/// page without a login form kept it `visible`), and the menu recovery for
/// #373 hides the tab on purpose. Chrome delivers a coordinate mouse event to
/// a hidden page only after about 5 seconds: the first
/// `Input.dispatchMouseEvent` of each click (the move) took 5.0s while the
/// page itself was idle, so every click after such a `fill` took over 5s.
///
/// Turning focus emulation off and on again takes the capture back and the
/// page is `visible` again (measured: 5.2s clicks became 0.2s). Sending
/// `enabled: true` alone does nothing, because Chrome ignores a request for
/// the state it believes is already set. The page sees a window blur/focus
/// pair and a `visibilitychange`, the same as a user switching back to it,
/// which is what the click is about to imitate anyway. Keyboard input and
/// `Input.insertText` are not hit-tested, so they do not need this.
///
/// One evaluate when the page is visible. Best-effort throughout: a failure
/// here leaves the click as it was.
///
/// With `AGENT_BROWSER_KEEP_HIDDEN=1` ([`keeps_pages_hidden`]) the page is
/// never shown: a hidden page gets one frame drawn instead (a small
/// screenshot), which gives the input current hit-test data, and this
/// returns `false`.
pub(crate) async fn restore_rendering_if_hidden(client: &CdpClient, session_id: &str) -> bool {
    restore_rendering(client, session_id, Blur::None).await
}

/// Whether agent pages stay hidden: `AGENT_BROWSER_KEEP_HIDDEN=1` (or `true`).
///
/// By default a page chrome-use drives in a background tab gets focus
/// emulation (`enable_domains` in browser.rs), so it reports `visible` and
/// `document.hasFocus()`, renders at full rate, and looks like a page a person
/// is reading. Some pages act on that: a chat app can mark the open
/// conversation read or show its user as active. With this set, chrome-use
/// never turns focus emulation on, and never shows a hidden page to make an
/// input land; the page keeps the background tab's real state. Read once per
/// call, from the daemon's environment.
pub(crate) fn keeps_pages_hidden() -> bool {
    keep_hidden_value(std::env::var("AGENT_BROWSER_KEEP_HIDDEN").ok().as_deref())
}

fn keep_hidden_value(value: Option<&str>) -> bool {
    value.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// How long [`draw_frame_if_hidden`] waits for the frame. A tab whose window
/// does not draw at all (minimised, or on a display nobody repaints) never
/// produces one; the input then goes ahead as it would have without the
/// frame.
const HIDDEN_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Draw one frame of a hidden page without showing it.
///
/// Chrome routes a mouse event by the hit-test data of the page's last frame,
/// and a hidden page draws none on its own: a click there waited about 5 s
/// (see [`restore_rendering_if_hidden`]), and one aimed at content the page
/// changed since its last frame can miss. `Page.captureScreenshot` makes the
/// renderer produce a frame while `document.visibilityState` stays `hidden`
/// and no focus or visibility event fires, so the page sees nothing. Returns
/// whether a frame was drawn; a visible page needs none.
pub(crate) async fn draw_frame_if_hidden(client: &CdpClient, session_id: &str) -> bool {
    let probe = tokio::time::timeout(
        std::time::Duration::from_millis(1000),
        client.send_command(
            "Runtime.evaluate",
            Some(json!({ "expression": "document.visibilityState", "returnByValue": true })),
            Some(session_id),
        ),
    )
    .await;
    match probe {
        Ok(Ok(reply)) if visibility_reply_is_hidden(&reply) => {}
        _ => return false,
    }
    matches!(
        tokio::time::timeout(
            HIDDEN_FRAME_TIMEOUT,
            client.send_command(
                "Page.captureScreenshot",
                Some(json!({ "format": "jpeg", "quality": 10 })),
                Some(session_id),
            ),
        )
        .await,
        Ok(Ok(_))
    )
}

/// How long [`await_input_drawing_frames`] lets an input command go
/// unanswered before it draws the first frame, and how often after that.
const HIDDEN_INPUT_FIRST_FRAME: std::time::Duration = std::time::Duration::from_millis(20);
const HIDDEN_INPUT_FRAME_EVERY: std::time::Duration = std::time::Duration::from_millis(150);

/// Await `input`, an `Input.dispatchMouseEvent` already on its way, and draw
/// frames of the page while it is unanswered. With pages kept hidden
/// ([`keeps_pages_hidden`]), the CDP client sends every mouse event through
/// here (`CdpClient::send_command`).
///
/// Kept hidden, a background page draws no frames, and Chrome answered each
/// mouse event only after 3.4 to 4.2 s, so a humanized click (6 to 12 events)
/// took 20 to 50 s; a wheel `scroll` waited out its timeout although the page
/// had scrolled. An event answered within [`HIDDEN_INPUT_FIRST_FRAME`] costs
/// no frame, and an answer is returned as soon as it arrives, also while a
/// frame is being drawn.
pub(crate) async fn await_input_drawing_frames<F, T>(
    client: &CdpClient,
    session_id: &str,
    input: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(input);
    let mut wait = HIDDEN_INPUT_FIRST_FRAME;
    loop {
        tokio::select! {
            out = &mut input => return out,
            _ = tokio::time::sleep(wait) => {}
        }
        wait = HIDDEN_INPUT_FRAME_EVERY;
        let frame = tokio::time::timeout(
            HIDDEN_FRAME_TIMEOUT,
            client.send_command(
                "Page.captureScreenshot",
                Some(json!({ "format": "jpeg", "quality": 10 })),
                Some(session_id),
            ),
        );
        tokio::select! {
            out = &mut input => return out,
            _ = frame => {}
        }
    }
}

/// Whether the page has the input focus (`document.hasFocus()`), or `None`
/// when that could not be read.
pub(crate) async fn page_has_focus(client: &CdpClient, session_id: &str) -> Option<bool> {
    let reply = tokio::time::timeout(
        std::time::Duration::from_millis(1000),
        client.send_command(
            "Runtime.evaluate",
            Some(json!({ "expression": "document.hasFocus()", "returnByValue": true })),
            Some(session_id),
        ),
    )
    .await
    .ok()?
    .ok()?;
    reply
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_bool)
}

/// [`restore_rendering_if_hidden`] before a mouse press at (x, y): a hidden
/// page first loses the focus of a field the press is not on.
///
/// Showing the page again gives the focused field a new `focus` event, the
/// same as a user switching back to the tab. Bitwarden opens its inline menu
/// on that event, and while the menu's frame is in the tab Chrome refuses
/// every debugger command there: the press that follows failed with
/// "Detached while handling command" (measured in a real Chrome with
/// Bitwarden 2026.10, the agent tab behind the user's full-screen window).
/// The page had closed the menu itself when it turned hidden. A press
/// elsewhere takes the focus out of the field anyway; taking it out first,
/// while the page is hidden, keeps the menu shut. A press on the field
/// itself keeps its focus.
pub(crate) async fn restore_rendering_before_press(
    client: &CdpClient,
    session_id: &str,
    x: f64,
    y: f64,
) -> bool {
    restore_rendering(client, session_id, Blur::UnlessAt(x, y)).await
}

/// [`restore_rendering_if_hidden`] that first takes the focus out of any
/// field of a hidden page, for a command whose target is not known yet.
pub(crate) async fn restore_rendering_blurring(client: &CdpClient, session_id: &str) -> bool {
    restore_rendering(client, session_id, Blur::Any).await
}

/// Which focused field a hidden page loses before it is shown again.
enum Blur {
    None,
    UnlessAt(f64, f64),
    Any,
}

async fn restore_rendering(client: &CdpClient, session_id: &str, blur: Blur) -> bool {
    restore_rendering_with(client, session_id, blur, keeps_pages_hidden()).await
}

async fn restore_rendering_with(
    client: &CdpClient,
    session_id: &str,
    blur: Blur,
    keep_hidden: bool,
) -> bool {
    if keep_hidden {
        // The page is not shown, so no field gets a new `focus` event and
        // nothing needs blurring first.
        draw_frame_if_hidden(client, session_id).await;
        return false;
    }
    // Every expression answers the visibility state.
    let blur_unless = |keep: &str| {
        format!(
            "(() => {{ const s = document.visibilityState; if (s === 'hidden') {{ \
             const a = document.activeElement; \
             if (a && a !== document.body && (a.matches?.('input, textarea, select') || a.isContentEditable)) {{ \
             {keep}a.blur(); }} }} return s; }})()"
        )
    };
    let expression = match blur {
        Blur::None => "document.visibilityState".to_string(),
        Blur::UnlessAt(x, y) => blur_unless(&format!(
            "const u = document.elementFromPoint({x}, {y}); if (!u || (u !== a && !a.contains(u))) "
        )),
        Blur::Any => blur_unless(""),
    };
    let probe = tokio::time::timeout(
        std::time::Duration::from_millis(1000),
        client.send_command(
            "Runtime.evaluate",
            Some(json!({ "expression": expression, "returnByValue": true })),
            Some(session_id),
        ),
    )
    .await;
    match probe {
        Ok(Ok(reply)) if visibility_reply_is_hidden(&reply) => {}
        _ => return false,
    }
    for enabled in [false, true] {
        if client
            .send_command(
                "Emulation.setFocusEmulationEnabled",
                Some(json!({ "enabled": enabled })),
                Some(session_id),
            )
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}

/// Click at a raw viewport coordinate, bypassing element/selector resolution
/// (issue #8.4 first-class coordinate click). Honors the humanize trajectory and
/// press dwell exactly like a selector click — it shares `dispatch_click`.
pub async fn click_at_point(
    client: &CdpClient,
    session_id: &str,
    x: f64,
    y: f64,
    button: &str,
    click_count: i32,
) -> Result<(), String> {
    dispatch_click(client, session_id, x, y, button, click_count).await
}

/// Move the pointer to a viewport point with trusted `mouseMoved` events,
/// along the humanize path from where the cursor last landed. No click.
pub async fn move_pointer(
    client: &CdpClient,
    session_id: &str,
    x: f64,
    y: f64,
) -> Result<(), String> {
    restore_rendering_if_hidden(client, session_id).await;
    let level = humanize::active_level();
    move_pointer_with(client, session_id, x, y, level, humanize::next_seed()).await
}

async fn move_pointer_with(
    client: &CdpClient,
    session_id: &str,
    x: f64,
    y: f64,
    level: humanize::HumanizeLevel,
    seed: u64,
) -> Result<(), String> {
    let at_rest = humanize::pointer_at_rest();
    for step in humanize::move_path_at_rest(humanize::last_cursor(), (x, y), level, seed, at_rest) {
        client
            .send_command_typed::<_, Value>(
                "Input.dispatchMouseEvent",
                &DispatchMouseEventParams {
                    event_type: "mouseMoved".to_string(),
                    x: step.x,
                    y: step.y,
                    button: None,
                    buttons: None,
                    click_count: None,
                    delta_x: None,
                    delta_y: None,
                    modifiers: None,
                    force: None,
                },
                Some(session_id),
            )
            .await?;
        if !step.delay.is_zero() {
            tokio::time::sleep(step.delay).await;
        }
    }
    humanize::set_last_cursor((x, y));
    Ok(())
}

async fn dispatch_click(
    client: &CdpClient,
    session_id: &str,
    x: f64,
    y: f64,
    button: &str,
    click_count: i32,
) -> Result<(), String> {
    dispatch_click_guarded(client, session_id, x, y, button, click_count, None).await
}

async fn dispatch_click_guarded(
    client: &CdpClient,
    session_id: &str,
    x: f64,
    y: f64,
    button: &str,
    click_count: i32,
    target: Option<&ClickTargetGuard>,
) -> Result<(), String> {
    // Move toward the target along a human-like path. At HumanizeLevel::Off this
    // is a single zero-delay step to (x, y), the old teleport, except from rest
    // where a few unslept reports replace one long jump (#771). At Fast/Human it's a curved,
    // decelerating trajectory starting from where the cursor last landed, which
    // removes the "instant jump to exact centre, no prior movement" tell that
    // behavioural anti-bot systems flag.
    restore_rendering_before_press(client, session_id, x, y).await;
    let level = humanize::active_level();
    let seed = humanize::next_seed();
    move_pointer_with(client, session_id, x, y, level, seed).await?;
    let settle = humanize::settle_before_press(level, seed);
    if !settle.is_zero() {
        tokio::time::sleep(settle).await;
    }
    if let Some(target) = target {
        verify_live_click_target(client, target, Some((x, y))).await?;
    }

    let button_value = match button {
        "right" => 2,
        "middle" => 4,
        _ => 1,
    };

    // Press
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchMouseEvent",
            &DispatchMouseEventParams {
                event_type: "mousePressed".to_string(),
                x,
                y,
                button: Some(button.to_string()),
                buttons: Some(button_value),
                click_count: Some(click_count),
                delta_x: None,
                delta_y: None,
                modifiers: None,
                force: mouse_force("mousePressed", button_value),
            },
            Some(session_id),
        )
        .await?;

    // Hold briefly before releasing — a real click isn't instantaneous. Zero at
    // HumanizeLevel::Off.
    let dwell = humanize::press_dwell(level, seed);
    if !dwell.is_zero() {
        tokio::time::sleep(dwell).await;
    }

    // Release
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchMouseEvent",
            &DispatchMouseEventParams {
                event_type: "mouseReleased".to_string(),
                x,
                y,
                button: Some(button.to_string()),
                buttons: Some(0),
                click_count: Some(click_count),
                delta_x: None,
                delta_y: None,
                modifiers: None,
                force: mouse_force("mouseReleased", 0),
            },
            Some(session_id),
        )
        .await?;

    wait_for_paint_settled(client, session_id).await;
    Ok(())
}

fn char_to_key_info(ch: char) -> (String, String, i32) {
    match ch {
        '\n' | '\r' => ("Enter".to_string(), "Enter".to_string(), 13),
        '\t' => ("Tab".to_string(), "Tab".to_string(), 9),
        ' ' => (" ".to_string(), "Space".to_string(), 32),
        _ => {
            let key = ch.to_string();
            if ch.is_ascii_alphabetic() {
                // For letters the Windows VK code equals the uppercase ASCII value.
                let upper = ch.to_ascii_uppercase();
                let code = format!("Key{}", upper);
                let key_code = upper as i32;
                (key, code, key_code)
            } else if ch.is_ascii_digit() {
                let code = format!("Digit{}", ch);
                let key_code = ch as i32;
                (key, code, key_code)
            } else {
                let (code, key_code) = punctuation_key_info(ch);
                (key, code.to_string(), key_code)
            }
        }
    }
}

/// Return the DOM `KeyboardEvent.code` value and Windows virtual-key code for
/// a punctuation / symbol character assuming a US keyboard layout.
///
/// The Windows virtual-key codes (VK_OEM_*) differ from ASCII values for
/// punctuation.  Using the raw ASCII code would misidentify characters – e.g.
/// '.' (ASCII 46) collides with VK_DELETE (0x2E = 46), causing the period to
/// be swallowed.
fn punctuation_key_info(ch: char) -> (&'static str, i32) {
    match ch {
        // VK_OEM_1 (0xBA = 186) — ";:" key on US layout
        ';' | ':' => ("Semicolon", 186),
        // VK_OEM_PLUS (0xBB = 187) — "=+" key
        '=' | '+' => ("Equal", 187),
        // VK_OEM_COMMA (0xBC = 188) — ",<" key
        ',' | '<' => ("Comma", 188),
        // VK_OEM_MINUS (0xBD = 189) — "-_" key
        '-' | '_' => ("Minus", 189),
        // VK_OEM_PERIOD (0xBE = 190) — ".>" key
        '.' | '>' => ("Period", 190),
        // VK_OEM_2 (0xBF = 191) — "/?" key
        '/' | '?' => ("Slash", 191),
        // VK_OEM_3 (0xC0 = 192) — "`~" key
        '`' | '~' => ("Backquote", 192),
        // VK_OEM_4 (0xDB = 219) — "[{" key
        '[' | '{' => ("BracketLeft", 219),
        // VK_OEM_5 (0xDC = 220) — "\\|" key
        '\\' | '|' => ("Backslash", 220),
        // VK_OEM_6 (0xDD = 221) — "]}" key
        ']' | '}' => ("BracketRight", 221),
        // VK_OEM_7 (0xDE = 222) — "'\""" key
        '\'' | '"' => ("Quote", 222),
        // Shifted digits.
        ')' => ("Digit0", 48),
        '!' => ("Digit1", 49),
        '@' => ("Digit2", 50),
        '#' => ("Digit3", 51),
        '$' => ("Digit4", 52),
        '%' => ("Digit5", 53),
        '^' => ("Digit6", 54),
        '&' => ("Digit7", 55),
        '*' => ("Digit8", 56),
        '(' => ("Digit9", 57),
        _ => ("", 0),
    }
}

/// Whether a character is typed with Shift held on a US layout.
fn needs_shift(ch: char) -> bool {
    ch.is_ascii_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(ch)
}

/// A human-sized pause around a Shift press; none at HumanizeLevel::Off.
async fn shift_gap(level: humanize::HumanizeLevel, lo: u64, hi: u64) {
    if level.is_off() {
        return;
    }
    let (lo, hi) = if matches!(level, humanize::HumanizeLevel::Fast) {
        (lo / 3, hi / 3)
    } else {
        (lo, hi)
    };
    let ms = lo + humanize::next_seed() % (hi - lo + 1);
    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

async fn shift_key(client: &CdpClient, session_id: &str, down: bool) -> Result<(), String> {
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchKeyEvent",
            &DispatchKeyEventParams {
                event_type: if down { "rawKeyDown" } else { "keyUp" }.to_string(),
                key: Some("Shift".to_string()),
                code: Some("ShiftLeft".to_string()),
                text: None,
                unmodified_text: None,
                windows_virtual_key_code: Some(16),
                native_virtual_key_code: Some(16),
                modifiers: if down { Some(8) } else { None },
            },
            Some(session_id),
        )
        .await
        .map(|_| ())
}

/// Return the `text` value that CDP `Input.dispatchKeyEvent` needs on the
/// `keyDown` event so that Chrome performs the default action for the key.
/// For example Enter needs `"\r"` to actually submit a form, and Tab needs
/// `"\t"` to move focus.  Non-printable / navigation keys return `None`.
fn key_text(key_name: &str) -> Option<String> {
    match key_name {
        "Enter" => Some("\r".to_string()),
        "Tab" => Some("\t".to_string()),
        " " => Some(" ".to_string()),
        _ => {
            // Single printable characters carry themselves as text.
            if key_name.len() == 1 {
                Some(key_name.to_string())
            } else {
                None
            }
        }
    }
}

fn named_key_info(key: &str) -> (String, String, i32) {
    match key.to_lowercase().as_str() {
        "enter" | "return" => ("Enter".to_string(), "Enter".to_string(), 13),
        "tab" => ("Tab".to_string(), "Tab".to_string(), 9),
        "escape" | "esc" => ("Escape".to_string(), "Escape".to_string(), 27),
        "backspace" => ("Backspace".to_string(), "Backspace".to_string(), 8),
        "delete" => ("Delete".to_string(), "Delete".to_string(), 46),
        "arrowup" | "up" => ("ArrowUp".to_string(), "ArrowUp".to_string(), 38),
        "arrowdown" | "down" => ("ArrowDown".to_string(), "ArrowDown".to_string(), 40),
        "arrowleft" | "left" => ("ArrowLeft".to_string(), "ArrowLeft".to_string(), 37),
        "arrowright" | "right" => ("ArrowRight".to_string(), "ArrowRight".to_string(), 39),
        "home" => ("Home".to_string(), "Home".to_string(), 36),
        "end" => ("End".to_string(), "End".to_string(), 35),
        "pageup" => ("PageUp".to_string(), "PageUp".to_string(), 33),
        "pagedown" => ("PageDown".to_string(), "PageDown".to_string(), 34),
        "space" | " " => (" ".to_string(), "Space".to_string(), 32),
        _ => {
            if key.len() == 1 {
                let ch = key.chars().next().unwrap();
                char_to_key_info(ch)
            } else {
                (key.to_string(), key.to_string(), 0)
            }
        }
    }
}

/// Where to leave the caret once the match is found (issue #226).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectTextMode {
    /// Select the matched text itself.
    Text,
    /// Collapse to just before the match — a cursor, not a selection.
    CursorBefore,
    /// Collapse to just after the match, so a following `type` appends there.
    CursorAfter,
}

impl SelectTextMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "text" => Ok(Self::Text),
            "cursor_before" | "cursor-before" => Ok(Self::CursorBefore),
            "cursor_after" | "cursor-after" => Ok(Self::CursorAfter),
            other => Err(format!(
                "Unknown selection type '{other}'. Use text, cursor-before or cursor-after."
            )),
        }
    }

    fn as_js(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::CursorBefore => "cursor_before",
            Self::CursorAfter => "cursor_after",
        }
    }
}

/// Turn the page-side refusal into the sentence the agent needs (issue #226).
///
/// "Not found" and "too many candidates" are different problems with different
/// fixes, and this codebase has already paid for conflating them (#224): an
/// ambiguous match reported as "no match" sends the agent looking for a typo
/// that is not there. So each reason gets its own wording, and the ambiguous
/// one names the disambiguators.
fn select_text_error(result: &Value, selector: &str, text: &str) -> String {
    let reason = result
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("failed");
    let occurrences = result
        .get("textOccurrences")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let matches = result.get("matches").and_then(|v| v.as_u64()).unwrap_or(0);
    let detail = result.get("detail").and_then(|v| v.as_str()).unwrap_or("");
    match reason {
        "not-found" => format!(
            "No text matching \"{text}\" in {selector}. The field holds {} characters; \
             read it with `get value {selector}` to see what is actually there.",
            result.get("length").and_then(|v| v.as_u64()).unwrap_or(0)
        ),
        "context-mismatch" => format!(
            "\"{text}\" appears {occurrences} time(s) in {selector}, but never with the \
             prefix/suffix given. The prefix and suffix must sit immediately before and after \
             the text, and they are not part of what gets selected."
        ),
        "ambiguous" => format!(
            "\"{text}\" matches {matches} places in {selector} — refusing to guess which. \
             Disambiguate with --prefix / --suffix (the text immediately before or after the \
             one you mean)."
        ),
        "not-editable" => format!(
            "select-text needs an <input>, <textarea> or contenteditable element; {selector} \
             is {detail}."
        ),
        "unsupported-editor" => format!(
            "select-text cannot address {detail} — it keeps its own selection model, and a DOM \
             selection there would look applied while doing nothing. Use `fill` to replace the \
             whole value."
        ),
        "selection-unsupported" => format!(
            "{selector} is {detail}, which does not support text selection at all \
             (`setSelectionRange` throws on it). Use `fill` to replace the value."
        ),
        "not-applied" => format!(
            "The selection did not take on {selector} — the element may have re-rendered \
             between the match and the selection. Re-read the page and try again."
        ),
        other => format!("select-text failed on {selector}: {other}"),
    }
}

/// Select a run of text inside an editable element, or place the caret next to
/// it (issue #226).
///
/// `prefix`/`suffix` disambiguate a repeated phrase; they are context, not part
/// of the selection: `select_text(el, "确认", prefix = "请")` selects `确认`,
/// not `请确认`. A match that is missing, or present more than once with no way
/// to tell which was meant, is an error naming which of the two it was — never
/// a silent pick of the first one.
#[allow(clippy::too_many_arguments)]
pub async fn select_text(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    text: &str,
    prefix: &str,
    suffix: &str,
    mode: SelectTextMode,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Value, String> {
    if text.is_empty() {
        return Err("select-text needs the text to select (it cannot be empty).".to_string());
    }
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    // Two different selection APIs, because the two element families have
    // nothing in common: `<input>`/`<textarea>` own a flat string and take
    // `setSelectionRange`; contenteditable content lives in text nodes, so the
    // offsets have to be mapped back onto them and applied through a Range.
    let js = format!(
        r#"function() {{
            const TEXT = {text};
            const PREFIX = {prefix};
            const SUFFIX = {suffix};
            const MODE = {mode};
            let el = this;
            if (el.shadowRoot) {{
                const inner = el.shadowRoot.querySelector('input, textarea, [contenteditable]');
                if (inner) el = inner;
            }}
            const editorRoot = el.closest && (el.closest('.monaco-editor') || el.closest('.CodeMirror') || el.closest('.cm-editor'));
            if (editorRoot) {{
                const kind = editorRoot.classList.contains('monaco-editor') ? 'a Monaco editor'
                    : (editorRoot.classList.contains('CodeMirror') ? 'a CodeMirror 5 editor' : 'a CodeMirror 6 editor');
                return {{ ok: false, reason: 'unsupported-editor', detail: kind }};
            }}
            const tag = el.tagName;
            const isField = tag === 'INPUT' || tag === 'TEXTAREA';
            if (!isField && !el.isContentEditable) {{
                return {{ ok: false, reason: 'not-editable', detail: 'a <' + tag.toLowerCase() + '>' }};
            }}

            // Offsets are computed over the raw text: the field's value, or the
            // concatenated text nodes for contenteditable (which is what a Range
            // addresses).
            let nodes = [];
            let hay;
            if (isField) {{
                hay = el.value;
            }} else {{
                const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
                let acc = 0;
                hay = '';
                while (walker.nextNode()) {{
                    const n = walker.currentNode;
                    nodes.push([acc, n]);
                    hay += n.data;
                    acc += n.data.length;
                }}
            }}

            const countOf = (needle) => {{
                if (!needle) return 0;
                let n = 0, at = hay.indexOf(needle);
                while (at !== -1) {{ n++; at = hay.indexOf(needle, at + 1); }}
                return n;
            }};
            const needle = PREFIX + TEXT + SUFFIX;
            const hits = [];
            let at = hay.indexOf(needle);
            while (at !== -1) {{ hits.push(at); at = hay.indexOf(needle, at + 1); }}
            const bare = countOf(TEXT);
            if (hits.length === 0) {{
                return {{
                    ok: false,
                    reason: bare > 0 ? 'context-mismatch' : 'not-found',
                    textOccurrences: bare,
                    length: hay.length
                }};
            }}
            if (hits.length > 1) {{
                return {{ ok: false, reason: 'ambiguous', matches: hits.length, textOccurrences: bare }};
            }}
            const start = hits[0] + PREFIX.length;
            const end = start + TEXT.length;
            const from = MODE === 'cursor_after' ? end : start;
            const to = MODE === 'text' ? end : from;

            try {{ el.focus({{ preventScroll: true }}); }} catch (e) {{}}

            if (isField) {{
                try {{
                    el.setSelectionRange(from, to);
                }} catch (e) {{
                    return {{
                        ok: false,
                        reason: 'selection-unsupported',
                        detail: 'an <' + tag.toLowerCase() + (el.type ? ' type=' + el.type : '') + '>'
                    }};
                }}
                // Verify the effect, not the call: a field can refuse the range
                // (or be re-rendered under us) and report nothing.
                const okSel = el.selectionStart === from && el.selectionEnd === to;
                return {{
                    ok: okSel,
                    reason: okSel ? null : 'not-applied',
                    engine: 'input',
                    start: from,
                    end: to,
                    selected: el.value.slice(from, to)
                }};
            }}

            const locate = (off) => {{
                for (let k = nodes.length - 1; k >= 0; k--) {{
                    if (off >= nodes[k][0]) return [nodes[k][1], off - nodes[k][0]];
                }}
                return [el, 0];
            }};
            const range = document.createRange();
            const [sn, so] = locate(from);
            const [en, eo] = locate(to);
            try {{
                range.setStart(sn, so);
                range.setEnd(en, eo);
            }} catch (e) {{
                return {{ ok: false, reason: 'not-applied' }};
            }}
            const view = el.ownerDocument.defaultView || window;
            const sel = view.getSelection();
            sel.removeAllRanges();
            sel.addRange(range);
            const got = sel.toString();
            const okSel = MODE === 'text' ? got === TEXT : sel.isCollapsed;
            return {{
                ok: okSel,
                reason: okSel ? null : 'not-applied',
                engine: 'contenteditable',
                start: from,
                end: to,
                selected: MODE === 'text' ? got : ''
            }};
        }}"#,
        text = serde_json::to_string(text).unwrap_or_default(),
        prefix = serde_json::to_string(prefix).unwrap_or_default(),
        suffix = serde_json::to_string(suffix).unwrap_or_default(),
        mode = serde_json::to_string(mode.as_js()).unwrap_or_default(),
    );

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js,
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    if let Some(ex) = result.exception_details {
        return Err(format!("select-text failed: {}", ex.text));
    }
    let value = result.result.value.unwrap_or(Value::Null);
    if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return Err(select_text_error(&value, selector_or_ref, text));
    }
    Ok(value)
}

/// What `paste` put on the synthetic clipboard (issue #227).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteFormat {
    /// Plain text.
    Text,
    /// Markdown *source*, inserted as plain text — the same thing the other
    /// tool does. Rendering it to HTML first would make the result depend on a
    /// renderer the caller cannot see; inserting the source is predictable.
    Markdown,
    /// Rich text: the payload rides as `text/html`, with the same string as the
    /// `text/plain` fallback for editors that only read plain text.
    Html,
}

impl PasteFormat {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "text" | "plain" => Ok(Self::Text),
            "md" | "markdown" => Ok(Self::Markdown),
            "html" => Ok(Self::Html),
            other => Err(format!(
                "Unknown paste format '{other}'. Use text, md or html."
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Markdown => "md",
            Self::Html => "html",
        }
    }
}

/// Paste content into the page without going anywhere near the user's real
/// clipboard (issue #227).
///
/// Why this exists: in a rich-text editor, pasting `text/html` and typing the
/// same characters produce different documents — `type` of `<b>bold</b>` gives
/// you those eleven characters, a paste gives you bold text. Multi-line text is
/// the same story: `type` turns a newline into Enter, which in most editors
/// submits or starts a new block, while a paste inserts the line break.
///
/// The clipboard is deliberately untouched. We drive the user's real Chrome, so
/// overwriting what they had copied is not an acceptable side effect — the
/// payload is carried by a `DataTransfer` on a synthetic `ClipboardEvent`
/// instead, and no `navigator.clipboard` call and no Ctrl+V is involved.
///
/// A synthetic paste event is untrusted, so it has no default action: an editor
/// that listens for `paste` handles it, and a plain field ignores it. That is
/// why the effect is read back, and why an unhandled paste falls through to a
/// real insert rather than reporting a success nothing produced.
pub async fn paste_content(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: Option<&str>,
    text: &str,
    format: PasteFormat,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Value, String> {
    let want_html = matches!(format, PasteFormat::Html);
    let probe = format!(
        r#"function() {{
            const TEXT = {text};
            const WANT_HTML = {want_html};
            let el = this;
            if (!el || el.nodeType !== 1) {{
                return {{ ok: false, reason: 'no-target' }};
            }}
            if (el.shadowRoot) {{
                const inner = el.shadowRoot.querySelector('input, textarea, [contenteditable]');
                if (inner) el = inner;
            }}
            const isField = el.tagName === 'INPUT' || el.tagName === 'TEXTAREA';
            const read = () => (isField ? el.value : (el.isContentEditable ? el.innerHTML : el.textContent));
            const before = read();
            try {{ el.focus({{ preventScroll: true }}); }} catch (e) {{}}
            let handled = false;
            try {{
                const dt = new DataTransfer();
                dt.setData('text/plain', TEXT);
                if (WANT_HTML) dt.setData('text/html', TEXT);
                const ev = new ClipboardEvent('paste', {{
                    clipboardData: dt,
                    bubbles: true,
                    cancelable: true
                }});
                handled = el.dispatchEvent(ev) === false;
            }} catch (e) {{
                return {{ ok: false, reason: 'dispatch-failed', detail: String(e && e.message || e) }};
            }}
            return {{
                ok: true,
                handled,
                before,
                changed: read() !== before,
                isField,
                contentEditable: !!el.isContentEditable
            }};
        }}"#,
        text = serde_json::to_string(text).unwrap_or_default(),
        want_html = want_html,
    );

    let (object_id, effective_session_id) = match selector_or_ref {
        Some(sel) => {
            resolve_element_object_id(client, session_id, ref_map, sel, iframe_sessions).await?
        }
        None => (
            active_element_object_id(client, session_id).await?,
            session_id.to_string(),
        ),
    };

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: probe,
                object_id: Some(object_id.clone()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;
    if let Some(ex) = result.exception_details {
        return Err(format!("paste failed: {}", ex.text));
    }
    let probe_result = result.result.value.unwrap_or(Value::Null);
    if probe_result.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let reason = probe_result
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("failed");
        return Err(match reason {
            "no-target" => {
                "paste needs an element: pass a selector/@ref, or focus a field first.".to_string()
            }
            other => format!("paste failed: {other}"),
        });
    }

    let changed = probe_result
        .get("changed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let content_editable = probe_result
        .get("contentEditable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if changed {
        return Ok(json!({
            "engine": "paste-event",
            "format": format.as_str(),
            "chars": text.chars().count(),
        }));
    }

    // Nothing listened. Insert for real, matching what the format promised:
    // rich content through `insertHTML` (contenteditable only — a `<textarea>`
    // holds a string, so its "html" is that string), everything else through a
    // TRUSTED `Input.insertText`, which respects the current selection and puts
    // newlines in as newlines instead of Enter.
    let engine = if want_html && content_editable {
        let insert = format!(
            r#"function() {{
                try {{
                    this.focus({{ preventScroll: true }});
                    return document.execCommand('insertHTML', false, {html});
                }} catch (e) {{ return false; }}
            }}"#,
            html = serde_json::to_string(text).unwrap_or_default(),
        );
        let _: EvaluateResult = client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: insert,
                    object_id: Some(object_id.clone()),
                    arguments: None,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(&effective_session_id),
            )
            .await?;
        "insert-html"
    } else {
        client
            .send_command_typed::<_, Value>(
                "Input.insertText",
                &InsertTextParams {
                    text: text.to_string(),
                },
                Some(&effective_session_id),
            )
            .await?;
        "insert-text"
    };

    // Verify the effect, not the call. An editor that swallowed the paste event
    // AND ignored the insert must not come back as a success — that is exactly
    // the silent no-op this codebase keeps paying for.
    let verify: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    const isField = this.tagName === 'INPUT' || this.tagName === 'TEXTAREA';
                    return isField ? this.value : (this.isContentEditable ? this.innerHTML : this.textContent);
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;
    let after = verify
        .result
        .value
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    let before = probe_result
        .get("before")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // Unchanged content is the failure, full stop. The earlier form let a
    // target that ALREADY held the payload pass verification — `after` contains
    // the text, but so did `before`, so the paste demonstrably did nothing and
    // still reported ✓.
    if after == before {
        return Err(
            "The paste did not take: the target neither handled the paste event nor accepted an \
             insert. Its content is unchanged. For Monaco or a similar editor with its own model, \
             use `fill`."
                .to_string(),
        );
    }

    Ok(json!({
        "engine": engine,
        "format": format.as_str(),
        "chars": text.chars().count(),
    }))
}

/// The object id of `document.activeElement`, for a `paste` with no selector.
async fn active_element_object_id(client: &CdpClient, session_id: &str) -> Result<String, String> {
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: "(() => { let a = document.activeElement; \
                             while (a && a.shadowRoot && a.shadowRoot.activeElement) \
                             a = a.shadowRoot.activeElement; return a; })()"
                    .to_string(),
                return_by_value: Some(false),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;
    result.result.object_id.ok_or_else(|| {
        "paste needs a target: pass a selector/@ref, or focus a field first.".to_string()
    })
}

#[cfg(test)]
mod typeahead_tests {
    use super::{typeahead_keys, typeahead_lands_on};

    fn labels(l: &[Option<&str>]) -> Vec<Option<String>> {
        l.iter().map(|o| o.map(String::from)).collect()
    }

    // The fixture measured on macOS Chrome 155 (see TypeAhead).
    fn cities() -> Vec<Option<String>> {
        labels(&[
            Some("Osaka"),
            Some("Tokyo"),
            Some("Tokyo West"),
            None, // Tottori, disabled
            Some("New York"),
            Some("Nagoya"),
            Some("北京"),
        ])
    }

    #[test]
    fn simulation_matches_what_chrome_did() {
        let c = cities();
        // `t`, `o`, `n` in one burst from Osaka: "ton" matches nothing after
        // Tokyo, so Tokyo stays.
        assert_eq!(typeahead_lands_on(&c, Some(0), "ton"), Some(1));
        // Separate presses (new sessions): t from Tokyo skips the disabled
        // Tottori to Tokyo West, t again wraps to Tokyo, n goes to New York.
        assert_eq!(typeahead_lands_on(&c, Some(1), "t"), Some(2));
        assert_eq!(typeahead_lands_on(&c, Some(2), "t"), Some(1));
        assert_eq!(typeahead_lands_on(&c, Some(1), "n"), Some(4));
        // "tokyo w" (space inside the session) reaches Tokyo West.
        assert_eq!(typeahead_lands_on(&c, Some(1), "tokyo w"), Some(2));
    }

    #[test]
    fn picks_the_shortest_burst_and_avoids_spaces() {
        let c = cities();
        assert_eq!(typeahead_keys(&c, Some(0), 1).as_deref(), Some("t"));
        assert_eq!(typeahead_keys(&c, Some(0), 4).as_deref(), Some("n"));
        assert_eq!(typeahead_keys(&c, Some(0), 5).as_deref(), Some("na"));
        // From New York, Nagoya is the next "n".
        assert_eq!(typeahead_keys(&c, Some(4), 5).as_deref(), Some("n"));
        // Tokyo West from Osaka: cycling "tt" beats "tokyo w".
        assert_eq!(typeahead_keys(&c, Some(0), 2).as_deref(), Some("tt"));
        // From Tokyo it is one press.
        assert_eq!(typeahead_keys(&c, Some(1), 2).as_deref(), Some("t"));
    }

    #[test]
    fn refuses_what_typing_cannot_reach() {
        let c = cities();
        // Disabled option.
        assert_eq!(typeahead_keys(&c, Some(0), 3), None);
        // Non-ASCII label: would need an IME.
        assert_eq!(typeahead_keys(&c, Some(0), 6), None);
        // Out of range.
        assert_eq!(typeahead_keys(&c, Some(0), 99), None);
        // An empty label.
        assert_eq!(
            typeahead_keys(&labels(&[Some("A"), Some("")]), Some(0), 1),
            None
        );
    }

    #[test]
    fn every_reachable_burst_lands_on_its_target() {
        let c = labels(&[
            Some("Apple"),
            Some("Apricot"),
            Some("aardvark"),
            Some("  Banana"),
            Some("Band (live)"),
            Some("banana split"),
            Some("C++"),
        ]);
        for from in 0..c.len() {
            for to in 0..c.len() {
                let keys = typeahead_keys(&c, Some(from), to)
                    .unwrap_or_else(|| panic!("{from} -> {to} unreachable"));
                assert!(!keys.starts_with(' '));
                assert!(keys.chars().all(|ch| !ch.is_ascii_uppercase()));
                assert_eq!(
                    typeahead_lands_on(&c, Some(from), &keys),
                    Some(to),
                    "{keys:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod select_all_chord_tests {
    use super::is_platform_select_all;

    // CDP modifier bits: 1 Alt, 2 Control, 4 Meta, 8 Shift.

    #[test]
    #[cfg(target_os = "macos")]
    fn cmd_a_is_select_all_on_macos_and_ctrl_a_is_not() {
        assert!(is_platform_select_all("a", Some(4)));
        assert!(is_platform_select_all("A", Some(4)));
        // Ctrl+A on macOS moves to the start of the line; mapping it would
        // turn "go to line start" into "select everything".
        assert!(!is_platform_select_all("a", Some(2)));
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn ctrl_a_is_select_all_off_macos_and_meta_a_is_not() {
        assert!(is_platform_select_all("a", Some(2)));
        assert!(is_platform_select_all("A", Some(2)));
        assert!(!is_platform_select_all("a", Some(4)));
    }

    #[test]
    fn only_the_exact_chord_is_select_all() {
        let cmd = if cfg!(target_os = "macos") { 4 } else { 2 };
        assert!(
            !is_platform_select_all("a", None),
            "a bare `a` types a letter"
        );
        assert!(
            !is_platform_select_all("a", Some(cmd | 8)),
            "Shift makes it another chord"
        );
        assert!(
            !is_platform_select_all("a", Some(cmd | 1)),
            "Alt makes it another chord"
        );
        assert!(
            !is_platform_select_all("c", Some(cmd)),
            "copy is deliberately not mapped"
        );
        assert!(
            !is_platform_select_all("v", Some(cmd)),
            "paste is deliberately not mapped"
        );
        assert!(!is_platform_select_all("Enter", Some(cmd)));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn coordinate_hover_reports_what_the_page_saw() {
        use serde_json::{json, Value};
        let ok = super::hover_point_outcome(
            767.0,
            340.0,
            true,
            &json!({"probe":true,"hit":"<span class=\"badge\">","under":"<span class=\"badge\">","frame":false}),
        );
        assert!(ok.verified);
        assert_eq!(ok.received_by.as_deref(), Some("<span class=\"badge\">"));
        assert!(ok.warning.is_none());
        let frame = super::hover_point_outcome(
            10.0,
            20.0,
            true,
            &json!({"probe":true,"hit":null,"under":"<iframe>","frame":true}),
        );
        assert!(!frame.verified);
        assert!(frame.warning.as_deref().unwrap().contains("inside a frame"));
        let no_probe = super::hover_point_outcome(1.0, 2.0, false, &Value::Null);
        assert!(!no_probe.verified);
        assert!(no_probe
            .warning
            .as_deref()
            .unwrap()
            .contains("could not be installed"));
        assert_eq!(no_probe.point, Some((1.0, 2.0)));
    }

    /// The error the comparison run hit on a batch `fill`, verbatim, must take
    /// the re-resolve-and-verify path; ordinary failures must not.
    #[test]
    fn stale_object_errors_are_recognised() {
        assert!(super::is_stale_object_error(
            r#"CDP error (Runtime.callFunctionOn): {"code":-32000,"message":"Could not find object with given id"}"#
        ));
        assert!(super::is_stale_object_error("Invalid remote object id"));
        assert!(!super::is_stale_object_error("Element not found: #x"));
        assert!(!super::is_stale_object_error(
            "Debugger is not attached to the tab with id: 1"
        ));
    }

    /// Focus stops at a frame boundary, so a key dispatched after focusing an
    /// `<iframe>` reaches the container and nothing inside it — a success by
    /// every check the command had, and the wrong target every time (#218).
    #[test]
    fn a_frame_container_is_recognised_as_a_wrong_target() {
        assert!(descriptor_is_iframe("iframe"));
        assert!(descriptor_is_iframe(
            "iframe[name=\"stripe-connect-ui-layer-1\"]"
        ));
        assert!(descriptor_is_iframe("iframe#checkout"));
        assert!(descriptor_is_iframe("IFRAME"));
        // Not every element whose name merely starts with the letters.
        assert!(!descriptor_is_iframe("input[name=\"iframe\"]"));
        assert!(!descriptor_is_iframe("body"));
        assert!(!descriptor_is_iframe("textarea[name=\"q\"]"));
    }

    /// The descriptor is built from page-controlled `id`/`name` and printed to a
    /// terminal. An escape sequence in it could repaint the warning line.
    #[test]
    fn a_descriptor_cannot_carry_terminal_escapes_out_of_the_page() {
        let hostile = sanitize_descriptor("iframe#a\u{1b}[2K\u{1b}[Gok\r\n");
        assert!(!hostile.contains('\u{1b}'), "{hostile}");
        assert!(!hostile.contains('\r'), "{hostile}");
        assert!(!hostile.contains('\n'), "{hostile}");
        // Still recognisable as the element it names.
        assert!(hostile.starts_with("iframe#a"), "{hostile}");
        assert!(descriptor_is_iframe(&hostile), "{hostile}");

        // Ordinary descriptors pass through untouched.
        assert_eq!(
            sanitize_descriptor("iframe#inner[name=\"inner\"]"),
            "iframe#inner[name=\"inner\"]"
        );

        // And a descriptor is an identifier, not a place to hide a payload.
        let long = sanitize_descriptor(&format!("iframe#{}", "a".repeat(500)));
        assert!(long.chars().count() <= 201, "{}", long.chars().count());
    }

    #[test]
    fn the_frame_boundary_warning_points_at_the_way_in() {
        let w = frame_boundary_warning("Enter", "iframe[name=\"pay\"]");
        assert!(w.contains("frame element itself"), "{w}");
        assert!(w.contains("do not cross into a frame"), "{w}");
        // The escape hatch has to be a command that exists.
        assert!(w.contains("`frames`") && w.contains("frame <id>"), "{w}");
        assert!(w.contains("eval --frame"), "{w}");
    }

    use super::*;

    #[test]
    fn test_fill_verification_tolerates_contenteditable_layout_whitespace() {
        assert!(fill_values_match(
            "first line\nsecond line",
            "first line\n\n  second line\n",
            "contenteditable"
        ));
        assert!(fill_values_match(
            "first line second line",
            "first line\nsecond line",
            "contenteditable-fallback"
        ));
        assert!(!fill_values_match(
            "first line second line",
            "first line different line",
            "contenteditable"
        ));
    }

    /// Non-ASCII, empty and partial readbacks must not imply a filter or transliteration.
    #[test]
    fn test_fill_mismatch_detail_reports_observations_without_diagnosing_a_filter() {
        for (expected, actual) in [
            ("千代田区", ""),
            ("千代田1-2-3", "1-2-3"),
            ("hello \u{1f642}", "hello "),
            ("hello", "hell"),
            ("千代田1-2-3", "unrelated"),
        ] {
            let detail = fill_mismatch_detail(expected, actual);
            assert!(detail.contains(&quote_short(expected)), "{detail}");
            assert!(detail.contains("Inspect the field"), "{detail}");
            assert!(
                detail.contains("readback alone does not establish"),
                "{detail}"
            );
            assert!(!detail.contains("Latin-only"), "{detail}");
            assert!(!detail.contains("romanized"), "{detail}");
            if !actual.is_empty() {
                assert!(detail.contains(&quote_short(actual)), "{detail}");
                assert!(
                    detail.contains(&format!("({} chars)", actual.chars().count())),
                    "{detail}"
                );
            }
        }
    }
    #[test]
    fn test_type_read_back_warning_only_when_text_is_missing() {
        assert!(type_read_back_warning("千代田区", "東京都千代田区").is_none());
        let warning = type_read_back_warning("千代田1-2-3", "1-2-3").unwrap();
        assert!(
            warning.contains("text readback does not contain"),
            "{warning}"
        );
        assert!(warning.contains("Inspect the field"), "{warning}");
        assert!(!warning.contains("rewrote or rejected"), "{warning}");
        assert!(!warning.contains("keystrokes were delivered"), "{warning}");
        assert!(type_read_back_warning("", "x").is_none());
    }
    /// Neutral diagnostics preserve exact fill matching and the existing type error gate.
    #[test]
    fn test_rich_readback_mismatch_does_not_weaken_verification() {
        assert!(!fill_values_match(
            "hello \u{1f642}",
            "hello ",
            "contenteditable"
        ));
        assert!(!fill_values_match(
            "I'd check",
            "I\u{2019}d check",
            "contenteditable"
        ));
        assert!(!fill_values_match("hello", "hell", "input"));
        assert!(fill_values_match("hello", "hello", "input"));
    }
    #[test]
    fn test_type_left_field_unchanged_only_when_nothing_landed() {
        // Empty after typing: nothing landed (#355).
        assert!(type_left_field_unchanged("13800000000", Some(""), ""));
        assert!(type_left_field_unchanged("13800000000", None, ""));
        // Same as before: the keystrokes went elsewhere.
        assert!(type_left_field_unchanged("abc", Some("old"), "old"));
        // A mask rewrote it: something landed, stays a warning (#203).
        assert!(!type_left_field_unchanged("千代田1-2-3", Some(""), "1-2-3"));
        assert!(!type_left_field_unchanged("abc", Some("old"), "oldab"));
        // Enter/Tab may submit or move focus; a cleared field is not proof.
        assert!(!type_left_field_unchanged("q\n", Some(""), ""));
    }

    /// Empty, unchanged and delayed readbacks must not be mistaken for rejected input.
    #[test]
    fn test_type_not_kept_error_reports_observations() {
        let e = type_not_kept_error("@e41", "13800000000", "", true, None);
        assert!(e.contains("type verification failed for @e41"), "{e}");
        assert!(e.contains("read back an empty value"), "{e}");
        assert!(e.contains("11 chars (value hidden)"), "{e}");
        assert!(!e.contains("13800000000"), "{e}");
        assert!(e.contains("first readback contained"), "{e}");
        assert!(e.contains("later readback did not"), "{e}");
        assert!(e.contains("Inspect the field"), "{e}");
        for cause in [
            "re-rendered",
            "wiped",
            "went nowhere",
            "Use `fill",
            "keyboard type",
        ] {
            assert!(!e.contains(cause), "{e}");
        }
        let e = type_not_kept_error("#q", "typed-secret-42", "old", false, Some("input#other"));
        assert!(e.contains("read back a value of 3 chars"), "{e}");
        assert!(e.contains("values hidden"), "{e}");
        assert!(!e.contains("old"), "{e}");
        assert!(!e.contains("typed-secret-42"), "{e}");
        assert!(e.contains("focus was observed on <input#other>"), "{e}");
        // Whitespace-only readback fails verification even when the value changed.
        assert!(type_left_field_unchanged("x", Some("old"), " "));
        let e = type_not_kept_error("#q", "x", " ", false, None);
        assert!(e.contains("read back a value of 1 chars"), "{e}");
        assert!(!e.contains("unchanged"), "{e}");
        let e = type_not_kept_error("#q", "x", "", false, Some("none"));
        assert!(e.contains("No focused element was observed"), "{e}");
        let e = type_not_kept_error("#q", "\u{1f642}", "", false, None);
        assert!(!e.contains("focus"), "{e}");
        assert!(e.contains("readback alone does not establish"), "{e}");
    }

    #[test]
    fn test_key_effect_depends_on_listeners() {
        // Arrows on a bare text input do nothing without a handler (#202).
        assert!(key_effect_depends_on_listeners(
            "ArrowDown",
            None,
            Some("input#q")
        ));
        assert!(key_effect_depends_on_listeners(
            "Enter",
            None,
            Some("input[name=\"x\"]")
        ));
        assert!(key_effect_depends_on_listeners(
            "Escape",
            None,
            Some("div#modal")
        ));
        // Native defaults / chords / unfocused targets are left alone.
        assert!(!key_effect_depends_on_listeners(
            "ArrowDown",
            None,
            Some("select#s")
        ));
        assert!(!key_effect_depends_on_listeners(
            "Enter",
            None,
            Some("textarea#t")
        ));
        assert!(!key_effect_depends_on_listeners(
            "Enter",
            None,
            Some("button#go")
        ));
        assert!(!key_effect_depends_on_listeners(
            "Tab",
            None,
            Some("input#q")
        ));
        assert!(!key_effect_depends_on_listeners(
            "a",
            Some(4),
            Some("input#q")
        ));
        assert!(!key_effect_depends_on_listeners(
            "ArrowDown",
            None,
            Some("body")
        ));
        assert!(!key_effect_depends_on_listeners("ArrowDown", None, None));
    }

    #[test]
    fn test_fill_verification_remains_exact_for_value_backed_engines() {
        assert!(fill_values_match(
            "first\r\nsecond",
            "first\nsecond",
            "monaco"
        ));
        assert!(!fill_values_match(
            "first second",
            "first\nsecond",
            "monaco"
        ));
        assert!(!fill_values_match("  yaml", " yaml", "input"));
    }

    #[test]
    fn test_fill_verification_accepts_a_page_that_only_added_separators() {
        // Stripe Elements (#374): the value took, the field displays it grouped.
        assert!(fill_values_match("1234", "12 / 34", "input"));
        assert!(fill_values_match(
            "4242424242424242",
            "4242 4242 4242 4242",
            "input"
        ));
        assert!(fill_values_match("5551234567", "(555) 123-4567", "input"));
        // A different value, a dropped character, or an editor: still a failure.
        assert!(!fill_values_match("1234", "12 / 35", "input"));
        assert!(!fill_values_match("12345", "12 / 34", "input"));
        assert!(!fill_values_match("1234", "12 / 34", "monaco"));
        assert!(!fill_values_match("a b", "ab", "input"));
        // A removed sign or decimal point, or a replaced space, is a change.
        assert!(!fill_values_match("-12", "12 ", "input"));
        assert!(!fill_values_match("1.5", "1 5", "input"));
        assert!(!fill_values_match("12 34", "12-34", "input"));
        assert!(fill_values_match("12/34", "12 / 34", "input"));
        assert!(!fill_values_match("1234", "12\n34", "input"));
    }

    /// Verify that `char_to_key_info` returns the correct (key, code,
    /// windowsVirtualKeyCode) triple for every character in Playwright's
    /// USKeyboardLayout.  The expected values below are taken verbatim from
    /// playwright-core/lib/server/usKeyboardLayout.js so that any drift from
    /// Playwright's behaviour is caught immediately.
    #[test]
    fn test_char_to_key_info_matches_playwright_layout() {
        // (character, expected_code, expected_vk_code)
        let cases: &[(char, &str, i32)] = &[
            // Letters – VK code must equal the uppercase ASCII value.
            ('a', "KeyA", 65),
            ('z', "KeyZ", 90),
            ('A', "KeyA", 65),
            // Digits
            ('0', "Digit0", 48),
            ('9', "Digit9", 57),
            // Punctuation – these are the values from Playwright's layout.
            // The bug that prompted this test sent '.' as VK 46 (= VK_DELETE).
            ('.', "Period", 190),
            (',', "Comma", 188),
            ('/', "Slash", 191),
            (';', "Semicolon", 186),
            ('\'', "Quote", 222),
            ('[', "BracketLeft", 219),
            (']', "BracketRight", 221),
            ('\\', "Backslash", 220),
            ('`', "Backquote", 192),
            ('-', "Minus", 189),
            ('=', "Equal", 187),
            // Shifted variants produced by the same physical keys.
            ('>', "Period", 190),
            ('<', "Comma", 188),
            ('?', "Slash", 191),
            (':', "Semicolon", 186),
            ('"', "Quote", 222),
            ('{', "BracketLeft", 219),
            ('}', "BracketRight", 221),
            ('|', "Backslash", 220),
            ('~', "Backquote", 192),
            ('_', "Minus", 189),
            ('+', "Equal", 187),
            // Whitespace / control
            (' ', "Space", 32),
            ('\n', "Enter", 13),
            ('\t', "Tab", 9),
        ];

        for &(ch, expected_code, expected_vk) in cases {
            let (key, code, vk) = char_to_key_info(ch);
            assert_eq!(
                code, expected_code,
                "char {:?}: expected code {:?}, got {:?}",
                ch, expected_code, code
            );
            assert_eq!(
                vk, expected_vk,
                "char {:?}: expected VK {}, got {} (ASCII would be {})",
                ch, expected_vk, vk, ch as i32
            );
            // key should be the character itself (except control chars).
            if !ch.is_control() {
                assert_eq!(key, ch.to_string(), "char {:?}: key mismatch", ch);
            }
        }
    }

    /// Regression test: period must NEVER map to VK 46 (VK_DELETE).
    #[test]
    fn test_period_is_not_vk_delete() {
        let (_, _, vk) = char_to_key_info('.');
        assert_ne!(
            vk, 46,
            "Period must not use VK code 46 (VK_DELETE); expected 190 (VK_OEM_PERIOD)"
        );
        assert_eq!(vk, 190);
    }

    /// Shifted digits are the digit keys with Shift (`type_text` sends the
    /// modifier), as on a US keyboard.
    #[test]
    fn test_shifted_digits_map_to_digit_keys() {
        for (ch, code, vk) in [
            ('!', "Digit1", 49),
            ('@', "Digit2", 50),
            ('#', "Digit3", 51),
            (')', "Digit0", 48),
        ] {
            assert_eq!(char_to_key_info(ch), (ch.to_string(), code.to_string(), vk));
            assert!(needs_shift(ch));
        }
        assert!(needs_shift('H') && !needs_shift('h') && !needs_shift('3'));
    }

    /// Characters outside the US keyboard layout should return (key, "", 0)
    /// so that `type_text` falls back to `Input.insertText`.
    #[test]
    fn test_unmapped_chars_return_zero_keycode() {
        for ch in ['€', '£', '你'] {
            let (key, code, vk) = char_to_key_info(ch);
            assert_eq!(
                code, "",
                "char {:?}: unmapped char should have empty code, got {:?}",
                ch, code
            );
            assert_eq!(
                vk, 0,
                "char {:?}: unmapped char should have VK 0, got {}",
                ch, vk
            );
            assert_eq!(key, ch.to_string());
        }
    }

    #[test]
    fn test_key_text_returns_correct_text_for_special_keys() {
        assert_eq!(key_text("Enter"), Some("\r".to_string()));
        assert_eq!(key_text("Tab"), Some("\t".to_string()));
        assert_eq!(key_text(" "), Some(" ".to_string()));
        // Single printable characters carry themselves.
        assert_eq!(key_text("a"), Some("a".to_string()));
        assert_eq!(key_text("Z"), Some("Z".to_string()));
        // Non-printable named keys return None.
        assert_eq!(key_text("Escape"), None);
        assert_eq!(key_text("ArrowUp"), None);
        assert_eq!(key_text("Backspace"), None);
        assert_eq!(key_text("Delete"), None);
    }

    #[test]
    fn a_drawn_cursor_marks_the_overlay_on() {
        assert_eq!(cursor_state_from_reply(Some(true), None), Some(1));
        // `drawn: true` wins regardless of any reason riding along.
        assert_eq!(cursor_state_from_reply(Some(true), Some("no-tab")), Some(1));
    }

    #[test]
    fn only_an_explicit_disabled_switches_the_cursor_off() {
        assert_eq!(
            cursor_state_from_reply(Some(false), Some("disabled")),
            Some(2)
        );
    }

    #[test]
    fn transient_refusals_prove_nothing_about_the_overlay() {
        // `no-tab` happens when the session's tab isn't registered yet on the
        // first click; `bad-coords` when the element resolved to something
        // degenerate. Treating either as "off" would kill the cursor — and the
        // hide-during-screenshot that rides on the same state — for the rest of
        // the daemon's life, so both must stay inconclusive.
        assert_eq!(cursor_state_from_reply(Some(false), Some("no-tab")), None);
        assert_eq!(
            cursor_state_from_reply(Some(false), Some("bad-coords")),
            None
        );
        // An unrecognized shape (a newer/older extension) is inconclusive too,
        // never a silent "off".
        assert_eq!(cursor_state_from_reply(None, None), None);
        assert_eq!(cursor_state_from_reply(Some(false), None), None);
        assert_eq!(cursor_state_from_reply(None, Some("something-new")), None);
    }
}

#[cfg(test)]
mod trusted_input_diagnostics_tests {
    //! Issue #358: the verdicts behind fill's commit-control warning and
    //! `keyboard type`'s read-back.
    use super::{commit_control_warning, keyboard_type_verdict, CommitControl, FocusedField};

    fn save(disabled: bool, other_empty_required: u64) -> CommitControl {
        CommitControl {
            name: "Save".to_string(),
            disabled,
            other_empty_required,
        }
    }

    fn field(descriptor: &str, value: Option<&str>) -> FocusedField {
        FocusedField {
            descriptor: descriptor.to_string(),
            value: value.map(String::from),
        }
    }

    #[test]
    fn unmoved_disabled_save_warns() {
        let w = commit_control_warning(Some(&save(true, 0)), Some(&save(true, 0)));
        assert!(w.unwrap().contains("did not react"));
    }

    #[test]
    fn save_that_enabled_or_waits_on_other_fields_is_quiet() {
        assert!(commit_control_warning(Some(&save(true, 0)), Some(&save(false, 0))).is_none());
        assert!(commit_control_warning(Some(&save(false, 0)), Some(&save(false, 0))).is_none());
        // Another required field is still empty: that explains the disabled Save.
        assert!(commit_control_warning(Some(&save(true, 1)), Some(&save(true, 1))).is_none());
        assert!(commit_control_warning(None, Some(&save(true, 0))).is_none());
    }

    #[test]
    fn keyboard_type_into_unchanged_field_fails() {
        let f = field("input#q", Some("old"));
        let err = keyboard_type_verdict("new", Some(&f), Some(&f)).unwrap_err();
        assert!(err.contains("keyboard type did not take"), "{err}");
    }

    #[test]
    fn keyboard_type_that_landed_is_quiet() {
        let before = field("input#q", Some("old"));
        let after = field("input#q", Some("oldnew"));
        assert_eq!(
            keyboard_type_verdict("new", Some(&before), Some(&after)),
            Ok(None)
        );
    }

    #[test]
    fn keyboard_type_without_a_text_field_warns() {
        let none = field("none", None);
        let w = keyboard_type_verdict("abc", Some(&none), Some(&none)).unwrap();
        assert!(w.unwrap().contains("nothing had keyboard focus"));
        let div = field("div#app", None);
        let w = keyboard_type_verdict("abc", Some(&div), Some(&div)).unwrap();
        assert!(w.unwrap().contains("not a text field"));
    }

    #[test]
    fn enter_tab_and_whitespace_are_not_judged() {
        let f = field("input#q", Some("x"));
        assert_eq!(keyboard_type_verdict("a\n", Some(&f), Some(&f)), Ok(None));
        assert_eq!(keyboard_type_verdict("\t", Some(&f), Some(&f)), Ok(None));
        assert_eq!(keyboard_type_verdict("  ", Some(&f), Some(&f)), Ok(None));
    }
}

#[cfg(test)]
mod hidden_page_tests {
    use super::{
        await_input_drawing_frames, keep_hidden_value, restore_rendering_if_hidden,
        restore_rendering_with, visibility_reply_is_hidden, Blur,
    };
    use crate::native::cdp::client::CdpClient;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn only_a_hidden_reply_counts_as_hidden() {
        let reply = |v: Value| json!({ "result": { "type": "string", "value": v } });
        assert!(visibility_reply_is_hidden(&reply(json!("hidden"))));
        assert!(!visibility_reply_is_hidden(&reply(json!("visible"))));
        assert!(!visibility_reply_is_hidden(&reply(json!("prerender"))));
        assert!(!visibility_reply_is_hidden(&reply(json!(null))));
        assert!(!visibility_reply_is_hidden(&json!({})));
    }

    type Seen = Arc<Mutex<Vec<(String, Value)>>>;

    /// A fake page answering `document.visibilityState` with `state`; returns
    /// the client and every `(method, params)` it was sent.
    async fn fake_page(state: &'static str) -> (CdpClient, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let cmd: Value = serde_json::from_str(&text).unwrap();
                let method = cmd["method"].as_str().unwrap_or("").to_string();
                log.lock()
                    .unwrap()
                    .push((method.clone(), cmd["params"].clone()));
                let result = match method.as_str() {
                    "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"main"}}}),
                    "Page.createIsolatedWorld" => json!({"executionContextId":42}),
                    "Runtime.evaluate" => {
                        assert_eq!(cmd["params"]["contextId"], 42);
                        json!({ "result": { "type": "string", "value": state } })
                    }
                    _ => json!({}),
                };
                let reply =
                    json!({ "id": cmd["id"], "result": result, "sessionId": cmd["sessionId"] });
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let client = CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap();
        (client, seen)
    }

    /// A hidden page gets focus emulation turned off and on again (sending
    /// `true` alone is ignored by Chrome), on the page's own session.
    #[tokio::test]
    async fn a_hidden_page_has_focus_emulation_reasserted() {
        let (client, seen) = fake_page("hidden").await;
        assert!(restore_rendering_if_hidden(&client, "S1").await);
        let seen = seen.lock().unwrap().clone();
        // The isolated world chrome-use reads from is set up first (quiet_dom).
        let seen: Vec<_> = seen
            .into_iter()
            .filter(|(m, _)| !m.starts_with("Page."))
            .collect();
        let methods: Vec<&str> = seen.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            methods,
            [
                "Runtime.evaluate",
                "Emulation.setFocusEmulationEnabled",
                "Emulation.setFocusEmulationEnabled"
            ]
        );
        assert_eq!(seen[1].1["enabled"], json!(false));
        assert_eq!(seen[2].1["enabled"], json!(true));
    }

    /// A visible page (the normal case for a background tab) costs one
    /// evaluate and nothing else: no focus/blur churn for the page to see.
    #[tokio::test]
    async fn a_visible_page_is_left_alone() {
        let (client, seen) = fake_page("visible").await;
        assert!(!restore_rendering_if_hidden(&client, "S1").await);
        let seen = seen.lock().unwrap().clone();
        let methods: Vec<&str> = seen
            .iter()
            .map(|(m, _)| m.as_str())
            .filter(|m| !m.starts_with("Page."))
            .collect();
        assert_eq!(methods, ["Runtime.evaluate"]);
    }

    /// The commands a test page was sent, without the isolated-world setup.
    fn sent(seen: &Seen) -> Vec<(String, Value)> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m != "Page.getFrameTree" && m != "Page.createIsolatedWorld")
            .cloned()
            .collect()
    }

    /// Kept hidden, a hidden page gets one frame drawn and is never shown:
    /// no focus emulation, and no blur of its focused field.
    #[tokio::test]
    async fn kept_hidden_a_hidden_page_gets_a_frame_and_stays_hidden() {
        let (client, seen) = fake_page("hidden").await;
        assert!(!restore_rendering_with(&client, "S1", Blur::UnlessAt(10.0, 20.0), true).await);
        let sent = sent(&seen);
        let methods: Vec<&str> = sent.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["Runtime.evaluate", "Page.captureScreenshot"]);
        assert_eq!(sent[0].1["expression"], json!("document.visibilityState"));
    }

    /// Kept hidden, a visible page costs the one evaluate, as without it.
    #[tokio::test]
    async fn kept_hidden_a_visible_page_is_left_alone() {
        let (client, seen) = fake_page("visible").await;
        assert!(!restore_rendering_with(&client, "S1", Blur::Any, true).await);
        let methods: Vec<String> = sent(&seen).into_iter().map(|(m, _)| m).collect();
        assert_eq!(methods, ["Runtime.evaluate"]);
    }

    /// A fake hidden page that, like Chrome, answers a mouse event only once
    /// a frame has been drawn (`Page.captureScreenshot`).
    async fn fake_page_answering_mouse_after_a_frame() -> (CdpClient, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut held: Option<Value> = None;
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let cmd: Value = serde_json::from_str(&text).unwrap();
                let method = cmd["method"].as_str().unwrap_or("").to_string();
                log.lock()
                    .unwrap()
                    .push((method.clone(), cmd["params"].clone()));
                let reply = |cmd: &Value| json!({ "id": cmd["id"], "result": {}, "sessionId": cmd["sessionId"] });
                if method == "Input.dispatchMouseEvent" {
                    held = Some(cmd);
                    continue;
                }
                ws.send(Message::Text(reply(&cmd).to_string().into()))
                    .await
                    .unwrap();
                if method == "Page.captureScreenshot" {
                    if let Some(mouse) = held.take() {
                        ws.send(Message::Text(reply(&mouse).to_string().into()))
                            .await
                            .unwrap();
                    }
                }
            }
        });
        let client = CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap();
        (client, seen)
    }

    fn mouse_move() -> Option<Value> {
        Some(json!({ "type": "mouseMoved", "x": 10, "y": 20 }))
    }

    /// A mouse event held until the page draws is answered after one frame.
    #[tokio::test]
    async fn a_mouse_event_waiting_for_a_frame_gets_one() {
        let (client, seen) = fake_page_answering_mouse_after_a_frame().await;
        let started = std::time::Instant::now();
        let answer = await_input_drawing_frames(
            &client,
            "S1",
            client.send_command("Input.dispatchMouseEvent", mouse_move(), Some("S1")),
        )
        .await;
        assert!(answer.is_ok(), "{answer:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let methods: Vec<String> = sent(&seen).into_iter().map(|(m, _)| m).collect();
        assert_eq!(methods[0], "Input.dispatchMouseEvent");
        assert!(methods[1..].iter().all(|m| m == "Page.captureScreenshot"));
        assert!(methods.len() >= 2, "{methods:?}");
    }

    #[test]
    fn keep_hidden_takes_one_or_true() {
        assert!(keep_hidden_value(Some("1")));
        assert!(keep_hidden_value(Some("true")));
        assert!(keep_hidden_value(Some("TRUE")));
        assert!(!keep_hidden_value(Some("0")));
        assert!(!keep_hidden_value(Some("")));
        assert!(!keep_hidden_value(None));
    }
}

#[cfg(test)]
mod stale_fill_tests {
    use super::fill_reporting;
    use crate::native::cdp::client::CdpClient;
    use crate::native::element::RefMap;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    /// When the first element handle (`obj-1`) stops resolving.
    #[derive(Clone, Copy)]
    enum Stale {
        /// After the trusted insert landed: the case the comparison run hit.
        AfterInsert,
        /// Before anything was written.
        FromTheStart,
    }

    /// How reads on the re-resolved handle (`obj-2`) answer.
    #[derive(Clone, Copy, Debug)]
    enum FreshRead {
        Works,
        /// The read itself fails at the CDP level.
        CdpError,
        /// The page-side read reports it could not read the field.
        NotOk,
        /// The read answers without a value.
        Missing,
    }

    #[derive(Default)]
    struct Page {
        value: String,
        inserts: usize,
        resolves: usize,
        /// Calls of the page-side fill function on any handle.
        fills: usize,
    }

    /// A fake page with one text field. Each selector lookup mints a fresh
    /// handle (`obj-1`, `obj-2`, ...); `obj-1` goes stale as `stale` says,
    /// answering the way Chrome does: "Could not find object with given id".
    async fn fake_page(stale: Stale) -> (CdpClient, Arc<Mutex<Page>>) {
        fake_page_reading(stale, FreshRead::Works).await
    }

    async fn fake_page_reading(
        stale: Stale,
        fresh_read: FreshRead,
    ) -> (CdpClient, Arc<Mutex<Page>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let page = Arc::new(Mutex::new(Page::default()));
        let state = page.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let cmd: Value = serde_json::from_str(&text).unwrap();
                let method = cmd["method"].as_str().unwrap_or("");
                let p = &cmd["params"];
                let reply: Result<Value, &str> = {
                    let mut s = state.lock().unwrap();
                    match method {
                        "Page.getFrameTree" => Ok(json!({"frameTree":{"frame":{"id":"main"}}})),
                        "Page.createIsolatedWorld" => Ok(json!({"executionContextId":42})),
                        "Runtime.evaluate" if p["returnByValue"] == json!(false) => {
                            s.resolves += 1;
                            Ok(json!({ "result": { "type": "object",
                            "objectId": format!("obj-{}", s.resolves) } }))
                        }
                        "Runtime.evaluate" => {
                            Ok(json!({ "result": { "type": "boolean", "value": true } }))
                        }
                        "Input.insertText" => {
                            s.value = p["text"].as_str().unwrap_or("").to_string();
                            s.inserts += 1;
                            Ok(json!({}))
                        }
                        "Runtime.callFunctionOn" => {
                            let stale_now = p["objectId"] == json!("obj-1")
                                && match stale {
                                    Stale::AfterInsert => s.inserts > 0,
                                    Stale::FromTheStart => true,
                                };
                            let f = p["functionDeclaration"].as_str().unwrap_or("");
                            if stale_now {
                                Err("Could not find object with given id")
                            } else if f.contains("const v = ") {
                                // The page-side half of fill: focused + selected.
                                s.fills += 1;
                                Ok(
                                    json!({ "result": { "type": "string", "value": "input-trusted" } }),
                                )
                            } else if p["objectId"] == json!("obj-2") {
                                match fresh_read {
                                    FreshRead::Works => Ok(json!({ "result": { "type": "object",
                                        "value": { "ok": true, "value": s.value } } })),
                                    FreshRead::CdpError => Err("Execution context was destroyed."),
                                    FreshRead::NotOk => Ok(json!({ "result": { "type": "object",
                                        "value": { "ok": false } } })),
                                    FreshRead::Missing => Ok(json!({ "result": { "type": "object",
                                        "value": { "ok": true } } })),
                                }
                            } else {
                                // Reads (and the blur tail, whose answer is ignored).
                                Ok(json!({ "result": { "type": "object",
                                "value": { "ok": true, "value": s.value } } }))
                            }
                        }
                        _ => Ok(json!({})),
                    }
                };
                let msg = match reply {
                    Ok(result) => {
                        json!({ "id": cmd["id"], "result": result, "sessionId": cmd["sessionId"] })
                    }
                    Err(e) => json!({ "id": cmd["id"], "error": { "code": -32000, "message": e },
                        "sessionId": cmd["sessionId"] }),
                };
                ws.send(Message::Text(msg.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let client = CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap();
        (client, page)
    }

    /// The handle died after the text went in: the field already holds the
    /// value, so it is reported, not typed a second time.
    #[tokio::test]
    async fn a_handle_lost_after_the_insert_is_not_typed_twice() {
        let (client, page) = fake_page(Stale::AfterInsert).await;
        let out = fill_reporting(
            &client,
            "S1",
            &RefMap::new(),
            "#email",
            "alex@example.invalid",
            &HashMap::new(),
        )
        .await
        .expect("a field that holds the value is a success");
        let p = page.lock().unwrap();
        assert_eq!(p.inserts, 1, "must not re-type");
        assert_eq!(p.value, "alex@example.invalid");
        assert_eq!(p.resolves, 2, "re-resolved exactly once");
        assert_eq!(out.engine, "reread");
        let w = out.warning.expect("the stale handle must be reported");
        assert!(w.contains("not re-typed"), "{w}");
    }

    /// The handle died before anything was written: re-resolve, see the field
    /// does not hold the value, and fill exactly once.
    #[tokio::test]
    async fn a_handle_lost_before_the_insert_is_filled_once() {
        let (client, page) = fake_page(Stale::FromTheStart).await;
        let out = fill_reporting(
            &client,
            "S1",
            &RefMap::new(),
            "#email",
            "alex@example.invalid",
            &HashMap::new(),
        )
        .await
        .expect("the second handle works");
        let p = page.lock().unwrap();
        assert_eq!(p.inserts, 1);
        assert_eq!(p.value, "alex@example.invalid");
        assert_eq!(p.resolves, 2);
        let w = out.warning.expect("the retry must be reported");
        assert!(w.contains("filled once more"), "{w}");
    }

    /// A re-resolved field whose value cannot be read is unknown, not
    /// different: nothing is written again and the command fails, saying how
    /// to check. Covers a CDP error on the read, `ok:false`, and a missing value,
    /// whether or not the first attempt had already inserted the text.
    #[tokio::test]
    async fn an_unreadable_field_after_a_stale_handle_is_never_written_again() {
        for stale in [Stale::AfterInsert, Stale::FromTheStart] {
            for read in [FreshRead::CdpError, FreshRead::NotOk, FreshRead::Missing] {
                let (client, page) = fake_page_reading(stale, read).await;
                let err = fill_reporting(
                    &client,
                    "S1",
                    &RefMap::new(),
                    "#email",
                    "alex@example.invalid",
                    &HashMap::new(),
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("{read:?}: an unknown value must fail"));
                let p = page.lock().unwrap();
                let (inserts, fills) = match stale {
                    Stale::AfterInsert => (1, 1),
                    Stale::FromTheStart => (0, 0),
                };
                assert_eq!(p.inserts, inserts, "{read:?}: no second insert");
                assert_eq!(p.fills, fills, "{read:?}: no fill on the fresh handle");
                assert_eq!(p.resolves, 2, "{read:?}: re-resolved exactly once");
                assert!(err.contains("value is unknown"), "{read:?}: {err}");
                assert!(err.contains("get value #email"), "{read:?}: {err}");
            }
        }
    }
}

#[cfg(test)]
mod hover_tests {
    //! Issue #500: a hover is reported done only when the page confirms it.
    use super::{hover_outcome, hover_refusal, order_hover_points, parse_hover_check, HoverCheck};

    /// A fake CDP endpoint that records every method (with its objectId) and
    /// can hold the reply to the first `Runtime.callFunctionOn` forever.
    async fn recorder_cleanup_fake(
        hold_first_call: bool,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use futures_util::{SinkExt, StreamExt};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let mut held = !hold_first_call;
            while let Some(Ok(msg)) = ws.next().await {
                let Ok(text) = msg.into_text() else { continue };
                let Ok(req) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let method = req["method"].as_str().unwrap_or("").to_string();
                let obj = req["params"]["objectId"].as_str().unwrap_or("").to_string();
                log.lock().unwrap().push(format!("{method} {obj}"));
                if method == "Runtime.callFunctionOn" && !held {
                    // Never answered: the cleanup await is pending here.
                    held = true;
                    continue;
                }
                let mut reply = serde_json::json!({ "id": req["id"], "result": {} });
                if let Some(sid) = req.get("sessionId") {
                    reply["sessionId"] = sid.clone();
                }
                let msg = tokio_tungstenite::tungstenite::Message::Text(reply.to_string());
                if ws.send(msg).await.is_err() {
                    return;
                }
            }
        });
        (format!("ws://127.0.0.1:{port}/devtools/browser/fake"), seen)
    }

    async fn released(seen: &std::sync::Mutex<Vec<String>>, id: &str) -> bool {
        for _ in 0..100 {
            if seen
                .lock()
                .unwrap()
                .iter()
                .any(|l| l == &format!("Runtime.releaseObject {id}"))
            {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        false
    }

    /// #509 review: cancelled *during* the cleanup await (the stop call is
    /// pending when the command future is dropped), the RemoteObject must
    /// still be released by the guard's Drop backstop. With the id taken
    /// before the await, Drop found nothing and the object leaked.
    #[tokio::test]
    async fn a_cancelled_cleanup_still_releases_the_recorder() {
        let (url, seen) = recorder_cleanup_fake(true).await;
        let client = std::sync::Arc::new(super::CdpClient::connect(&url).await.unwrap());
        let guard = super::RecorderGuard {
            client: client.clone(),
            session: "S1".to_string(),
            object_id: Some("rec-1".to_string()),
        };
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(200), guard.finish()).await;
        assert!(
            cancelled.is_err(),
            "the held stop call should keep finish pending"
        );
        assert!(
            released(&seen, "rec-1").await,
            "no backstop release after cancelling mid-cleanup: {:?}",
            seen.lock().unwrap()
        );
    }

    /// The counterpart: cancelled before cleanup started (while the move was
    /// pending), the guard is simply dropped and Drop releases.
    #[tokio::test]
    async fn a_guard_dropped_before_cleanup_releases_the_recorder() {
        let (url, seen) = recorder_cleanup_fake(false).await;
        let client = std::sync::Arc::new(super::CdpClient::connect(&url).await.unwrap());
        let guard = super::RecorderGuard {
            client: client.clone(),
            session: "S1".to_string(),
            object_id: Some("rec-2".to_string()),
        };
        drop(guard);
        assert!(released(&seen, "rec-2").await, "{:?}", seen.lock().unwrap());
    }

    /// A normal finish releases exactly once and leaves nothing for Drop.
    #[tokio::test]
    async fn a_finished_cleanup_releases_once() {
        let (url, seen) = recorder_cleanup_fake(false).await;
        let client = std::sync::Arc::new(super::CdpClient::connect(&url).await.unwrap());
        let guard = super::RecorderGuard {
            client: client.clone(),
            session: "S1".to_string(),
            object_id: Some("rec-3".to_string()),
        };
        guard.finish().await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let n = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|l| *l == "Runtime.releaseObject rec-3")
            .count();
        assert_eq!(n, 1, "{:?}", seen.lock().unwrap());
    }

    /// A pointer resting on the first hit point gets no event from a move
    /// there, so the second hit point (inside the target) goes first. With a
    /// single point nothing else is tried: the pointer never leaves the
    /// target to provoke an event.
    #[test]
    fn resting_pointer_moves_to_the_other_hit_point_first() {
        let pts = [(10.0, 10.0), (10.0, 30.0)];
        assert_eq!(
            order_hover_points(&pts, Some((10.2, 9.9))),
            vec![(10.0, 30.0), (10.0, 10.0)]
        );
        assert_eq!(order_hover_points(&pts, Some((50.0, 50.0))), pts.to_vec());
        assert_eq!(order_hover_points(&pts, None), pts.to_vec());
        assert_eq!(
            order_hover_points(&pts[..1], Some((10.0, 10.0))),
            vec![(10.0, 10.0)]
        );
    }

    #[test]
    fn ancestor_delivery_is_reported_as_the_ancestor_not_the_target() {
        let out = hover_outcome(
            "#f2 img",
            (1.0, 2.0),
            Some("<div id=\"f2\">"),
            HoverCheck::Hovered,
        )
        .unwrap();
        assert_eq!(out.received_by.as_deref(), Some("<div id=\"f2\">"));
        let plain = hover_outcome("#a", (1.0, 2.0), None, HoverCheck::Hovered).unwrap();
        assert!(plain.received_by.is_none());
    }

    #[test]
    fn transformed_frame_is_refused_before_anything_is_sent() {
        let msg = hover_refusal(
            "@e3",
            &serde_json::json!({ "error": "transformed-frame", "frame": "<iframe>" }),
        )
        .unwrap();
        assert!(msg.starts_with("hover refused"), "{msg}");
        assert!(msg.contains("nothing was sent"), "{msg}");
    }
    use serde_json::json;

    #[test]
    fn hover_probe_reply_is_read_three_ways() {
        let ok = json!({ "result": { "value": { "hovered": true, "under": "<img>" } } });
        assert_eq!(parse_hover_check(Ok(ok)), HoverCheck::Hovered);
        let no =
            json!({ "result": { "value": { "hovered": false, "under": "<div id=\"cover\">" } } });
        assert_eq!(
            parse_hover_check(Ok(no)),
            HoverCheck::NotHovered {
                under: "<div id=\"cover\">".to_string()
            }
        );
        // A probe that threw or never answered proves nothing either way.
        let threw = json!({ "exceptionDetails": { "text": "Uncaught" } });
        assert!(matches!(
            parse_hover_check(Ok(threw)),
            HoverCheck::Unknown(_)
        ));
        assert!(matches!(
            parse_hover_check(Err("Session closed".into())),
            HoverCheck::Unknown(_)
        ));
        assert!(matches!(
            parse_hover_check(Ok(json!({ "result": {} }))),
            HoverCheck::Unknown(_)
        ));
    }

    /// The false success of #500: the move went out, no trusted event landed
    /// on the target. That has to be an error, never a `✓ Done`.
    #[test]
    fn contradicted_hover_is_an_error_naming_what_is_under_the_pointer() {
        let err = hover_outcome(
            ".figure img",
            (60.0, 120.0),
            None,
            HoverCheck::NotHovered {
                under: "<div id=\"cover\">".to_string(),
            },
        )
        .unwrap_err();
        assert!(err.contains("did not take effect"), "{err}");
        assert!(err.contains(".figure img"), "{err}");
        assert!(err.contains("<div id=\"cover\">"), "{err}");
    }

    #[test]
    fn confirmed_hover_is_verified_without_a_warning() {
        let out = hover_outcome("#a", (1.0, 2.0), None, HoverCheck::Hovered).unwrap();
        assert!(out.verified);
        assert_eq!(out.dispatch, "pointer");
        assert_eq!(out.point, Some((1.0, 2.0)));
        assert!(out.warning.is_none());
    }

    #[test]
    fn unreadable_probe_is_success_marked_unverified() {
        let out = hover_outcome("#a", (1.0, 2.0), None, HoverCheck::Unknown("x".into())).unwrap();
        assert!(!out.verified);
        assert!(out.warning.unwrap().contains("unverified"));
    }

    #[test]
    fn pointer_events_none_target_says_the_ancestor_was_hovered() {
        let out = hover_outcome(
            "#f2 img",
            (1.0, 2.0),
            Some("<div class=\"figure\">"),
            HoverCheck::Hovered,
        )
        .unwrap();
        assert!(out.verified);
        let w = out.warning.unwrap();
        assert!(w.contains("pointer-events:none"), "{w}");
        assert!(w.contains("<div class=\"figure\">"), "{w}");
    }

    #[test]
    fn hit_test_refusals_name_the_reason() {
        let covered = hover_refusal(
            "#f1",
            &json!({ "error": "covered", "cover": "<div id=\"cover\">" }),
        )
        .unwrap();
        assert!(covered.starts_with("hover refused"), "{covered}");
        assert!(covered.contains("<div id=\"cover\">"), "{covered}");
        let hidden = hover_refusal("#f1", &json!({ "error": "no-box" })).unwrap();
        assert!(hidden.contains("no visible box"), "{hidden}");
        assert!(hover_refusal("#f1", &json!({ "x": 1, "y": 2, "gx": 1, "gy": 2 })).is_none());
    }
}

#[cfg(test)]
mod rich_text_tests {
    use super::*;

    /// Douyin's description editor ends each line with U+200B: a write that
    /// took was reported as a failed fill.
    #[test]
    fn zero_width_padding_is_not_a_failed_fill() {
        let written =
            "从1912年溥仪退位到1949年，用地图串起民国时期的军阀势力变迁。\n#少帅 #民国军阀";
        let read = "从1912年溥仪退位到1949年，用地图串起民国时期的军阀势力变迁。\u{200b}\n#少帅 #民国军阀\u{200b}";
        assert!(fill_values_match(written, read, "contenteditable"));
        // A lost character is still a failure.
        let short =
            "从1912年溥仪退位到1949年，用地图串起民国时期的军阀势力变迁。\u{200b}\n#少帅 #民国军";
        assert!(!fill_values_match(written, short, "contenteditable"));
        // Plain inputs keep exact comparison.
        assert!(!fill_values_match("ab", "ab\u{200b}", "input"));
    }

    #[test]
    fn a_formatted_rich_text_fill_says_so() {
        let w = reformatted_warning("a\nb", "a\u{200b}\nb\u{200b}", "contenteditable").unwrap();
        assert!(w.contains("the editor formatted the text"), "{w}");
        let w = reformatted_warning("1234", "12 / 34", "input").unwrap();
        assert!(w.contains("the page reformatted the value"), "{w}");
        assert!(reformatted_warning("x", "x", "contenteditable").is_none());
    }

    /// Topics committed by a typed space come back wrapped in U+200B and NBSP.
    #[test]
    fn committed_topics_still_contain_what_was_typed() {
        let typed = " #民国历史 #历史地图 #中国近代史 ";
        let read = "从1912年溥仪退位到1949年。 \u{200b}\u{a0}#少帅\u{a0} \u{200b}\u{a0}#民国历史\u{a0} \u{200b}\u{a0}#历史地图\u{a0} \u{200b}\u{a0}#中国近代史\u{a0} \u{200b}";
        assert!(type_read_back_warning(typed, read).is_none());
        assert!(type_read_back_warning("#民国历史 #世界地图", read).is_some());
    }
}

#[cfg(test)]
#[path = "contenteditable_fill_tests.rs"]
mod contenteditable_fill_tests;

#[cfg(test)]
#[path = "monaco_clipboard_tests.rs"]
mod monaco_clipboard_tests;

#[cfg(test)]
#[path = "click_header_wheel_tests.rs"]
mod click_header_wheel_tests;

#[cfg(test)]
mod select_readback_tests {
    use super::{select_readback_error, PlannedSelectOption};
    use serde_json::json;

    fn want(value: &str, label: &str, duplicate_value: bool) -> PlannedSelectOption {
        PlannedSelectOption {
            value: value.to_string(),
            label: label.to_string(),
            text: label.to_string(),
            duplicate_value,
        }
    }

    #[test]
    fn select_fallback_fails_when_the_field_shows_another_option() {
        let ae = want("AE", "United Arab Emirates", false);
        let shown = json!({ "value": "UM", "label": "U.S. Outlying Islands" });
        let e = select_readback_error(&ae, &shown).unwrap();
        assert!(e.starts_with("select_wrong_option:"), "{e}");
        assert!(e.contains("U.S. Outlying Islands"), "{e}");
        let e = select_readback_error(&ae, &json!(null)).unwrap();
        assert!(e.starts_with("select_unconfirmed:"), "{e}");
        let ok = json!({ "value": "AE", "label": "United Arab Emirates", "index": 2 });
        assert_eq!(select_readback_error(&ae, &ok), None);
    }

    #[test]
    fn select_fallback_rejects_duplicate_value_wrong_option() {
        let jp = want("dup", "日本", true);
        let english_shown = json!({
            "value": "dup",
            "index": 1,
            "label": "English",
            "normLabel": "English",
            "text": "English",
            "duplicateValue": true,
        });
        let e = select_readback_error(&jp, &english_shown).unwrap();
        assert!(e.starts_with("select_wrong_option:"), "{e}");
        assert!(e.contains("日本"), "{e}");
        assert!(e.contains("English"), "{e}");

        // Selecting the earlier duplicate option that the setter actually picked still passes.
        let en = want("dup", "English", true);
        assert_eq!(select_readback_error(&en, &english_shown), None);

        // Normalized whitespace in a duplicate-value option label still passes.
        let spaced = json!({
            "value": "dup",
            "index": 1,
            "label": "United   States",
            "normLabel": "United States",
            "text": "United States",
            "duplicateValue": true,
        });
        assert_eq!(
            select_readback_error(&want("dup", "United States", true), &spaced),
            None
        );

        // Unselected field (selectedIndex == -1) with empty value is rejected.
        let none_selected = json!({
            "value": "",
            "index": -1,
            "label": "",
            "normLabel": "",
            "text": "",
            "duplicateValue": false,
        });
        let e = select_readback_error(&want("", "Choose...", false), &none_selected).unwrap();
        assert!(e.starts_with("select_wrong_option:"), "{e}");
    }
}

#[cfg(test)]
mod click_retry_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn only_a_click_stopped_before_any_button_was_sent_is_retried() {
        assert!(click_stopped_safely_to_retry(
            "click stopped before press: original target no longer owns the click point; no \
             mouse button was sent. Observe the page before trying again."
        ));
        for no in [
            "click stopped before press: the original document changed or could not be \
             confirmed; no mouse button was sent",
            "action_outcome_unknown: click header recovery stopped after input was attempted \
             (x). Chrome may still be handling it; no mouse button was sent.",
            "Ref e9 is occluded by DIV at the click point",
        ] {
            assert!(!click_stopped_safely_to_retry(no), "{no}");
        }
    }

    async fn run_retry_fixture(
        navigate_after_first_mismatch: bool,
        omit_loader_id: bool,
    ) -> (Result<ClickOutcome, String>, Vec<Value>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut guard_calls = 0usize;
            let mut navigated = false;
            while let Some(Ok(Message::Text(raw))) = ws.next().await {
                let request: Value = serde_json::from_str(&raw).unwrap();
                seen.lock().unwrap().push(request.clone());
                let method = request["method"].as_str().unwrap_or("");
                let result = match method {
                    "Page.getFrameTree" => {
                        if omit_loader_id {
                            json!({"frameTree":{"frame":{"id":"frame","url":"https://a.test/"}}})
                        } else {
                            json!({"frameTree":{"frame":{
                                "id":"frame",
                                "loaderId": if navigated { "loader-b" } else { "loader-a" },
                                "url": if navigated { "https://b.test/" } else { "https://a.test/" }
                            }}})
                        }
                    }
                    "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
                    "Runtime.evaluate" => {
                        let expr = request["params"]["expression"].as_str().unwrap_or("");
                        let by_value = request["params"]["returnByValue"]
                            .as_bool()
                            .unwrap_or(false);
                        if !by_value {
                            json!({"result":{"type":"object","subtype":"node","objectId":"btn-1"}})
                        } else if expr.contains("visibilityState") {
                            json!({"result":{"type":"string","value":"visible"}})
                        } else if expr.contains("elementFromPoint") {
                            json!({"result":{"type":"boolean","value":false}})
                        } else if expr.contains("getBoundingClientRect") {
                            json!({"result":{"type":"object","value":{"x":120.0,"y":240.0,"w":80.0,"h":30.0}}})
                        } else {
                            json!({"result":{"type":"undefined"}})
                        }
                    }
                    "Runtime.callFunctionOn" => {
                        let func = request["params"]["functionDeclaration"]
                            .as_str()
                            .unwrap_or("");
                        if func == CLICK_TARGET_GUARD_JS {
                            guard_calls += 1;
                            if guard_calls == 1 {
                                if navigate_after_first_mismatch {
                                    navigated = true;
                                }
                                json!({"result":{"type":"string","value":"original target no longer owns the click point"}})
                            } else {
                                json!({"result":{"type":"boolean","value":true}})
                            }
                        } else if func == SCROLL_AND_PROBE_DISABLED_JS {
                            json!({"result":{"type":"string","value":""}})
                        } else if func.contains("w===w.top") {
                            json!({"result":{"type":"object","subtype":"null","value":null}})
                        } else {
                            json!({"result":{"type":"boolean","value":true}})
                        }
                    }
                    "Input.dispatchMouseEvent" => json!({}),
                    _ => json!({}),
                };
                if ws
                    .send(Message::Text(
                        json!({"id":request["id"],"result":result}).to_string(),
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let ref_map = RefMap::new();
        let iframes = HashMap::new();
        let outcome = click_reporting_inner(
            &client, "session", &ref_map, "#save", "left", 1, &iframes, true, true,
        )
        .await;
        server.abort();
        let commands = log.lock().unwrap().clone();
        (outcome, commands)
    }

    #[tokio::test]
    async fn click_retry_stops_without_resolving_or_pressing_after_navigation() {
        let (outcome, commands) = run_retry_fixture(true, false).await;
        let err = outcome.unwrap_err();
        assert!(
            err.contains("original document changed"),
            "expected document-changed refusal, got: {err}"
        );
        let presses = commands
            .iter()
            .filter(|c| {
                c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mousePressed"
            })
            .count();
        assert_eq!(presses, 0, "no mouse press may be sent after navigation");
        let selector_lookups = commands
            .iter()
            .filter(|c| {
                c["method"] == "Runtime.evaluate" && c["params"]["returnByValue"] == json!(false)
            })
            .count();
        assert_eq!(
            selector_lookups, 1,
            "selector must not be re-resolved on the new document"
        );
    }

    #[tokio::test]
    async fn click_retry_succeeds_on_same_document_layout_shift() {
        let (outcome, commands) = run_retry_fixture(false, false).await;
        assert!(
            outcome.is_ok(),
            "expected retry to succeed, got: {outcome:?}"
        );
        let presses = commands
            .iter()
            .filter(|c| {
                c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mousePressed"
            })
            .count();
        assert_eq!(presses, 1, "expected exactly one mouse press after retry");
    }

    #[tokio::test]
    async fn click_retry_refuses_when_document_identity_is_unavailable() {
        let (outcome, commands) = run_retry_fixture(false, true).await;
        let err = outcome.unwrap_err();
        assert!(
            err.contains("original target no longer owns the click point"),
            "got: {err}"
        );
        let presses = commands
            .iter()
            .filter(|c| {
                c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mousePressed"
            })
            .count();
        assert_eq!(presses, 0, "must not retry without document identity");
    }
}
