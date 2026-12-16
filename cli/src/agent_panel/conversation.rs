//! Durable conversation intents and events. Backend acceptance and completion
//! are separate states; reconnecting never dispatches an existing message.

use super::attachments::Attachment;
use super::config_transaction::{atomic_write, private_tree};
use super::options::ModelOptions;
use super::redact::Redacted;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_STATE: u64 = 8 * 1024 * 1024;
const MAX_HISTORY: u64 = 128 * 1024 * 1024;
const MAX_EVENT: usize = 64 * 1024;
/// A message's text as JSON in its `user` event, leaving room for the page,
/// attachments and envelope within MAX_EVENT.
const MAX_ENCODED_TEXT: usize = 40 * 1024;
/// Text, page and attachments together as JSON in the `user` event, leaving
/// room for the envelope. Masks that lengthen the page are cut by
/// `redact::fit`.
const MAX_ENCODED_USER: usize = 48 * 1024;
const TOO_LONG_ENCODED: &str =
    "This message is too long to keep in the history once encoded; shorten it or remove control characters";

/// Whether a message, JSON-encoded, fits its history event: its text, and
/// its text with the page and attachments. Control characters take six bytes
/// each when encoded.
fn fits_history(message: &Message) -> bool {
    let text =
        serde_json::to_string(&message.text).is_ok_and(|encoded| encoded.len() <= MAX_ENCODED_TEXT);
    let whole = serde_json::to_string(&serde_json::json!({
        "text": message.text,
        "page": message.page,
        "attachments": message.attachments,
    }))
    .is_ok_and(|encoded| encoded.len() <= MAX_ENCODED_USER);
    text && whole
}

pub(super) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) enum Phase {
    Idle,
    Starting,
    Running,
    WaitingInput,
    Stopping,
    Failed,
    Interrupted,
    RecoveryRequired,
}
impl Phase {
    pub(super) fn busy(&self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::WaitingInput | Self::Stopping
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Message {
    pub id: String,
    pub text: String,
    /// The tab the user was looking at when they sent the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<PageContext>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub skill: Option<super::skill_library::SelectedSkill>,
    /// Set by the host when the message starts after a stopped or recovered
    /// turn, never at accept, and never part of the message's identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<Continuation>,
    /// The user allowed recording this request. Part of the identity only
    /// when set, so earlier ids keep their fingerprints.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub record: bool,
    /// The fork preface of an `afterRecovery` message, set by the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preface: Option<String>,
    /// The user's tab the conversation may drive, set by the host when the
    /// turn starts from the grant live at that moment. Never stored and
    /// never part of the identity: a queued message follows the grant as
    /// it is when it runs, not as it was when it was sent.
    #[serde(skip)]
    pub tab_grant: Option<Box<PageContext>>,
}

/// How a turn relates to the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Continuation {
    AfterStop,
    AfterRecovery,
}

const AFTER_STOP: &str = "[The user stopped the previous request and may have changed the pages. Observe the current page before acting. Do not repeat actions from the stopped request unless this message asks for them.]";

impl Message {
    /// Preserve legacy text-only IDs, while binding rich messages to all inputs.
    pub fn prompt_text(&self) -> String {
        let continuation = match self.continuation {
            Some(Continuation::AfterStop) => format!("{AFTER_STOP}\n\n"),
            Some(Continuation::AfterRecovery) => self
                .preface
                .as_ref()
                .map(|p| format!("{p}\n\n"))
                .unwrap_or_default(),
            None => String::new(),
        };
        let skill = self.skill.as_ref().map(|s| s.preface()).unwrap_or_default();
        let grant = self
            .tab_grant
            .as_ref()
            .map(|g| format!("{}\n\n", g.grant_preface()))
            .unwrap_or_default();
        // The granted tab already says what "this page" is when it is the
        // page the message was sent from.
        let page = self
            .page
            .as_ref()
            .filter(|p| self.tab_grant.as_ref().is_none_or(|g| g.tab_id != p.tab_id))
            .map(|p| format!("{}\n\n", p.preface()))
            .unwrap_or_default();
        format!("{continuation}{skill}{grant}{page}{}", self.text)
    }
    /// The prompt as an agent receives it: `prompt_text` plus where each
    /// attached image lives. The agent gets the pictures as image input too,
    /// but only text survives a handoff to another session (#680).
    pub(super) fn agent_text(&self, workspace: &std::path::Path) -> Result<String, String> {
        let text = self.prompt_text();
        if self.attachments.is_empty() {
            return Ok(text);
        }
        let mut list = String::new();
        for (i, image) in self.attachments.iter().enumerate() {
            list.push_str(&format!(
                "\n{}. {}",
                i + 1,
                image.path(workspace)?.display()
            ));
        }
        Ok(format!(
            "{text}\n\n[Attached images, in order (\"attached image N\" above is item N), also saved as local files on this computer:{list}]"
        ))
    }
    /// Request identity. The rule is the one v1.5.214 used and runs on the
    /// raw input, before any redaction, so retries across the upgrade match.
    pub(super) fn fingerprint(&self) -> Result<String, String> {
        if self.attachments.is_empty() && self.skill.is_none() && !self.record {
            return Ok(hex::encode(Sha256::digest(self.text.as_bytes())));
        }
        let bytes = if self.record {
            serde_json::to_vec(&(
                self.text.as_str(),
                &self.attachments,
                &self.page,
                &self.skill,
                true,
            ))
        } else {
            serde_json::to_vec(&(
                self.text.as_str(),
                &self.attachments,
                &self.page,
                &self.skill,
            ))
        };
        Ok(hex::encode(Sha256::digest(
            bytes.map_err(|_| "Cannot fingerprint message")?,
        )))
    }
    /// The form that is queued, saved and journaled: the page URL without
    /// credentials or token parameters. Identity is taken before this.
    pub(super) fn projected(mut self) -> Self {
        if let Some(page) = &mut self.page {
            page.url = super::redact::url(&page.url);
        }
        self
    }
    /// Whether this message already is its own stored projection, as a
    /// client that only holds the redacted form would send it.
    pub(super) fn is_projection(&self) -> bool {
        self.page
            .as_ref()
            .is_none_or(|page| super::redact::url(&page.url) == page.url)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PageContext {
    pub tab_id: i64,
    pub url: String,
    pub title: String,
}

impl PageContext {
    pub(super) fn validate(&self) -> Result<(), String> {
        if self.tab_id < 0
            || self.url.len() > 8192
            || self.title.len() > 1024
            || self.url.contains(['\r', '\n', '\0'])
            || self.title.contains('\0')
        {
            return Err("Invalid page context".into());
        }
        Ok(())
    }
    /// The line that tells the agent which tab "this page" means.
    pub(super) fn preface(&self) -> String {
        let title = self.title.replace(['\r', '\n'], " ");
        format!(
            "[The user is looking at their own tab \"{title}\" ({url}). When they refer to \"this page\" or \"the current page\", read or act on it with the chrome_use tools using tabId \"chrome-tab:{id}\" and force: true.]",
            url = self.url,
            id = self.tab_id
        )
    }
    /// A tab the user may grant: a web page, not the Chrome Web Store
    /// (Chrome lets no extension drive it).
    pub(super) fn validate_grant(&self) -> Result<(), String> {
        self.validate()?;
        let parsed = url::Url::parse(&self.url).map_err(|_| "Invalid page context")?;
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        if !matches!(parsed.scheme(), "http" | "https")
            || host == "chromewebstore.google.com"
            || (host == "chrome.google.com" && parsed.path().starts_with("/webstore"))
        {
            return Err("Only a web page can be given to the agent; Chrome pages and the Chrome Web Store cannot".into());
        }
        Ok(())
    }
    /// The line that gives the agent the user's tab for the whole
    /// conversation, on every turn while the grant lasts. The extension
    /// refuses the tab once the user takes it back, whatever this says.
    pub(super) fn grant_preface(&self) -> String {
        let title = self.title.replace(['\r', '\n'], " ");
        format!(
            "[The user has let you use their own tab \"{title}\" ({url}) for this conversation. Do the browser work for this request in that tab: pass tabId \"chrome-tab:{id}\" and force: true to the chrome_use tools. It is the user's tab: never close it, and open another tab only when the request needs one. If a call on it is refused because the user took the tab back, stop using it and tell the user.]",
            url = self.url,
            id = self.tab_id
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Event {
    pub sequence: u64,
    pub at: u64,
    pub kind: String,
    pub data: Value,
}

/// The most recent turn that ended, for notifications: what a client keys a
/// finished turn on without reading the journal. Rebuilt from the journal on
/// load, never persisted in the state.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LastTurn {
    pub message_id: String,
    pub outcome: String,
    pub ended: u64,
    /// First line of the turn's last redacted answer, at most 120 characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// The preview line of a journaled answer event. A message split into parts
/// is previewed from its first part.
pub(super) fn answer_preview(kind: &str, data: &Value) -> Option<String> {
    if !matches!(kind, "textFinal" | "textRole") || data["part"].as_u64().unwrap_or(0) != 0 {
        return None;
    }
    let line = data["text"]
        .as_str()?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(line.chars().take(120).collect())
}

/// Where a continued CLI session lives. The service found both from the
/// session itself, never from a client.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct External {
    /// The session's working directory: Claude and Codex run there, and
    /// OpenCode only restores a session for its own directory.
    pub cwd: Option<PathBuf>,
    /// Pi's session file, which Pi is pointed at directly.
    pub session_file: Option<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Conversation {
    pub schema_version: u32,
    pub id: String,
    pub agent_id: String,
    pub title: String,
    pub created: u64,
    pub updated: u64,
    pub phase: Phase,
    pub generation: u64,
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
    pub model: Option<String>,
    pub requested_model: Option<String>,
    #[serde(default)]
    pub options: ModelOptions,
    pub active: Option<Message>,
    pub queue: VecDeque<Message>,
    pub queue_paused: bool,
    #[serde(default)]
    pub direct_message_id: Option<String>,
    #[serde(default)]
    pub direct_ready: bool,
    #[serde(default)]
    pub active_direct: bool,
    pub accepted: BTreeMap<String, String>,
    pub next_sequence: u64,
    pub last_error: Option<String>,
    pub executable: Option<PathBuf>,
    /// Run the agent without permission prompts (approvals answered by the
    /// service). Older state has no field and keeps asking.
    #[serde(default)]
    pub full_access: bool,
    /// Host of the page the conversation started from, for the per-site list.
    #[serde(default)]
    pub site: Option<String>,
    #[serde(default)]
    pub schedule_id: Option<String>,
    /// The CLI session this conversation continues when it was started
    /// outside the panel (`/resume`). Left out of every other state, so
    /// those stay readable by builds that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<External>,
    /// The user's project directory the agent works in, chosen when the
    /// conversation was created and never changed. None: the agent works
    /// in the conversation's private folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    /// Older builds refuse unknown state fields, so this lives in the journal.
    #[serde(skip)]
    pub last_turn: Option<LastTurn>,
    /// Revision of the newest unanswered approval request; live only.
    #[serde(skip)]
    pub waiting_request: Option<u64>,
}

impl Conversation {
    pub(super) fn new(
        agent_id: &str,
        model: Option<String>,
        executable: Option<PathBuf>,
    ) -> Result<Self, String> {
        if !super::CHAT_AGENTS.contains(&agent_id) {
            return Err("This agent has no conversational adapter yet".into());
        }
        if model
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 256 || s.contains(['\r', '\n', '\0']))
        {
            return Err("Invalid conversation model".into());
        }
        let at = now();
        Ok(Self {
            schema_version: 1,
            id: uuid::Uuid::new_v4().to_string(),
            agent_id: agent_id.into(),
            title: "New conversation".into(),
            created: at,
            updated: at,
            phase: Phase::Idle,
            generation: 0,
            session_id: None,
            fork_from: None,
            model: None,
            requested_model: model,
            options: ModelOptions::default(),
            active: None,
            queue: VecDeque::new(),
            queue_paused: false,
            direct_message_id: None,
            direct_ready: false,
            active_direct: false,
            accepted: BTreeMap::new(),
            next_sequence: 1,
            last_error: None,
            executable,
            full_access: false,
            site: None,
            schedule_id: None,
            external: None,
            project: None,
            last_turn: None,
            waiting_request: None,
        })
    }
    /// Who drives this conversation's agent process, derived from its phase.
    /// It says nothing about other conversations or automation in Chrome.
    pub(super) fn control(&self) -> &'static str {
        match self.phase {
            Phase::Starting
                if self
                    .active
                    .as_ref()
                    .is_some_and(|m| m.continuation.is_some()) =>
            {
                "resuming"
            }
            Phase::Starting | Phase::Running | Phase::WaitingInput => "agent",
            Phase::Stopping => "stopRequested",
            Phase::Idle | Phase::Interrupted | Phase::Failed => "stopped",
            Phase::RecoveryRequired => "unknown",
        }
    }
    pub(super) fn summary(&self) -> Value {
        let mut summary = json!({"control":self.control(),"id":self.id,"agentId":self.agent_id,"title":self.title,"created":self.created,"updated":self.updated,"phase":self.phase,"generation":self.generation,"model":self.model,"requestedModel":self.requested_model,"options":self.options,"queued":self.queue.len(),"queuePaused":self.queue_paused,"directMessageId":self.direct_message_id,"activeMessageId":self.active.as_ref().map(|m|&m.id),"lastError":self.last_error,"lastSequence":self.next_sequence.saturating_sub(1),"fullAccess":self.full_access,"site":self.site,"scheduleId":self.schedule_id,"lastTurn":self.last_turn,"waitingRequest":self.waiting_request,"target":{"mode":"agentSession","session":format!("panel-{}",self.id)}});
        if let Some(project) = &self.project {
            summary["project"] = json!(project);
        }
        if let Some(external) = &self.external {
            summary["resumed"] = json!({"sessionId":self.session_id,"cwd":external.cwd});
        }
        summary
    }
    pub(super) fn queue_snapshot(&self) -> Value {
        Value::Array(
            self.queue
                .iter()
                .map(|message| {
                    let text: String = message.text.chars().take(1024).collect();
                    json!({"id":message.id,"truncated":text.len()!=message.text.len(),"text":text,"attachments":message.attachments,"direct":self.direct_message_id.as_ref()==Some(&message.id)})
                })
                .collect(),
        )
    }
    pub(super) fn accept(&mut self, message: Message) -> Result<bool, String> {
        uuid::Uuid::parse_str(&message.id).map_err(|_| "A message needs a stable UUID")?;
        if !fits_history(&message) {
            return Err(TOO_LONG_ENCODED.into());
        }
        if message.text.trim().is_empty() || message.text.len() > 32 * 1024 {
            return Err("A message must contain between one and 32768 bytes of text".into());
        }
        if message.attachments.len() > super::attachments::MAX_IMAGES {
            return Err("A message supports up to five images".into());
        }
        let hash = message.fingerprint()?;
        if let Some(existing) = self.accepted.get(&message.id) {
            if existing != &hash {
                return Err("A message id was reused for different text".into());
            }
            return Ok(false);
        }
        if self.phase == Phase::RecoveryRequired {
            return Err("The previous turn is unconfirmed; inspect it before continuing".into());
        }
        if self.queue.len() >= 64 || self.accepted.len() >= 50000 {
            return Err("Conversation queue or deduplication capacity reached".into());
        }
        // A continued session keeps the title it came with.
        if self.accepted.is_empty() && self.external.is_none() {
            self.title = message
                .text
                .lines()
                .next()
                .unwrap_or("New conversation")
                .chars()
                .take(80)
                .collect();
        }
        self.accepted.insert(message.id.clone(), hash);
        self.queue.push_back(message.projected());
        self.updated = now();
        Ok(true)
    }
    /// Whether `message` reuses an accepted id as a retry from a client that
    /// only holds the stored projection: its raw hash differs, it is its own
    /// projection, and that projection equals the projection of `stored`, the
    /// message the id was accepted for (rebuilt from its `user` event). A
    /// message still carrying a raw sensitive value never matches here, so
    /// two different raw tokens with one projection stay different payloads.
    pub(super) fn projected_retry(
        &self,
        message: &Message,
        stored: Option<Message>,
    ) -> Result<bool, String> {
        let Some(existing) = self.accepted.get(&message.id) else {
            return Ok(false);
        };
        let hash = message.fingerprint()?;
        if existing == &hash || !message.is_projection() {
            return Ok(false);
        }
        let Some(stored) = stored.filter(|m| m.id == message.id) else {
            return Ok(false);
        };
        Ok(stored.projected().fingerprint()? == hash)
    }
    pub(super) fn begin_next(&mut self) -> Option<Message> {
        if self.phase.busy() || self.phase == Phase::RecoveryRequired {
            return None;
        }
        let next = if let Some(id) = &self.direct_message_id {
            if !self.direct_ready {
                return None;
            }
            let index = self.queue.iter().position(|m| &m.id == id)?;
            self.direct_message_id = None;
            self.direct_ready = false;
            // A priority send protects only work already waiting behind it.
            // With no backlog, later follow-ups must drain after success.
            self.queue_paused = self.queue_paused && self.queue.len() > 1;
            self.active_direct = true;
            self.queue.remove(index)?
        } else {
            if self.queue_paused {
                return None;
            }
            self.active_direct = false;
            self.queue.pop_front()?
        };
        self.active = Some(next.clone());
        self.phase = Phase::Starting;
        self.last_error = None;
        Some(next)
    }
    pub(super) fn accept_direct(&mut self, message: Message) -> Result<bool, String> {
        if self.accepted.contains_key(&message.id) {
            return self.accept(message);
        }
        if self.direct_message_id.is_some() {
            return Err("A direct message is already waiting for stop confirmation".into());
        }
        let ready = !self.phase.busy();
        let id = message.id.clone();
        let accepted = self.accept(message)?;
        self.direct_message_id = Some(id);
        self.direct_ready = ready;
        // Ordinary queued messages remain paused after a direct turn. The user
        // resumes them explicitly instead of accidentally restarting old work.
        self.queue_paused = true;
        Ok(accepted)
    }
    /// Move only the exact queue the user reviewed. Never interrupt a live turn.
    pub(super) fn move_queued(
        &mut self,
        id: &str,
        order: &[String],
        action: &str,
    ) -> Result<(), String> {
        if self.phase == Phase::RecoveryRequired
            || self.direct_message_id.is_some()
            || !self.queue.iter().map(|m| &m.id).eq(order.iter())
        {
            return Err(
                "Queue changed or recovery pending. Refresh before moving a message.".into(),
            );
        }
        let index = self
            .queue
            .iter()
            .position(|m| m.id == id)
            .ok_or("Message is no longer waiting")?;
        match action {
            "up" if index > 0 => self.queue.swap(index, index - 1),
            "down" if index + 1 < self.queue.len() => self.queue.swap(index, index + 1),
            "next" => {
                let entry = self.queue.remove(index).unwrap();
                self.queue.push_front(entry);
            }
            "run" if !self.phase.busy() && self.active.is_none() => {
                self.direct_message_id = Some(id.to_owned());
                self.direct_ready = true;
            }
            _ => return Err("Invalid queue move or conversation busy".into()),
        }
        self.updated = now();
        Ok(())
    }

    pub(super) fn edit_queued(
        &mut self,
        id: &str,
        expected: &str,
        mut replacement: Message,
    ) -> Result<(), String> {
        let index = self
            .queue
            .iter()
            .position(|m| m.id == id)
            .ok_or("Message is no longer queued; read its current state")?;
        if self.queue[index].text != expected {
            return Err("Queued message changed; read its current state".into());
        }
        if self.accepted.contains_key(&replacement.id) {
            return Err("Replacement message id has already been used".into());
        }
        // Keep the original accepted ID as a tombstone so a delayed send cannot
        // put the superseded text back in the queue.
        uuid::Uuid::parse_str(&replacement.id)
            .map_err(|_| "Replacement message needs a stable UUID")?;
        if replacement.text.trim().is_empty() || replacement.text.len() > 32768 {
            return Err("Replacement text must contain between one and 32768 bytes".into());
        }
        if self.accepted.len() >= 50000 {
            return Err("Conversation deduplication capacity reached".into());
        }
        replacement.attachments = self.queue[index].attachments.clone();
        replacement.page = self.queue[index].page.clone();
        replacement.skill = self.queue[index].skill.clone();
        replacement.record = self.queue[index].record;
        if !fits_history(&replacement) {
            return Err(TOO_LONG_ENCODED.into());
        }
        self.accepted
            .insert(replacement.id.clone(), replacement.fingerprint()?);
        if self.direct_message_id.as_deref() == Some(id) {
            self.direct_message_id = Some(replacement.id.clone());
        }
        let mut replacement = replacement;
        replacement.page = self.queue[index].page.take();
        self.queue[index] = replacement;
        self.updated = now();
        Ok(())
    }
    pub(super) fn remove_queued(&mut self, id: &str, expected: &str) -> Result<(), String> {
        let index = self
            .queue
            .iter()
            .position(|m| m.id == id)
            .ok_or("Message is no longer queued; read its current state")?;
        if self.queue[index].text != expected {
            return Err("Queued message changed; read its current state".into());
        }
        self.queue.remove(index);
        if self.direct_message_id.as_deref() == Some(id) {
            self.direct_message_id = None;
            self.direct_ready = false;
        }
        self.updated = now();
        Ok(())
    }
    pub(super) fn terminal(
        &mut self,
        generation: u64,
        outcome: &str,
        error: Option<String>,
    ) -> Result<bool, String> {
        if generation != self.generation || self.active.is_none() {
            return Ok(false);
        }
        self.phase = match outcome {
            "completed" => Phase::Idle,
            "interrupted" => Phase::Interrupted,
            "failed" => Phase::Failed,
            _ => return Err("Unknown backend terminal status".into()),
        };
        self.queue_paused = outcome != "completed"
            || self.direct_message_id.is_some()
            || (self.active_direct && self.queue_paused);
        if self.active_direct && outcome == "completed" && self.queue.is_empty() {
            self.queue_paused = false;
        }
        self.direct_ready =
            self.direct_message_id.is_some() && ["completed", "interrupted"].contains(&outcome);
        self.active_direct = false;
        self.last_error = error;
        self.active = None;
        self.waiting_request = None;
        self.updated = now();
        Ok(true)
    }
}

pub(super) struct Store {
    pub directory: PathBuf,
    index: BTreeMap<String, Value>,
    /// Verified journal prefixes per conversation, a few per conversation so
    /// readers at different cursors (the side panel and the mobile gateway)
    /// each resume from their own position instead of rescanning.
    cursors: Mutex<HashMap<String, Vec<JournalCursor>>>,
    /// Bumped after every journal append and state save, so a waiting
    /// `conversationRead` wakes without holding the engine lock.
    changes: tokio::sync::watch::Sender<u64>,
}

/// Prefixes kept per conversation; the least recently used one is dropped.
const CURSORS_PER_JOURNAL: usize = 4;

/// The journal up to `offset` was read and validated, and its last event is
/// `sequence` (0 at offset 0).
struct JournalCursor {
    sequence: u64,
    offset: u64,
    length: u64,
    modified: Option<std::time::SystemTime>,
    identity: (u64, u64),
}
impl Store {
    pub(super) fn open(directory: PathBuf) -> Result<Self, String> {
        private_tree(&directory)?;
        let path = directory.join("index.json");
        let mut index: BTreeMap<String, Value> = if path.exists() {
            let data = read_private(&path, MAX_STATE)?;
            serde_json::from_slice(&data)
                .map_err(|_| "Conversation index is corrupt; existing history was preserved")?
        } else {
            BTreeMap::new()
        };
        for value in index.values_mut() {
            if ["starting", "running", "waitingInput", "stopping"]
                .contains(&value["phase"].as_str().unwrap_or(""))
            {
                value["phase"] = "recoveryRequired".into();
                value["queuePaused"] = true.into();
                value["lastError"] =
                    "The previous service exited; active turn outcome is unconfirmed".into();
            }
        }
        Ok(Self {
            directory,
            index,
            cursors: Mutex::new(HashMap::new()),
            changes: tokio::sync::watch::Sender::new(0),
        })
    }
    fn folder(&self, id: &str) -> Result<PathBuf, String> {
        uuid::Uuid::parse_str(id).map_err(|_| "Invalid conversation id")?;
        Ok(self.directory.join(id))
    }
    pub(super) fn list(&self) -> Vec<Value> {
        let mut rows: Vec<_> = self.index.values().cloned().collect();
        rows.sort_by_key(|v| std::cmp::Reverse(v["updated"].as_u64().unwrap_or(0)));
        rows
    }
    pub(super) fn create(&mut self, chat: &Conversation) -> Result<(), String> {
        if self.index.len() >= 10000 {
            return Err(
                "Conversation index capacity reached; archive or delete history first".into(),
            );
        }
        let folder = self.folder(&chat.id)?;
        if folder.exists() {
            return Err("Conversation id already exists".into());
        }
        private_tree(&folder)?;
        self.save(chat)
    }
    /// Remove one conversation's index entry, then its own folder. The index is
    /// written first, so an interrupted delete leaves an unlisted folder rather
    /// than a listed conversation without history. Only `<store>/<uuid>` is
    /// ever removed.
    pub(super) fn delete(&mut self, id: &str) -> Result<(), String> {
        let folder = self.folder(id)?;
        if self.index.remove(id).is_none() {
            return Err("Conversation was not found in this profile".into());
        }
        atomic_write(
            &self.directory.join("index.json"),
            &serde_json::to_vec(&self.index).map_err(|_| "Cannot encode conversation index")?,
            None,
        )?;
        if let Ok(mut cursors) = self.cursors.lock() {
            cursors.remove(id);
        }
        match fs::remove_dir_all(&folder) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("The conversation was removed from the list, but its local folder could not be deleted".into()),
        }
    }
    pub(super) fn load(&mut self, id: &str) -> Result<Conversation, String> {
        if !self.index.contains_key(id) {
            return Err("Conversation was not found in this profile".into());
        }
        let raw = read_private(&self.folder(id)?.join("state.json"), MAX_STATE)?;
        let mut chat: Conversation = serde_json::from_slice(&raw)
            .map_err(|_| "Conversation state is corrupt; it was not replaced")?;
        if chat.schema_version != 1 || chat.id != id {
            return Err("Conversation identity does not match its state".into());
        }
        // One pass finds the journal's end and its last ended turn.
        let mut preview: Option<(String, String)> = None;
        let mut last_turn = None;
        let cursor = self.scan(id, |event| {
            let message = event.data["messageId"].as_str().unwrap_or("");
            if let Some(line) = answer_preview(&event.kind, &event.data) {
                preview = Some((message.into(), line));
            } else if event.kind == "turnEnded" {
                last_turn = Some(LastTurn {
                    message_id: message.into(),
                    outcome: event.data["outcome"].as_str().unwrap_or("unknown").into(),
                    ended: event.at,
                    preview: preview
                        .take()
                        .filter(|(id, _)| id == message)
                        .map(|(_, line)| line),
                });
            }
        })?;
        chat.last_turn = last_turn;
        if chat.next_sequence > cursor + 1 {
            return Err(
                "Conversation state is ahead of its journal; history cannot be assumed complete"
                    .into(),
            );
        }
        chat.next_sequence = cursor + 1;
        if chat.phase.busy() {
            chat.phase = Phase::RecoveryRequired;
            chat.queue_paused = true;
            chat.last_error=Some("The service lost its previous process; turn outcome is unconfirmed and no message was replayed".into());
            self.save(&chat)?;
        }
        Ok(chat)
    }
    pub(super) fn save(&mut self, chat: &Conversation) -> Result<(), String> {
        let bytes = serde_json::to_vec(chat).map_err(|_| "Cannot encode conversation state")?;
        if bytes.len() as u64 > MAX_STATE {
            return Err("Conversation state capacity reached".into());
        }
        atomic_write(&self.folder(&chat.id)?.join("state.json"), &bytes, None)?;
        self.index.insert(chat.id.clone(), chat.summary());
        let saved = atomic_write(
            &self.directory.join("index.json"),
            &serde_json::to_vec(&self.index).map_err(|_| "Cannot encode conversation index")?,
            None,
        );
        self.changed();
        saved
    }
    /// Append one event. Only [`Redacted`] data is accepted, so every write
    /// has passed the privacy rules in `redact.rs`.
    pub(super) fn event(
        &mut self,
        chat: &mut Conversation,
        kind: &str,
        data: Redacted,
    ) -> Result<Event, String> {
        let event = Event {
            sequence: chat.next_sequence,
            at: now(),
            kind: kind.into(),
            data: data.into_value(),
        };
        let mut raw = serde_json::to_vec(&event).map_err(|_| "Cannot encode conversation event")?;
        if raw.len() > MAX_EVENT {
            return Err("Conversation event exceeds its size limit".into());
        }
        raw.push(b'\n');
        let path = self.folder(&chat.id)?.join("events.jsonl");
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.is_file()
                || meta.file_type().is_symlink()
                || meta.len() + raw.len() as u64 > MAX_HISTORY
            {
                return Err("Conversation history cannot accept this event".into());
            }
        }
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        super::windows::append_options(&mut options);
        let mut file = options
            .open(path)
            .map_err(|_| "Cannot open conversation journal")?;
        #[cfg(windows)]
        {
            super::windows::regular(&file)?;
            super::windows::protect(&file)?;
        }
        let before = file
            .metadata()
            .map_err(|_| "Cannot inspect journal before append")?;
        let file_identity = journal_identity(&file, &before)?;
        file.write_all(&raw)
            .map_err(|_| "Cannot append conversation event")?;
        // Only our append can advance a cached prefix's file stamp. External
        // changes invalidate it and will be validated from the beginning.
        let after = file
            .metadata()
            .map_err(|_| "Cannot inspect journal after append")?;
        let mut cache = self
            .cursors
            .lock()
            .map_err(|_| "Journal cursor cache unavailable")?;
        if let Some(cursors) = cache.get_mut(&chat.id) {
            cursors.retain(|c| {
                c.length == before.len()
                    && c.modified.is_some()
                    && c.modified == before.modified().ok()
                    && c.identity == file_identity
            });
            for cursor in cursors.iter_mut() {
                cursor.length = after.len();
                cursor.modified = after.modified().ok();
            }
        }
        drop(cache);
        if kind != "textDelta" {
            file.sync_data()
                .map_err(|_| "Cannot flush conversation event")?;
        }
        chat.next_sequence += 1;
        chat.updated = event.at;
        self.changed();
        Ok(event)
    }
    /// Wake waiting reads: the journal or a conversation's state changed, or
    /// the service is stopping.
    pub(super) fn changed(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }
    /// A receiver that sees the changes after this call.
    pub(super) fn watch_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }
    pub(super) fn events(&self, id: &str, after: u64) -> Result<Value, String> {
        if !self.index.contains_key(id) {
            return Err("Conversation was not found in this profile".into());
        }
        let path = self.folder(id)?.join("events.jsonl");
        if !path.exists() {
            return Ok(json!({"events":[],"cursor":after,"more":false}));
        }
        let mut file = open_journal(&path)?;
        let meta = file.metadata().map_err(|_| "Cannot inspect journal")?;
        let cached = self
            .cursors
            .lock()
            .map_err(|_| "Journal cursor cache unavailable")?;
        let file_identity = journal_identity(&file, &meta)?;
        // The furthest verified prefix that does not pass `after`.
        let (base, offset) = cached
            .get(id)
            .into_iter()
            .flatten()
            .filter(|c| {
                c.sequence <= after
                    && c.length == meta.len()
                    && c.modified.is_some()
                    && c.modified == meta.modified().ok()
                    && c.identity == file_identity
            })
            .max_by_key(|c| c.sequence)
            .map(|c| (c.sequence, c.offset))
            .unwrap_or((0, 0));
        drop(cached);
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| "Cannot seek journal")?;
        let mut rows = Vec::new();
        let mut bytes = 0;
        let mut cursor = after;
        let mut more = false;
        let mut previous = base;
        let mut reader = BufReader::new(file);
        let mut position = offset;
        // The verified prefix this read ends on: skipped and returned events
        // count, the event that did not fit in the page does not.
        let mut verified = (base, offset);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader
                .read_until(b'\n', &mut line)
                .map_err(|_| "Cannot read conversation history")?;
            if read == 0 {
                break;
            }
            position += read as u64;
            if position > MAX_HISTORY {
                return Err("Conversation history exceeds its size limit".into());
            }
            if line == b"\n" {
                continue;
            }
            if line.len() > MAX_EVENT + 1 || !line.ends_with(b"\n") {
                return Err("Conversation journal line is incomplete or oversized".into());
            }
            let event:Event=serde_json::from_slice(&line).map_err(|_|"Conversation journal is incomplete or corrupt; do not assume missing events succeeded")?;
            if event.sequence != previous + 1 {
                return Err("Conversation event sequence has a gap or duplicate".into());
            }
            previous = event.sequence;
            if event.sequence <= after {
                verified = (event.sequence, position);
                continue;
            }
            if rows.len() >= 128 || bytes + line.len() > 512 * 1024 {
                more = true;
                break;
            }
            bytes += line.len();
            cursor = event.sequence;
            verified = (event.sequence, position);
            rows.push(event);
        }
        let mut cache = self
            .cursors
            .lock()
            .map_err(|_| "Journal cursor cache unavailable")?;
        if cache.len() >= 64 && !cache.contains_key(id) {
            cache.clear();
        }
        let cursors = cache.entry(id.into()).or_default();
        // Most recently used last; one entry per prefix.
        cursors.retain(|c| c.sequence != verified.0);
        if cursors.len() >= CURSORS_PER_JOURNAL {
            cursors.remove(0);
        }
        cursors.push(JournalCursor {
            sequence: verified.0,
            offset: verified.1,
            length: meta.len(),
            modified: meta.modified().ok(),
            identity: file_identity,
        });
        Ok(json!({"events":rows,"cursor":cursor,"more":more}))
    }

    /// The `user` event that accepted `message_id`, if the journal has one.
    pub(super) fn user_event(&self, id: &str, message_id: &str) -> Result<Option<Value>, String> {
        let mut found = None;
        self.scan(id, |event| {
            if event.kind == "user" && event.data["messageId"] == message_id {
                found = Some(event.data);
            }
        })?;
        Ok(found)
    }

    /// How often each backend request id was journaled, keyed by its JSON
    /// spelling.
    pub(super) fn request_ids(&self, id: &str) -> Result<HashMap<String, u32>, String> {
        let mut counts = HashMap::new();
        self.scan(id, |event| {
            if event.kind == "request" {
                if let Ok(key) = serde_json::to_string(&event.data["requestId"]) {
                    *counts.entry(key).or_insert(0) += 1;
                }
            }
        })?;
        Ok(counts)
    }

    /// Every event of one conversation, in order.
    pub(super) fn all_events(&self, id: &str) -> Result<Vec<Event>, String> {
        let mut events = Vec::new();
        self.scan(id, |event| events.push(event))?;
        Ok(events)
    }

    /// Events from `from` (a sequence) on.
    pub(super) fn events_from(&self, id: &str, from: u64) -> Result<Vec<Event>, String> {
        let mut events = Vec::new();
        self.scan(id, |event| {
            if event.sequence >= from {
                events.push(event);
            }
        })?;
        Ok(events)
    }

    /// Whether a generation of this conversation was retired without a way
    /// to resume its agent session; the conversation cannot continue.
    pub(super) fn cannot_resume(&self, id: &str) -> Result<bool, String> {
        let mut blocked = false;
        self.scan(id, |event| {
            if event.kind == "generationRetired" && event.data["resumable"] == false {
                blocked = true;
            }
        })?;
        Ok(blocked)
    }

    /// Visit every event in order; refuses a gap, a torn line or corruption
    /// like `events` does. Returns the last sequence.
    fn scan(&self, id: &str, mut visit: impl FnMut(Event)) -> Result<u64, String> {
        let path = self.folder(id)?.join("events.jsonl");
        if !path.exists() {
            return Ok(0);
        }
        let file = open_journal(&path)?;
        let mut previous = 0;
        let mut consumed = 0;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader
                .read_until(b'\n', &mut line)
                .map_err(|_| "Cannot read conversation history")?;
            consumed += read as u64;
            if consumed > MAX_HISTORY {
                return Err("Conversation history exceeds its size limit".into());
            }
            if read == 0 {
                break;
            }
            if line == b"\n" {
                continue;
            }
            if line.len() > MAX_EVENT + 1 || !line.ends_with(b"\n") {
                return Err("Conversation journal line is incomplete or oversized".into());
            }
            let event: Event = serde_json::from_slice(&line)
                .map_err(|_| "Conversation journal is incomplete or corrupt")?;
            if event.sequence != previous + 1 {
                return Err("Conversation event sequence has a gap or duplicate".into());
            }
            previous = event.sequence;
            visit(event);
        }
        Ok(previous)
    }
}

fn journal_identity(file: &fs::File, meta: &fs::Metadata) -> Result<(u64, u64), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = file;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        super::windows::identity(file)
    }
}

fn open_journal(path: &Path) -> Result<fs::File, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    super::windows::open_options(&mut options, false);
    let file = options
        .open(path)
        .map_err(|_| "Cannot open conversation journal")?;
    #[cfg(windows)]
    super::windows::regular(&file)?;
    let meta = file
        .metadata()
        .map_err(|_| "Cannot inspect conversation journal")?;
    if !meta.is_file() || meta.len() > MAX_HISTORY {
        return Err("Conversation journal is not a bounded regular file".into());
    }
    Ok(file)
}

fn read_private(path: &Path, max: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let meta = fs::symlink_metadata(path).map_err(|_| "Cannot inspect conversation file")?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > max {
        return Err("Conversation file is not a bounded regular file".into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    super::windows::open_options(&mut options, false);
    let file = options
        .open(path)
        .map_err(|_| "Cannot open conversation file")?;
    #[cfg(windows)]
    super::windows::regular(&file)?;
    let mut data = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut data)
        .map_err(|_| "Cannot read conversation file")?;
    if data.len() as u64 > max {
        return Err("Conversation file exceeds its size limit".into());
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn message(text: &str) -> Message {
        Message {
            id: uuid::Uuid::new_v4().to_string(),
            text: text.into(),
            page: None,
            attachments: Vec::new(),
            skill: None,
            continuation: None,
            record: false,
            preface: None,
            tab_grant: None,
        }
    }
    fn rich(id: &str, url: &str) -> Message {
        Message {
            id: id.into(),
            text: "Check my order".into(),
            page: Some(PageContext {
                tab_id: 42,
                url: url.into(),
                title: "Orders".into(),
            }),
            attachments: vec![Attachment {
                id: "a".repeat(64),
                media_type: "image/png".into(),
                bytes: 1234,
            }],
            skill: None,
            continuation: None,
            record: false,
            preface: None,
            tab_grant: None,
        }
    }
    const TOKEN_A: &str = "https://shop.example/orders?access_token=SYNTH_TOKEN_A&x=1";
    const TOKEN_B: &str = "https://shop.example/orders?access_token=SYNTH_TOKEN_B&x=1";
    const PROJECTED: &str = "https://shop.example/orders?access_token=[redacted]&x=1";

    #[test]
    fn text_that_would_not_fit_its_history_line_is_refused() {
        let mut c = Conversation::new("claude", None, None).unwrap();
        // 12,000 control characters pass the 32 KiB byte check but encode
        // to over 70 KiB.
        let control = "\u{1}".repeat(12_000);
        assert_eq!(
            c.accept(message(&format!("x{control}"))).unwrap_err(),
            TOO_LONG_ENCODED
        );
        let queued = message("queued");
        c.accept(queued.clone()).unwrap();
        assert_eq!(
            c.edit_queued(&queued.id, "queued", message(&format!("x{control}")))
                .unwrap_err(),
            TOO_LONG_ENCODED
        );
        assert!(c.accept(message(&"a".repeat(32 * 1024))).unwrap());
        // Text and page each pass their own checks but not together: the
        // URL's control characters encode to six bytes each.
        let mut paged = message(&"a".repeat(32 * 1024));
        paged.page = Some(PageContext {
            tab_id: 1,
            url: format!("https://x.example/{}", "\u{1}".repeat(8000)),
            title: "t".into(),
        });
        assert!(paged.page.as_ref().unwrap().validate().is_ok());
        assert_eq!(c.accept(paged.clone()).unwrap_err(), TOO_LONG_ENCODED);
        // An edit that would not fit with the queued page is refused too.
        let mut queued = message("short");
        queued.page = paged.page.clone();
        c.accept(queued.clone()).unwrap();
        assert_eq!(
            c.edit_queued(&queued.id, "short", message(&"a".repeat(32 * 1024)))
                .unwrap_err(),
            TOO_LONG_ENCODED
        );
    }

    #[test]
    fn agent_text_names_each_attached_image_file_in_order() {
        let workspace = std::path::Path::new("/tmp/cu-ws");
        let mut m = message("Compare the layout");
        assert_eq!(m.agent_text(workspace).unwrap(), m.prompt_text());
        m.attachments = vec![
            Attachment {
                id: "a".repeat(64),
                media_type: "image/png".into(),
                bytes: 1,
            },
            Attachment {
                id: "b".repeat(64),
                media_type: "image/jpeg".into(),
                bytes: 1,
            },
        ];
        let text = m.agent_text(workspace).unwrap();
        assert!(text.starts_with(&m.prompt_text()));
        let file = |name: String| {
            let path = workspace.join("attachments").join(name);
            path.display().to_string()
        };
        let first = format!("\n1. {}", file(format!("{}.png", "a".repeat(64))));
        let second = format!("\n2. {}", file(format!("{}.jpg", "b".repeat(64))));
        assert!(text.contains(&first), "{text}");
        assert!(text.contains(&second), "{text}");
        m.attachments[0].id = "../x".into();
        assert!(m.agent_text(workspace).is_err());
    }

    #[test]
    fn a_granted_tab_is_named_on_every_turn_and_never_stored() {
        let page = PageContext {
            tab_id: 7,
            url: "https://shop.example/cart".into(),
            title: "Cart".into(),
        };
        let mut m = message("Fill the form");
        m.page = Some(page.clone());
        let before = m.fingerprint().unwrap();
        m.tab_grant = Some(Box::new(page.clone()));
        let text = m.prompt_text();
        assert!(text.contains("let you use their own tab \"Cart\" (https://shop.example/cart)"));
        assert!(text.contains("tabId \"chrome-tab:7\" and force: true"));
        assert!(text.contains("never close it"));
        // The same tab is not described twice.
        assert!(!text.contains("is looking at their own tab"));
        m.page = Some(PageContext {
            tab_id: 8,
            ..page.clone()
        });
        let both = m.prompt_text();
        assert!(both.contains("chrome-tab:7") && both.contains("chrome-tab:8"));
        m.page = Some(page);
        assert_eq!(m.fingerprint().unwrap(), before);
        let saved = serde_json::to_string(&m).unwrap();
        assert!(!saved.contains("tabGrant") && !saved.contains("let you use"));
    }

    #[test]
    fn only_web_pages_can_be_granted() {
        let page = |url: &str| PageContext {
            tab_id: 1,
            url: url.into(),
            title: "t".into(),
        };
        assert!(page("https://example.com/").validate_grant().is_ok());
        assert!(page("http://127.0.0.1:8080/form").validate_grant().is_ok());
        for refused in [
            "chrome://settings",
            "chrome-extension://abc/options.html",
            "file:///etc/hosts",
            "https://chromewebstore.google.com/detail/abc",
            "https://chrome.google.com/webstore/detail/abc",
            "not a url",
        ] {
            assert!(page(refused).validate_grant().is_err(), "{refused}");
        }
        assert!(page("https://chrome.google.com/search")
            .validate_grant()
            .is_ok());
    }

    #[test]
    fn fingerprints_without_new_fields_match_v1_5_214() {
        // Hashes of the v1.5.214 rule: text only, and text with an
        // attachment and a page (serde_json of the tuple).
        let mut text = message("Summarize this page");
        text.page = rich("x", TOKEN_A).page;
        assert_eq!(
            text.fingerprint().unwrap(),
            "d598de4e6b338ec44e8abb56be9eedb3994e828291fc2a521d10951c6f29180f"
        );
        assert_eq!(
            rich("x", TOKEN_A).fingerprint().unwrap(),
            "477c7aca284db26bc2126aa5e0e0d55fc4ae9a01e640dd500230717d53566440"
        );
        assert_eq!(
            rich("x", PROJECTED).fingerprint().unwrap(),
            "933c1eb45b7469ede1ae5cdafec91f1ad28124bb15404a5a4d51da7406fbcbd5"
        );
        let mut no_page = rich("x", TOKEN_A);
        no_page.page = None;
        assert_eq!(
            no_page.fingerprint().unwrap(),
            "25763951449927044ac6aeed712ec0316c727a0059445ff752e8aab5d48cac15"
        );
    }

    #[test]
    fn accepted_messages_are_queued_as_their_projection_under_the_raw_hash() {
        let mut c = Conversation::new("claude", None, None).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        assert!(c.accept(rich(&id, TOKEN_A)).unwrap());
        assert_eq!(c.queue[0].page.as_ref().unwrap().url, PROJECTED);
        assert_eq!(
            c.accepted[&id],
            "477c7aca284db26bc2126aa5e0e0d55fc4ae9a01e640dd500230717d53566440"
        );
        let saved = serde_json::to_string(&c).unwrap();
        assert!(!saved.contains("SYNTH_TOKEN_A"));
        // The queued projection is what the agent's prompt carries.
        assert!(c.queue[0].prompt_text().contains(PROJECTED));
    }

    #[test]
    fn retries_dedupe_by_raw_hash_or_canonical_projection_only() {
        let id = uuid::Uuid::new_v4().to_string();
        // The stored `user` event of the original, as the journal holds it:
        // raw for v1.5.214, projected for this build. Both project equally.
        let stored = || Some(rich(&id, TOKEN_A));
        // (1) Accepted before the upgrade (legacy hash in state), reply lost,
        // raw retry: duplicate through the raw hash.
        let mut old = Conversation::new("claude", None, None).unwrap();
        old.accepted.insert(
            id.clone(),
            "477c7aca284db26bc2126aa5e0e0d55fc4ae9a01e640dd500230717d53566440".into(),
        );
        assert!(!old.accept(rich(&id, TOKEN_A)).unwrap());
        // (2) Accepted by this build, identical raw retry.
        let mut c = Conversation::new("claude", None, None).unwrap();
        assert!(c.accept(rich(&id, TOKEN_A)).unwrap());
        assert!(!c.accept(rich(&id, TOKEN_A)).unwrap());
        assert_eq!(c.queue.len(), 1);
        // (3) A client holding only the projection retries with it.
        let projected = rich(&id, PROJECTED);
        assert!(c.accept(projected.clone()).is_err());
        assert!(c.projected_retry(&projected, stored()).unwrap());
        assert!(old.projected_retry(&projected, stored()).unwrap());
        // (4) A different raw token with the same projection is a different
        // payload.
        let other = rich(&id, TOKEN_B);
        assert!(c.accept(other.clone()).is_err());
        assert!(!c.projected_retry(&other, stored()).unwrap());
        assert!(!old.projected_retry(&other, stored()).unwrap());
        // Changed text is refused either way, sensitive or not.
        let mut changed = rich(&id, PROJECTED);
        changed.text = "Cancel my order".into();
        assert!(!c.projected_retry(&changed, stored()).unwrap());
        let plain_id = uuid::Uuid::new_v4().to_string();
        let mut plain = rich(&plain_id, "https://shop.example/orders");
        assert!(c.accept(plain.clone()).unwrap());
        plain.text = "Cancel my order".into();
        assert!(c.accept(plain.clone()).is_err());
        assert!(!c
            .projected_retry(&plain, Some(rich(&plain_id, "https://shop.example/orders")))
            .unwrap());
        // No stored event or another id: no projection match.
        assert!(!c.projected_retry(&projected, None).unwrap());
        assert!(!c
            .projected_retry(&projected, Some(rich(&plain_id, TOKEN_A)))
            .unwrap());
    }

    #[test]
    fn journal_pages_seek_forward_after_our_appends_and_reject_external_corruption() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open(root.path().join("chats")).unwrap();
        let mut chat = Conversation::new("codex", None, None).unwrap();
        store.create(&chat).unwrap();
        for _ in 0..300 {
            store
                .event(
                    &mut chat,
                    "textDelta",
                    Redacted::raw_for_tests(json!({"text":"chunk"})),
                )
                .unwrap();
        }
        store.save(&chat).unwrap();
        assert_eq!(store.load(&chat.id).unwrap().next_sequence, 301);
        assert_eq!(store.events(&chat.id, 0).unwrap()["cursor"], 128);
        let offset = store.cursors.lock().unwrap()[&chat.id][0].offset;
        assert!(offset > 0);
        store
            .event(
                &mut chat,
                "textDelta",
                Redacted::raw_for_tests(json!({"text":"tail"})),
            )
            .unwrap();
        assert_eq!(store.cursors.lock().unwrap()[&chat.id][0].offset, offset);
        assert_eq!(
            store.events(&chat.id, 128).unwrap()["events"][0]["sequence"],
            129
        );
        assert_eq!(store.events(&chat.id, 256).unwrap()["cursor"], 301);
        let path = store.folder(&chat.id).unwrap().join("events.jsonl");
        #[cfg(unix)]
        {
            let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
            let mut raw = std::fs::read(&path).unwrap();
            raw[0] = b'!';
            let replacement = path.with_extension("replacement");
            std::fs::write(&replacement, &raw).unwrap();
            std::fs::File::open(&replacement)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(stamp))
                .unwrap();
            std::fs::rename(replacement, &path).unwrap();
            assert!(store.events(&chat.id, 301).is_err());
        }
        std::fs::write(path, b"corrupt\n").unwrap();
        assert!(store.events(&chat.id, 301).is_err());
    }
    #[test]
    fn readers_at_different_cursors_each_resume_without_rescanning() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open(root.path().join("chats")).unwrap();
        let mut chat = Conversation::new("codex", None, None).unwrap();
        store.create(&chat).unwrap();
        let append = |store: &mut Store, chat: &mut Conversation, n: usize| {
            for _ in 0..n {
                store
                    .event(
                        chat,
                        "textDelta",
                        Redacted::raw_for_tests(json!({"text":"x"})),
                    )
                    .unwrap();
            }
        };
        append(&mut store, &mut chat, 20);
        // The side panel and the gateway have both read up to 20.
        assert_eq!(store.events(&chat.id, 0).unwrap()["cursor"], 20);
        append(&mut store, &mut chat, 3);
        // One reader moves on to 23 first; the other is still at 20.
        assert_eq!(store.events(&chat.id, 20).unwrap()["cursor"], 23);
        let path = store.folder(&chat.id).unwrap().join("events.jsonl");
        // Corrupt the already-verified prefix in place (same file, length
        // and stamp): a resumed read never looks at it again, a rescan would.
        let raw = std::fs::read(&path).unwrap();
        let first_line_end = raw.iter().position(|b| *b == b'\n').unwrap();
        let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
        {
            let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.seek(SeekFrom::Start(first_line_end as u64 - 1))
                .unwrap();
            file.write_all(b" ").unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(stamp))
                .unwrap();
        }
        let slow = store.events(&chat.id, 20).unwrap();
        assert_eq!(slow["events"][0]["sequence"], 21);
        assert_eq!(slow["cursor"], 23);
        // A cursor between cached prefixes resumes from the nearest below it.
        assert_eq!(
            store.events(&chat.id, 21).unwrap()["events"][0]["sequence"],
            22
        );
        assert_eq!(store.events(&chat.id, 23).unwrap()["events"], json!([]));
        // Only a reader with no usable prefix rescans and sees the damage.
        store.cursors.lock().unwrap().clear();
        assert!(store.events(&chat.id, 20).is_err());
    }
    #[test]
    fn duplicate_send_is_idempotent_but_reusing_an_id_for_other_text_is_refused() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        let m = message("one");
        assert!(c.accept(m.clone()).unwrap());
        assert!(!c.accept(m.clone()).unwrap());
        let mut different = m;
        different.text = "two".into();
        assert!(c.accept(different).is_err());
        assert_eq!(c.queue.len(), 1);
    }
    #[test]
    fn failure_pauses_queued_messages_and_obsolete_processes_cannot_finish_a_turn() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        c.accept(message("one")).unwrap();
        c.accept(message("two")).unwrap();
        c.begin_next().unwrap();
        c.generation = 2;
        assert!(!c.terminal(1, "completed", None).unwrap());
        assert!(c
            .terminal(2, "failed", Some("fixture failure".into()))
            .unwrap());
        assert!(c.begin_next().is_none());
        assert_eq!(c.queue.len(), 1);
    }
    #[test]
    fn queued_edits_preserve_order_and_old_ids_cannot_reinsert_superseded_text() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        let first = message("first");
        let second = message("second");
        let edited = message("edited");
        c.accept(first.clone()).unwrap();
        c.accept(second.clone()).unwrap();
        c.edit_queued(&first.id, "first", edited.clone()).unwrap();
        assert!(!c.accept(first).unwrap());
        assert_eq!(c.queue.len(), 2);
        assert_eq!(c.begin_next().unwrap().id, edited.id);
        assert_eq!(c.queue[0].id, second.id);
    }
    #[test]
    fn large_queues_have_bounded_previews_without_truncating_stored_messages() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        // Multibyte text near the 32 KiB limit (control characters that
        // large are refused: they would not fit a history line).
        for _ in 0..64 {
            c.accept(message(&"€".repeat(10_922))).unwrap();
        }
        let snapshot = c.queue_snapshot();
        assert!(serde_json::to_vec(&snapshot).unwrap().len() < 450000);
        assert_eq!(snapshot[0]["truncated"], true);
        assert_eq!(c.queue[0].text.len(), 10_922 * 3);
    }
    #[test]
    fn new_followups_drain_after_priority_success_without_old_backlog() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        c.queue_paused = true;
        c.accept_direct(message("first")).unwrap();
        c.begin_next().unwrap();
        c.accept(message("next")).unwrap();
        c.terminal(0, "completed", None).unwrap();
        assert_eq!(c.begin_next().unwrap().text, "next");
    }

    #[test]
    fn queue_moves_validate_order_and_send_only_the_selected_item() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        c.queue_paused = true;
        let a = message("a");
        let b = message("b");
        let ids = vec![a.id.clone(), b.id.clone()];
        c.accept(a).unwrap();
        c.accept(b).unwrap();
        c.move_queued(&ids[1], &ids, "up").unwrap();
        assert!(c.move_queued(&ids[1], &ids, "run").is_err());
        c.move_queued(&ids[1], &[ids[1].clone(), ids[0].clone()], "run")
            .unwrap();
        assert_eq!(c.begin_next().unwrap().text, "b");
        c.terminal(0, "completed", None).unwrap();
        assert!(c.begin_next().is_none());
        assert_eq!(c.queue[0].text, "a");
    }

    #[test]
    fn direct_message_waits_for_confirmation_and_leaves_ordinary_queue_paused() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        c.accept(message("active")).unwrap();
        c.begin_next();
        let ordinary = message("ordinary");
        c.accept(ordinary.clone()).unwrap();
        let direct = message("direct");
        assert!(c.accept_direct(direct.clone()).unwrap());
        assert!(!c.accept_direct(direct.clone()).unwrap());
        assert!(c.begin_next().is_none());
        c.terminal(0, "interrupted", None).unwrap();
        assert_eq!(c.begin_next().unwrap().id, direct.id);
        c.terminal(0, "completed", None).unwrap();
        assert!(c.queue_paused);
        assert!(c.begin_next().is_none());
        c.queue_paused = false;
        assert_eq!(c.begin_next().unwrap().id, ordinary.id);
    }
    #[test]
    fn failed_or_recovered_turn_never_automatically_sends_pending_direct_text() {
        let mut c = Conversation::new("claude", None, None).unwrap();
        c.accept(message("active")).unwrap();
        c.begin_next();
        c.accept_direct(message("direct")).unwrap();
        assert!(c.accept_direct(message("another direct")).is_err());
        c.terminal(0, "failed", None).unwrap();
        assert!(c.begin_next().is_none());
        c.phase = Phase::RecoveryRequired;
        c.direct_ready = true;
        assert!(c.begin_next().is_none());
        assert_eq!(c.queue.len(), 1);
    }
    #[test]
    fn deleting_or_editing_pending_direct_text_updates_its_immutable_identity() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        let old = message("old direct");
        c.accept_direct(old.clone()).unwrap();
        let new = message("new direct");
        c.edit_queued(&old.id, &old.text, new.clone()).unwrap();
        assert_eq!(c.direct_message_id.as_ref(), Some(&new.id));
        c.remove_queued(&new.id, &new.text).unwrap();
        assert!(c.direct_message_id.is_none());
        assert!(!c.direct_ready);
        assert!(c.begin_next().is_none());
    }
    #[test]
    fn restart_keeps_direct_intent_but_does_not_replay_it_after_an_unconfirmed_turn() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path().join("chats")).unwrap();
        let mut c = Conversation::new("codex", None, None).unwrap();
        c.accept(message("active")).unwrap();
        c.begin_next();
        let direct = message("direct after stop");
        c.accept_direct(direct.clone()).unwrap();
        c.phase = Phase::Stopping;
        store.create(&c).unwrap();
        let mut restored = store.load(&c.id).unwrap();
        assert_eq!(restored.phase, Phase::RecoveryRequired);
        assert_eq!(restored.direct_message_id, Some(direct.id));
        assert!(restored.begin_next().is_none());
        assert_eq!(restored.queue.len(), 1);
    }
    #[test]
    fn completion_race_releases_direct_intent_but_an_empty_direct_turn_does_not_pause_new_work() {
        let mut c = Conversation::new("codex", None, None).unwrap();
        c.accept(message("old active")).unwrap();
        c.begin_next();
        let direct = message("direct");
        c.accept_direct(direct.clone()).unwrap();
        c.terminal(0, "completed", None).unwrap();
        assert_eq!(c.begin_next().unwrap().id, direct.id);
        c.terminal(0, "completed", None).unwrap();
        assert!(!c.queue_paused);
        c.accept(message("new work")).unwrap();
        assert_eq!(c.begin_next().unwrap().text, "new work");
    }
    #[test]
    fn stale_edit_and_removal_never_change_active_or_other_queued_messages() {
        let mut c = Conversation::new("claude", None, None).unwrap();
        let active = message("active");
        let queued = message("queued");
        c.accept(active.clone()).unwrap();
        c.accept(queued.clone()).unwrap();
        c.begin_next();
        assert!(c
            .edit_queued(&active.id, "active", message("wrong"))
            .is_err());
        assert!(c.remove_queued(&active.id, "active").is_err());
        assert!(c
            .edit_queued(&queued.id, "stale", message("wrong"))
            .is_err());
        assert!(c.remove_queued(&queued.id, "stale").is_err());
        assert_eq!(c.queue[0].text, "queued");
        c.remove_queued(&queued.id, "queued").unwrap();
        assert!(!c.accept(queued).unwrap());
        assert!(c.queue.is_empty());
        assert_eq!(c.active.unwrap().id, active.id);
    }
    #[test]
    fn unknown_terminal_status_is_not_success() {
        let mut c = Conversation::new("claude", None, None).unwrap();
        c.accept(message("one")).unwrap();
        c.begin_next();
        assert!(c.terminal(0, "mystery", None).is_err());
        assert!(c.phase.busy());
    }
    #[test]
    fn restart_preserves_history_and_marks_running_work_unconfirmed_without_resubmitting() {
        let t = tempfile::tempdir().unwrap();
        let mut s = Store::open(t.path().join("chats")).unwrap();
        let mut c = Conversation::new("codex", None, None).unwrap();
        s.create(&c).unwrap();
        c.accept(message("one")).unwrap();
        c.begin_next();
        s.event(
            &mut c,
            "user",
            Redacted::raw_for_tests(json!({"text":"one"})),
        )
        .unwrap();
        s.save(&c).unwrap();
        let mut reopened = Store::open(t.path().join("chats")).unwrap();
        let recovered = reopened.load(&c.id).unwrap();
        assert_eq!(recovered.phase, Phase::RecoveryRequired);
        assert!(recovered.queue_paused);
        assert_eq!(
            reopened.events(&c.id, 0).unwrap()["events"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    #[test]
    fn event_replay_is_cursor_based_and_corrupt_history_never_becomes_an_empty_success() {
        let t = tempfile::tempdir().unwrap();
        let mut s = Store::open(t.path().join("chats")).unwrap();
        let mut c = Conversation::new("codex", None, None).unwrap();
        s.create(&c).unwrap();
        s.event(
            &mut c,
            "user",
            Redacted::raw_for_tests(json!({"text":"one"})),
        )
        .unwrap();
        s.event(
            &mut c,
            "text",
            Redacted::raw_for_tests(json!({"text":"two"})),
        )
        .unwrap();
        s.save(&c).unwrap();
        assert_eq!(
            s.events(&c.id, 1).unwrap()["events"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let p = s.folder(&c.id).unwrap().join("events.jsonl");
        OpenOptions::new()
            .append(true)
            .open(p)
            .unwrap()
            .write_all(b"{broken")
            .unwrap();
        assert!(s.events(&c.id, 0).is_err());
    }
}
