use super::*;

// Keep the first-tab setup error contract when the original command never replies.
const SETUP_TIMEOUT: &str = "setting up the new tab did not finish in time";

fn blank(value: &Value) -> bool {
    matches!(value.as_str(), Some("") | Some("about:blank"))
}

// Match the method that timed out, independently of the relay's timeout budget
// and diagnostics. Other CDP methods and nested permission errors are ineligible.
fn page_enable_timed_out(error: &str) -> bool {
    error
        .strip_prefix("CDP error (Page.enable): relay timeout after ")
        .and_then(|message| message.split_once(": "))
        .is_some_and(|(_, command)| command.starts_with("chrome.debugger.sendCommand(Page.enable)"))
}

fn listed(state: &Value, key: &str, tab: i64) -> Result<bool, String> {
    let ids = state[key]
        .as_array()
        .ok_or_else(|| format!("{key} is unavailable"))?;
    if ids.iter().any(|id| id.as_i64().is_none_or(|id| id < 0)) {
        return Err(format!("{key} contains an invalid tab id"));
    }
    Ok(ids.contains(&json!(tab)))
}

impl BrowserManager {
    pub(super) async fn enable_new_tab_domains(
        &self,
        target: &str,
        session: &str,
        initial_url: &str,
        activate: bool,
        deadline: tokio::time::Instant,
    ) -> Result<(), String> {
        if activate || initial_url != "about:blank" || !self.via_relay() {
            return self.enable_domains(session).await;
        }
        self.enable_created_domains(target, session, initial_url, deadline)
            .await
    }

    pub(super) async fn enable_created_domains(
        &self,
        target: &str,
        session: &str,
        initial_url: &str,
        deadline: tokio::time::Instant,
    ) -> Result<(), String> {
        if tokio::time::Instant::now() >= deadline {
            return Err(SETUP_TIMEOUT.into());
        }
        let mut initial_error = None;
        let setup = async {
            match self.enable_domains(session).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if !self.via_relay()
                        || initial_url != "about:blank"
                        || !self.created_targets.contains(target)
                        || self.adopted_targets.contains(target)
                        || !page_enable_timed_out(&error)
                    {
                        return Err(error);
                    }
                    initial_error = Some(error);
                }
            }
            self.initialize_blank_target(target, session, deadline)
                .await?;
            self.enable_domains(session).await
        };
        match tokio::time::timeout_at(deadline, setup).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => match initial_error {
                Some(original) => Err(format!(
                    "{original} Fresh blank target recovery failed: {error}"
                )),
                None => Err(error),
            },
            Err(_) => match initial_error {
                Some(original) => Err(format!(
                    "{original} Fresh blank target recovery exceeded the initialization deadline."
                )),
                None => Err(SETUP_TIMEOUT.into()),
            },
        }
    }

    async fn initialize_blank_target(
        &self,
        target: &str,
        session: &str,
        deadline: tokio::time::Instant,
    ) -> Result<(), String> {
        let tab = relay_chrome_tab_id(session).ok_or("new tab has no exact Chrome tab id")?;
        let presence = self
            .client
            .send_command(
                "ABExt.tabPresence",
                Some(json!({"targetId":target,"tabId":tab})),
                None,
            )
            .await?;
        if presence["tabPresenceVersion"] != 1
            || presence["targetId"] != target
            || presence["tabId"] != tab
            || presence["presence"] != "present"
        {
            return Err("new tab target identity could not be verified".into());
        }
        let state = self.client.send_command("ABExt.state", None, None).await?;
        if !listed(&state, "ownedTabs", tab)? {
            return Err("new tab is no longer owned by the extension".into());
        }
        if listed(&state, "userTouchedTabs", tab)? {
            return Err("new tab has a touch marker; recovery was not attempted".into());
        }
        let record = self
            .client
            .send_command(
                "ABExt.inspectTab",
                Some(json!({"targetId":target,"sessionId":session})),
                None,
            )
            .await?;
        if record["targetId"] != target
            || record["sessionId"] != session
            || record["chromeTabId"] != tab
            || record["active"] != false
            || record["debuggerAttached"] != true
            || record["discarded"] != false
            || record["frozen"] != false
            || !blank(&record["url"])
            || !blank(&record["committedUrl"])
            || !blank(&record["pendingUrl"])
        {
            return Err(
                "new tab is not the same inactive blank target; recovery was not attempted".into(),
            );
        }
        if state["blankTargetInitializationVersion"] != 1 {
            return Err(
                "update ab-connect to 0.5.110 or later for guarded blank tab recovery".into(),
            );
        }

        // The extension rechecks live ownership, identity and both URLs in the
        // same operation that requests the navigation. Expire the request if
        // it gets stuck in transit or the initialization budget elapses.
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "cannot establish a blank tab recovery deadline")?
            + remaining.min(Duration::from_secs(2));
        let updated = self
            .client
            .send_command(
                "ABExt.initializeBlankTarget",
                Some(json!({
                    "targetId": target,
                    "chromeTabId": tab,
                    "deadlineMs": expires.as_millis() as u64,
                })),
                Some(session),
            )
            .await?;
        if updated["id"] != tab
            || updated["active"] != false
            || !blank(&updated["url"])
            || !updated.get("pendingUrl").is_none_or(blank)
        {
            return Err("blank initialization navigation was not confirmed".into());
        }
        Ok(())
    }
}
