//! One agent conversation: the transcript model plus the worker thread that
//! owns the ACP client. Never imports from `ui` or `app`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::agent::acp::{
    AcpClient, AvailableCommand, CacheTtl, CancelHandle, CostInfo, EffortState, ElicitationRequest,
    ElicitationResponse, Event, ExtraConfigOption, ModelState, PermissionRequest, SessionModeState,
    SteerHandle, StopReason, SubagentState, SubagentUpdate, TokenUsage, ToolContent, UsageUpdate,
};
use crate::agent::{install, AgentSpec};
use crate::files::ImageAttachment;
use crate::git_status::PrInfo;
use crate::store::{self, Record};
use crate::worktree::{Released, State as WorktreeState, Worktree};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Entry {
    User(String),
    Agent(String),
    Thought(String),
    Tool {
        id: String,
        title: String,
        kind: String,
        status: String,
        #[serde(default)]
        detail: Vec<ToolContent>,
    },
    Subagent {
        session_id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        description: Option<String>,
        state: SubagentState,
        #[serde(default)]
        entries: Vec<Entry>,
    },
    Notice(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Restored from disk; worker thread will spawn lazily on first prompt or wake.
    Dormant,
    Starting,
    Idle,
    Running,
    AwaitingPermission,
    AwaitingQuestion,
    Failed,
}

/// Computed warmth of the session's prompt cache at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStatus {
    Warm {
        ttl: CacheTtl,
        remaining: Duration,
    },
    Expired {
        ttl: CacheTtl,
        by_model_switch: bool,
    },
}

/// Process-local prompt-cache TTL tracker (populated for Claude sessions via
/// `_claude/sdkMessage`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheState {
    pub ttl: Option<CacheTtl>,
    pub warmed_at: Option<Instant>,
    pub invalidated_by_model: bool,
}

impl CacheState {
    pub fn record(&mut self, ttl: Option<CacheTtl>, now: Instant) {
        if let Some(t) = ttl {
            self.ttl = Some(t);
        } else if self.ttl.is_none() {
            self.ttl = Some(CacheTtl::FiveMinutes);
        }
        self.warmed_at = Some(now);
        self.invalidated_by_model = false;
    }

    pub fn invalidate_model_switch(&mut self) {
        if self.ttl.is_some() || self.warmed_at.is_some() {
            self.warmed_at = None;
            self.invalidated_by_model = true;
        }
    }

    pub fn status(&self) -> Option<CacheStatus> {
        self.status_at(Instant::now())
    }

    pub fn status_at(&self, now: Instant) -> Option<CacheStatus> {
        let ttl = self.ttl?;
        if self.invalidated_by_model {
            return Some(CacheStatus::Expired {
                ttl,
                by_model_switch: true,
            });
        }
        let warmed_at = self.warmed_at?;
        let elapsed = now.saturating_duration_since(warmed_at);
        let limit = ttl.duration();
        match limit.checked_sub(elapsed) {
            Some(remaining) if !remaining.is_zero() => Some(CacheStatus::Warm { ttl, remaining }),
            _ => Some(CacheStatus::Expired {
                ttl,
                by_model_switch: false,
            }),
        }
    }
}

/// Aggregated live context-window and token usage for one agent session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionUsage {
    /// Current context window occupancy in tokens (from ACP `usage_update`).
    pub context_used: Option<u64>,
    /// Context window capacity in tokens (from ACP `usage_update`).
    pub context_size: Option<u64>,
    /// Cumulative session cost (from ACP `usage_update.cost`).
    pub cost: Option<CostInfo>,
    /// Token breakdown from the latest `session/prompt` response (`usage`) or
    /// live in-flight Claude `_claude/sdkMessage` assistant updates.
    pub tokens: Option<TokenUsage>,
    /// Prompt-cache TTL / expiration state (live, process-local).
    #[serde(skip)]
    pub cache: CacheState,
    /// Per-request usage snapshots accumulated during the active turn
    /// (deduplicated by provider `message_id` so multi-block assistant frames
    /// never double-count).
    #[serde(skip)]
    live_calls: Vec<(Option<String>, TokenUsage)>,
    /// True after a new prompt starts until the first live usage frame arrives
    /// so the previous turn's token indicator stays visible without flickering.
    #[serde(skip)]
    live_turn_pending: bool,
}

impl SessionUsage {
    pub fn apply_update(&mut self, update: UsageUpdate) {
        self.context_used = Some(update.used);
        if update.size > 0 {
            self.context_size = Some(update.size);
        }
        if update.cost.is_some() {
            self.cost = update.cost;
        }
    }

    pub fn begin_turn(&mut self) {
        self.live_turn_pending = true;
    }

    pub fn apply_live_tokens(&mut self, message_id: Option<String>, usage: TokenUsage) {
        if self.live_turn_pending {
            self.live_calls.clear();
            self.live_turn_pending = false;
        }
        match &message_id {
            Some(id) => {
                if let Some((_, slot)) = self
                    .live_calls
                    .iter_mut()
                    .find(|(k, _)| k.as_deref() == Some(id.as_str()))
                {
                    *slot = usage;
                } else {
                    self.live_calls.push((message_id, usage));
                }
            }
            None => {
                if let Some((_, slot)) = self.live_calls.iter_mut().find(|(k, _)| k.is_none()) {
                    *slot = usage;
                } else {
                    self.live_calls.push((None, usage));
                }
            }
        }
        self.tokens = Some(sum_token_usage(self.live_calls.iter().map(|(_, u)| u)));
    }

    pub fn apply_tokens(&mut self, tokens: TokenUsage) {
        self.live_calls.clear();
        self.live_turn_pending = false;
        self.tokens = Some(tokens);
    }

    pub fn record_cache(&mut self, ttl: Option<CacheTtl>) {
        self.cache.record(ttl, Instant::now());
    }

    pub fn invalidate_cache_for_model_switch(&mut self) {
        self.cache.invalidate_model_switch();
    }

    /// Context occupancy percentage (`0.0..=100.0+`) when both `used` and a
    /// non-zero `size` have been reported.
    pub fn context_pct(&self) -> Option<f64> {
        let used = self.context_used?;
        let size = self.context_size.filter(|&s| s > 0)?;
        Some((used as f64 / size as f64) * 100.0)
    }

    pub fn has_data(&self) -> bool {
        self.context_used.is_some()
            || self.context_size.is_some()
            || self.cost.is_some()
            || self.tokens.is_some()
            || self.cache.ttl.is_some()
    }
}

fn sum_token_usage<'a>(iter: impl Iterator<Item = &'a TokenUsage>) -> TokenUsage {
    let mut total_tokens = 0u64;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut thought_tokens: Option<u64> = None;
    let mut cached_read_tokens: Option<u64> = None;
    let mut cached_write_tokens: Option<u64> = None;
    for u in iter {
        total_tokens = total_tokens.saturating_add(u.total_tokens);
        input_tokens = input_tokens.saturating_add(u.input_tokens);
        output_tokens = output_tokens.saturating_add(u.output_tokens);
        if let Some(v) = u.thought_tokens {
            thought_tokens = Some(thought_tokens.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = u.cached_read_tokens {
            cached_read_tokens = Some(cached_read_tokens.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = u.cached_write_tokens {
            cached_write_tokens = Some(cached_write_tokens.unwrap_or(0).saturating_add(v));
        }
    }
    TokenUsage {
        total_tokens,
        input_tokens,
        output_tokens,
        thought_tokens,
        cached_read_tokens,
        cached_write_tokens,
    }
}

/// Handshake payload sent when a session's ACP worker finishes startup.
/// How a worker established its ACP session on startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeOutcome {
    /// Fresh session created with `session/new` (no prior ACP session id).
    Fresh,
    /// Reconnected to an existing ACP session via `session/resume` or `session/load`.
    Resumed,
    /// Attempted to resume a prior ACP session id, but fell back to `session/new`.
    Fallback(String),
}

#[derive(Debug)]
pub struct ReadyInfo {
    pub acp_session_id: String,
    pub resume_outcome: ResumeOutcome,
    pub cancel: CancelHandle,
    pub steer: SteerHandle,
    pub supports_steering: bool,
    pub embedded_context: bool,
    pub supports_image: bool,
    pub models: ModelState,
    pub effort: EffortState,
    pub modes: SessionModeState,
    pub extra_config: Vec<ExtraConfigOption>,
    pub commands: Vec<AvailableCommand>,
    pub usage: Option<UsageUpdate>,
}

/// A prompt plus any attached images, preserving `[Image #N]` placeholders so
/// popping a queued prompt back into the editor restores its attachments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedPrompt {
    pub text: String,
    pub images: Vec<(String, ImageAttachment)>,
}

impl QueuedPrompt {
    pub fn text_only(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
        }
    }

    pub fn with_images(text: String, images: Vec<(String, ImageAttachment)>) -> Self {
        Self { text, images }
    }

    pub fn attachments(&self) -> Vec<ImageAttachment> {
        self.images.iter().map(|(_, img)| img.clone()).collect()
    }
}

impl From<String> for QueuedPrompt {
    fn from(text: String) -> Self {
        Self::text_only(text)
    }
}

impl From<&str> for QueuedPrompt {
    fn from(text: &str) -> Self {
        Self::text_only(text.to_string())
    }
}

impl PartialEq<str> for QueuedPrompt {
    fn eq(&self, other: &str) -> bool {
        self.text == other && self.images.is_empty()
    }
}

impl PartialEq<&str> for QueuedPrompt {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other && self.images.is_empty()
    }
}

impl PartialEq<String> for QueuedPrompt {
    fn eq(&self, other: &String) -> bool {
        self.text == *other && self.images.is_empty()
    }
}

/// Result of submitting a prompt to a session (either normally or immediately).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// Dispatched immediately as a new `session/prompt` turn.
    Sent,
    /// Appended (or prepended) to the session's queue while busy or starting.
    Queued,
    /// Injected into the running turn via native ACP `_session/steering`.
    Steered,
    /// Cancelled the running turn and placed the prompt at the front of the
    /// queue so it dispatches as soon as cancellation settles.
    Interrupting,
    /// Session cannot accept prompts (e.g. `Status::Failed`).
    Rejected,
}

/// A worktree that was kept on close because it had uncommitted changes or commits.
#[derive(Debug)]
pub struct KeptWorktree {
    pub worktree: Worktree,
    pub state: WorktreeState,
}

/// Outcome of shutting down a session (agent stopped, worktree released).
#[derive(Debug)]
pub struct ClosedSession {
    pub name: String,
    pub key: String,
    pub message: String,
    pub kept_worktree: Option<KeptWorktree>,
    /// True if an untouched worktree was automatically deleted on close.
    pub worktree_removed: bool,
}

/// Worker -> UI messages.
#[derive(Debug)]
pub enum UiMsg {
    Ready(Box<ReadyInfo>),
    /// `session/set_model` failed; the model is unchanged.
    ModelFailed(String),
    /// Setting the effort level failed; the effort is unchanged.
    EffortFailed(String),
    /// Setting the session mode failed; the mode is unchanged.
    ModeFailed(String),
    Event(Event),
    Permission(PermissionRequest),
    Question(ElicitationRequest),
    TurnDone(StopReason),
    Error(String),
    /// A closed session finished shutting down (agent stopped, worktree
    /// released). Delivered after the session is gone from the UI.
    Closed(ClosedSession),
}

#[derive(Debug)]
pub struct Msg {
    pub session: usize,
    pub body: UiMsg,
}

enum WorkerCmd {
    Prompt(QueuedPrompt),
    SetModel(String),
    SetEffort(String),
    SetMode(String),
    SetConfigOption {
        config_id: String,
        value: String,
    },
    Reset {
        preferred_model: Option<String>,
        preferred_effort: Option<String>,
        preferred_mode: Option<String>,
    },
    Quit,
}

pub struct Session {
    pub id: usize,
    /// Key of this session's on-disk record (see `store`).
    pub key: String,
    pub spec: &'static AgentSpec,
    /// Optional user-assigned label for distinguishing parallel sessions.
    pub label: Option<String>,
    /// Optional task name grouping related sessions together.
    pub task: Option<String>,
    pub entries: Vec<Entry>,
    pub status: Status,
    /// Set when a turn completes while this session is in the background;
    /// cleared once the user switches to it.
    pub attention: bool,
    pub pending: Option<PermissionRequest>,
    pub pending_question: Option<ElicitationRequest>,
    /// FIFO queue of follow-up prompts waiting to run once the session is ready
    /// or the current turn finishes.
    pub queue: VecDeque<QueuedPrompt>,
    pub worktree: Option<Worktree>,
    /// Cached git dirty/ahead counts for `worktree`.
    pub worktree_state: Option<WorktreeState>,
    /// Last-known GitHub PR associated with this session's branch.
    pub pr: Option<PrInfo>,
    /// When the current turn started; `None` while not running.
    pub turn_started: Option<Instant>,
    /// Models the agent advertised; empty until it is ready.
    pub models: ModelState,
    /// Model to apply once the agent is up (restored from the record).
    preferred_model: Option<String>,
    /// Effort levels the agent advertised for the current model; empty if unsupported.
    pub effort: EffortState,
    /// Effort level to apply once the agent is up (restored from the record).
    preferred_effort: Option<String>,
    /// Execution/permission modes the agent advertised; empty if unsupported.
    pub modes: SessionModeState,
    /// Additional select config options advertised beyond model/thought_level/mode
    /// (e.g. future planner/executor options).
    pub extra_config: Vec<ExtraConfigOption>,
    /// Session mode to apply once the agent is up (from `--mode` or restored record).
    preferred_mode: Option<String>,
    /// Slash commands advertised by the agent (`available_commands_update`).
    pub commands: Vec<AvailableCommand>,
    /// Live context window, cost, and token usage reported by the agent.
    pub usage: SessionUsage,
    /// ACP session id returned by the agent (persisted for `session/resume` / `session/load`).
    pub acp_session_id: Option<String>,
    /// True when restored from an on-disk record without an active worker yet.
    restored_from_disk: bool,
    /// Set after sending `WorkerCmd::Reset` until the fresh `UiMsg::Ready` (or
    /// `UiMsg::Error`) arrives so late events from the cleared ACP session are
    /// ignored.
    awaiting_reset: bool,
    /// Original launch/project directory persisted on `Record::cwd` (empty for detached tests).
    origin_cwd: PathBuf,
    /// Working directory of the agent (worktree path or origin/launch cwd).
    dir: PathBuf,
    /// Whether the agent advertised `promptCapabilities.embeddedContext`.
    embedded_context: bool,
    /// Whether the agent advertised `promptCapabilities.image`.
    supports_image: bool,
    /// Whether the agent advertised `_meta.steering.supported`.
    supports_steering: bool,
    /// Set when `send_now` cancelled an active turn so the front queued prompt
    /// dispatches automatically once `StopReason::Cancelled` arrives.
    interrupt_for_next: bool,
    /// Already-echoed steered prompts that received `promptRequired` or an RPC
    /// error and must be dispatched as a normal turn without duplicating
    /// `Entry::User`.
    steer_fallback: VecDeque<QueuedPrompt>,
    /// Steered prompts currently in flight, retained so fallback preserves any
    /// attached images.
    pending_steers: VecDeque<QueuedPrompt>,
    cancel: Option<CancelHandle>,
    steer: Option<SteerHandle>,
    ui_tx: Option<Sender<Msg>>,
    cmd_tx: Sender<WorkerCmd>,
    perm_tx: Sender<Option<String>>,
    question_tx: Sender<ElicitationResponse>,
    thread: Option<JoinHandle<()>>,
}

impl Session {
    /// Start a session; the agent is installed (if needed) and launched on a
    /// worker thread, reporting back through `ui_tx`. The agent runs in the
    /// worktree if there is one, else in `cwd`.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        id: usize,
        spec: &'static AgentSpec,
        cwd: PathBuf,
        worktree: Option<Worktree>,
        model: Option<String>,
        effort: Option<String>,
        mode: Option<String>,
        ui_tx: Sender<Msg>,
    ) -> Self {
        let dir = worktree
            .as_ref()
            .map_or_else(|| cwd.clone(), |w| w.path.clone());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (perm_tx, _perm_rx) = mpsc::channel();
        let (question_tx, _question_rx) = mpsc::channel();
        let mut s = Self::new(id, spec, dir, cmd_tx, perm_tx, question_tx);
        s.origin_cwd = cwd;
        s.worktree = worktree;
        s.refresh_worktree_state();
        s.preferred_model = model;
        s.preferred_effort = effort;
        s.preferred_mode = mode;
        s.ui_tx = Some(ui_tx);
        s.status = Status::Dormant;
        s.wake();
        s
    }

    /// Reconstruct a session from a persisted `Record` without spawning its
    /// agent process yet. The worker launches lazily on the first prompt or
    /// explicit `wake()`, attempting ACP `session/resume` or `session/load`
    /// when `rec.session_id` is present.
    pub fn restored(
        id: usize,
        key: String,
        spec: &'static AgentSpec,
        fallback_cwd: PathBuf,
        worktree: Option<Worktree>,
        rec: Record,
        ui_tx: Sender<Msg>,
    ) -> Self {
        let origin_cwd = rec.cwd;
        let dir = worktree.as_ref().map_or_else(
            || {
                if origin_cwd.is_dir() {
                    origin_cwd.clone()
                } else {
                    fallback_cwd
                }
            },
            |w| w.path.clone(),
        );
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (perm_tx, _perm_rx) = mpsc::channel();
        let (question_tx, _question_rx) = mpsc::channel();
        let mut s = Self::new(id, spec, dir, cmd_tx, perm_tx, question_tx);
        s.key = key;
        s.label = rec.label;
        s.task = rec.task;
        s.entries = rec.entries;
        s.status = Status::Dormant;
        s.origin_cwd = origin_cwd;
        s.worktree = worktree;
        s.refresh_worktree_state();
        s.pr = rec.pr;
        s.preferred_model = rec.model;
        s.preferred_effort = rec.effort;
        s.preferred_mode = rec.mode;
        s.acp_session_id = rec.session_id;
        s.restored_from_disk = true;
        s.ui_tx = Some(ui_tx);
        s
    }

    /// Spawn the worker thread for a `Dormant` (or `Failed`) session.
    /// Returns `true` if a new worker was launched.
    pub fn wake(&mut self) -> bool {
        if !matches!(self.status, Status::Dormant | Status::Failed) {
            return false;
        }
        let Some(ui_tx) = self.ui_tx.clone() else {
            return false;
        };
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (perm_tx, perm_rx) = mpsc::channel();
        let (question_tx, question_rx) = mpsc::channel();
        let id = self.id;
        let spec = self.spec;
        let worker_dir = self.dir.clone();
        let resume_session_id = self.acp_session_id.clone();
        let preferred_model = self
            .models
            .current
            .clone()
            .or_else(|| self.preferred_model.clone());
        let preferred_effort = self
            .effort
            .current
            .clone()
            .or_else(|| self.preferred_effort.clone());
        let preferred_mode = self
            .modes
            .current
            .clone()
            .or_else(|| self.preferred_mode.clone());
        let handle = thread::spawn(move || {
            worker(
                id,
                spec,
                worker_dir,
                resume_session_id,
                preferred_model,
                preferred_effort,
                preferred_mode,
                ui_tx,
                cmd_rx,
                perm_rx,
                question_rx,
            )
        });
        self.cmd_tx = cmd_tx;
        self.perm_tx = perm_tx;
        self.question_tx = question_tx;
        self.cancel = None;
        self.steer = None;
        self.pending = None;
        self.pending_question = None;
        self.status = Status::Starting;
        self.thread = Some(handle);
        true
    }

    fn new(
        id: usize,
        spec: &'static AgentSpec,
        dir: PathBuf,
        cmd_tx: Sender<WorkerCmd>,
        perm_tx: Sender<Option<String>>,
        question_tx: Sender<ElicitationResponse>,
    ) -> Self {
        Self {
            id,
            key: store::new_key(spec.id),
            spec,
            label: None,
            task: None,
            entries: Vec::new(),
            status: Status::Starting,
            attention: false,
            pending: None,
            pending_question: None,
            queue: VecDeque::new(),
            worktree: None,
            worktree_state: None,
            pr: None,
            turn_started: None,
            models: ModelState::default(),
            preferred_model: None,
            effort: EffortState::default(),
            preferred_effort: None,
            modes: SessionModeState::default(),
            extra_config: Vec::new(),
            preferred_mode: None,
            commands: Vec::new(),
            usage: SessionUsage::default(),
            acp_session_id: None,
            restored_from_disk: false,
            awaiting_reset: false,
            origin_cwd: PathBuf::new(),
            dir,
            embedded_context: false,
            supports_image: false,
            supports_steering: false,
            interrupt_for_next: false,
            steer_fallback: VecDeque::new(),
            pending_steers: VecDeque::new(),
            cancel: None,
            steer: None,
            ui_tx: None,
            cmd_tx,
            perm_tx,
            question_tx,
            thread: None,
        }
    }

    /// A session with no worker, for tests.
    #[cfg(test)]
    pub fn detached(id: usize, spec: &'static AgentSpec) -> (Self, Receiver<Option<String>>) {
        let (s, perm_rx, _question_rx) = Self::detached_with_questions(id, spec);
        (s, perm_rx)
    }

    /// A session with no worker exposing both permission and question channels, for tests.
    #[cfg(test)]
    pub fn detached_with_questions(
        id: usize,
        spec: &'static AgentSpec,
    ) -> (
        Self,
        Receiver<Option<String>>,
        Receiver<ElicitationResponse>,
    ) {
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (perm_tx, perm_rx) = mpsc::channel();
        let (question_tx, question_rx) = mpsc::channel();
        (
            Self::new(id, spec, PathBuf::from("."), cmd_tx, perm_tx, question_tx),
            perm_rx,
            question_rx,
        )
    }

    /// Directory this session operates in (its worktree if isolated, else its
    /// original directory if present, else `fallback`).
    pub fn dir<'a>(&'a self, fallback: &'a std::path::Path) -> &'a std::path::Path {
        if let Some(w) = &self.worktree {
            w.path.as_path()
        } else if !self.origin_cwd.as_os_str().is_empty() && self.origin_cwd.is_dir() {
            self.origin_cwd.as_path()
        } else {
            fallback
        }
    }

    /// Original project directory recorded for this session, if set.
    pub fn origin_cwd(&self) -> Option<&std::path::Path> {
        (!self.origin_cwd.as_os_str().is_empty()).then_some(self.origin_cwd.as_path())
    }

    /// Whether this session has any transcript entries or user-assigned metadata
    /// worth saving to disk.
    pub fn has_content(&self) -> bool {
        !self.entries.is_empty() || self.label.is_some() || self.task.is_some()
    }

    /// Whether this session has any conversation entries (user/agent messages,
    /// thoughts, tool calls, or subagents) as opposed to only system notices.
    pub fn has_conversation(&self) -> bool {
        self.entries.iter().any(|e| !matches!(e, Entry::Notice(_)))
    }

    /// Display label for a child subagent session id, if known in this session.
    pub fn subagent_label(&self, session_id: &str) -> Option<String> {
        let Entry::Subagent {
            session_id: sid,
            title,
            description,
            ..
        } = find_subagent(&self.entries, session_id)?
        else {
            return None;
        };
        if !title.is_empty() {
            Some(title.clone())
        } else if let Some(desc) = description.as_deref().filter(|d| !d.is_empty()) {
            Some(desc.to_string())
        } else {
            Some(sid.clone())
        }
    }

    /// Number of active (`running` or `requires_action`) child subagents in this session.
    pub fn active_subagent_count(&self) -> usize {
        count_active_subagents(&self.entries)
    }

    /// Human-friendly title: `<label> · <agent>` when renamed, else `<agent>`.
    pub fn display_title(&self) -> String {
        match &self.label {
            Some(label) => format!("{label} · {}", self.spec.name),
            None => self.spec.name.to_string(),
        }
    }

    /// Refresh cached dirty/ahead counts from the session's git worktree.
    pub fn refresh_worktree_state(&mut self) {
        self.worktree_state = self.worktree.as_ref().and_then(|w| w.state().ok());
    }

    /// What to persist for this session (`closed = false` for active sessions).
    pub fn record(&self, cwd: &std::path::Path) -> Record {
        self.build_record(cwd, false)
    }

    /// Archived record written when the user explicitly closes a session.
    pub fn record_closed(&self, cwd: &std::path::Path) -> Record {
        self.build_record(cwd, true)
    }

    fn build_record(&self, fallback_cwd: &std::path::Path, closed: bool) -> Record {
        let cwd = if self.origin_cwd.as_os_str().is_empty() {
            fallback_cwd.to_path_buf()
        } else {
            self.origin_cwd.clone()
        };
        Record {
            agent: self.spec.id.to_string(),
            cwd,
            worktree: self.worktree.clone(),
            entries: self.entries.clone(),
            model: self
                .models
                .current
                .clone()
                .or_else(|| self.preferred_model.clone()),
            effort: self
                .effort
                .current
                .clone()
                .or_else(|| self.preferred_effort.clone()),
            mode: self
                .modes
                .current
                .clone()
                .or_else(|| self.preferred_mode.clone()),
            label: self.label.clone(),
            session_id: self.acp_session_id.clone(),
            task: self.task.clone(),
            closed,
            updated_at: Some(store::now_millis()),
            pr: self.pr.clone(),
        }
    }

    pub fn can_prompt(&self) -> bool {
        self.status == Status::Idle
    }

    /// Id of the model in use, if the agent reported one.
    pub fn model(&self) -> Option<&str> {
        self.models.current.as_deref()
    }

    /// Human name of the model in use.
    pub fn model_name(&self) -> Option<String> {
        self.model().map(|id| self.models.display(id))
    }

    /// Ask the agent to switch models (only between turns).
    pub fn set_model(&mut self, id: String) {
        if self.can_prompt() && self.models.available.iter().any(|m| m.id == id) {
            let _ = self.cmd_tx.send(WorkerCmd::SetModel(id));
        }
    }

    fn note_model(&mut self, id: String) {
        if self.models.current.as_deref() != Some(&id) {
            let name = self.models.display(&id);
            self.entries.push(Entry::Notice(format!("model: {name}")));
            self.models.current = Some(id);
            self.usage.invalidate_cache_for_model_switch();
        }
    }

    /// Id of the effort level in use, if the agent reported one.
    pub fn effort(&self) -> Option<&str> {
        self.effort.current.as_deref()
    }

    /// Human name of the effort level in use.
    pub fn effort_name(&self) -> Option<String> {
        self.effort().map(|id| self.effort.display(id))
    }

    /// Ask the agent to switch effort levels (only between turns).
    pub fn set_effort(&mut self, id: String) {
        if self.can_prompt() && self.effort.available.iter().any(|e| e.id == id) {
            let _ = self.cmd_tx.send(WorkerCmd::SetEffort(id));
        }
    }

    fn note_effort(&mut self, id: String) {
        if self.effort.current.as_deref() != Some(&id) {
            let name = self.effort.display(&id);
            self.entries.push(Entry::Notice(format!("effort: {name}")));
            self.effort.current = Some(id);
        }
    }

    /// Id of the session mode in use, if the agent reported one.
    pub fn session_mode(&self) -> Option<&str> {
        self.modes.current.as_deref()
    }

    /// Human name of the session mode in use.
    pub fn session_mode_name(&self) -> Option<String> {
        self.session_mode().map(|id| self.modes.display(id))
    }

    /// Ask the agent to switch an arbitrary ACP `configOptions` select entry
    /// (only between turns), e.g. planner/executor options when advertised.
    pub fn set_config_option(&mut self, config_id: String, value: String) {
        if self.can_prompt()
            && self
                .extra_config
                .iter()
                .any(|o| o.id == config_id && o.available.iter().any(|a| a.id == value))
        {
            let _ = self
                .cmd_tx
                .send(WorkerCmd::SetConfigOption { config_id, value });
        }
    }

    /// Ask the agent to switch session modes (only between turns).
    pub fn set_session_mode(&mut self, id: String) {
        if self.can_prompt() && self.modes.available.iter().any(|m| m.id == id) {
            let _ = self.cmd_tx.send(WorkerCmd::SetMode(id));
        }
    }

    fn note_mode(&mut self, id: String) {
        if self.modes.current.as_deref() != Some(&id) {
            let name = self.modes.display(&id);
            self.entries.push(Entry::Notice(format!("mode: {name}")));
            self.modes.current = Some(id);
        }
    }

    /// Whether the session is currently mid-turn (running or waiting on a
    /// permission/question prompt).
    pub fn is_busy(&self) -> bool {
        matches!(
            self.status,
            Status::Running | Status::AwaitingPermission | Status::AwaitingQuestion
        )
    }

    /// Whether the agent advertised native ACP mid-turn steering (`_session/steering`).
    pub fn supports_steering(&self) -> bool {
        self.supports_steering
    }

    /// Whether the agent advertised `promptCapabilities.image`.
    pub fn supports_image(&self) -> bool {
        self.supports_image
    }

    #[cfg(test)]
    pub fn set_supports_image(&mut self, supported: bool) {
        self.supports_image = supported;
    }

    /// Whether the session is currently cancelling a running turn in order to
    /// dispatch the front queued prompt immediately.
    pub fn is_interrupting(&self) -> bool {
        self.interrupt_for_next
    }

    pub fn send_prompt(&mut self, prompt: QueuedPrompt) {
        if !self.can_prompt() {
            return;
        }
        self.send_prompt_inner(prompt, true);
    }

    fn send_prompt_inner(&mut self, prompt: QueuedPrompt, echo_user: bool) {
        if echo_user {
            self.entries.push(Entry::User(prompt.text.clone()));
        }
        if !self.supports_image {
            let omitted = prompt
                .images
                .iter()
                .filter(|(_, img)| img.uri.is_none())
                .count();
            if omitted > 0 {
                let noun = if omitted == 1 { "image" } else { "images" };
                self.entries.push(Entry::Notice(format!(
                    "{} does not support image attachments; omitted {omitted} clipboard {noun}",
                    self.spec.name
                )));
            }
        }
        self.status = Status::Running;
        self.attention = false;
        self.turn_started = Some(Instant::now());
        self.usage.begin_turn();
        let _ = self.cmd_tx.send(WorkerCmd::Prompt(prompt));
    }

    /// Submit a prompt normally: sends immediately when idle, wakes a dormant
    /// or failed session on demand, otherwise appends to the session's FIFO
    /// queue (including while `Status::Starting`).
    pub fn queue_prompt(&mut self, prompt: QueuedPrompt) -> SubmitOutcome {
        if matches!(self.status, Status::Dormant | Status::Failed) {
            if self.wake() {
                self.queue.push_back(prompt);
                return SubmitOutcome::Queued;
            }
            if self.status == Status::Failed {
                return SubmitOutcome::Rejected;
            }
        }
        if self.can_prompt() {
            self.send_prompt(prompt);
            SubmitOutcome::Sent
        } else {
            self.queue.push_back(prompt);
            SubmitOutcome::Queued
        }
    }

    /// Submit a prompt immediately:
    /// - When idle: starts a turn right away.
    /// - When dormant or failed: wakes the worker and prepends the prompt to
    ///   the front of the queue so it runs on `Ready`.
    /// - When running and the agent supports native ACP steering: injects via
    ///   `_session/steering` without cancelling the turn.
    /// - When running without steering: cancels the active turn and prepends
    ///   the prompt to the front of the queue so it dispatches on settlement.
    /// - When starting: prepends to the front of the queue so it runs on `Ready`.
    pub fn send_now(&mut self, prompt: QueuedPrompt) -> SubmitOutcome {
        if matches!(self.status, Status::Dormant | Status::Failed) {
            if self.wake() {
                self.queue.push_front(prompt);
                return SubmitOutcome::Queued;
            }
            if self.status == Status::Failed {
                return SubmitOutcome::Rejected;
            }
        }
        if self.can_prompt() {
            self.send_prompt(prompt);
            return SubmitOutcome::Sent;
        }
        if matches!(self.status, Status::Starting | Status::Dormant) {
            self.queue.push_front(prompt);
            return SubmitOutcome::Queued;
        }
        if self.status == Status::Running && self.supports_steering {
            if let Some(steer) = &self.steer {
                let attachments = prompt.attachments();
                let (blocks, omitted) = crate::files::expand_prompt(
                    &prompt.text,
                    &attachments,
                    &self.dir,
                    self.embedded_context,
                    self.supports_image,
                );
                if steer.steer(prompt.text.clone(), blocks).is_ok() {
                    self.entries.push(Entry::User(prompt.text.clone()));
                    if omitted > 0 {
                        let noun = if omitted == 1 { "image" } else { "images" };
                        self.entries.push(Entry::Notice(format!(
                            "{} does not support image attachments; omitted {omitted} clipboard {noun}",
                            self.spec.name
                        )));
                    }
                    self.pending_steers.push_back(prompt);
                    self.attention = false;
                    return SubmitOutcome::Steered;
                }
            }
        }
        self.queue.push_front(prompt);
        self.interrupt_for_next = true;
        self.cancel_raw();
        SubmitOutcome::Interrupting
    }

    /// Pop the front queued prompt and dispatch it immediately (sending if idle,
    /// or steering / interrupting if busy).
    pub fn send_next_queued(&mut self) -> SubmitOutcome {
        let Some(prompt) = self.queue.pop_front() else {
            return SubmitOutcome::Rejected;
        };
        if self.queue.is_empty() {
            self.interrupt_for_next = false;
        }
        self.send_now(prompt)
    }

    /// Remove and return the most recently queued prompt (for editing).
    pub fn pop_last_queued(&mut self) -> Option<QueuedPrompt> {
        let item = self.queue.pop_back();
        if self.queue.is_empty() {
            self.interrupt_for_next = false;
        }
        item
    }

    /// Drop all queued prompts and return how many were removed.
    pub fn clear_queue(&mut self) -> usize {
        let n = self.queue.len();
        self.queue.clear();
        self.interrupt_for_next = false;
        n
    }

    /// Clear the conversation transcript, context usage, and queued prompts,
    /// and start a fresh ACP session in place (preserving the agent, working
    /// directory / worktree, label, task, and current model/effort/mode).
    ///
    /// Returns `false` if the session is currently mid-turn or starting.
    pub fn reset(&mut self) -> bool {
        if !matches!(self.status, Status::Idle | Status::Dormant | Status::Failed) {
            return false;
        }
        let preferred_model = self
            .models
            .current
            .clone()
            .or_else(|| self.preferred_model.clone());
        let preferred_effort = self
            .effort
            .current
            .clone()
            .or_else(|| self.preferred_effort.clone());
        let preferred_mode = self
            .modes
            .current
            .clone()
            .or_else(|| self.preferred_mode.clone());

        self.entries.clear();
        self.attention = false;
        self.pending = None;
        self.pending_question = None;
        self.queue.clear();
        self.turn_started = None;
        self.usage = SessionUsage::default();
        self.acp_session_id = None;
        self.restored_from_disk = false;
        self.interrupt_for_next = false;
        self.steer_fallback.clear();
        self.pending_steers.clear();
        self.preferred_model = preferred_model.clone();
        self.preferred_effort = preferred_effort.clone();
        self.preferred_mode = preferred_mode.clone();

        match self.status {
            Status::Idle => {
                if self.thread.is_some() {
                    self.cancel = None;
                    self.steer = None;
                    if self
                        .cmd_tx
                        .send(WorkerCmd::Reset {
                            preferred_model,
                            preferred_effort,
                            preferred_mode,
                        })
                        .is_ok()
                    {
                        self.status = Status::Starting;
                        self.awaiting_reset = true;
                    } else {
                        self.thread = None;
                        self.models = ModelState::default();
                        self.effort = EffortState::default();
                        self.modes = SessionModeState::default();
                        self.status = Status::Dormant;
                        self.awaiting_reset = false;
                    }
                }
            }
            Status::Dormant | Status::Failed => {
                self.cancel = None;
                self.steer = None;
                self.thread = None;
                self.models = ModelState::default();
                self.effort = EffortState::default();
                self.modes = SessionModeState::default();
                self.status = Status::Dormant;
                self.awaiting_reset = false;
            }
            Status::Starting
            | Status::Running
            | Status::AwaitingPermission
            | Status::AwaitingQuestion => return false,
        }
        true
    }

    fn dispatch_next(&mut self, auto_drain: bool) {
        if !auto_drain || !self.can_prompt() {
            return;
        }
        if let Some(prompt) = self.steer_fallback.pop_front() {
            self.send_prompt_inner(prompt, false);
            return;
        }
        if let Some(prompt) = self.queue.pop_front() {
            self.send_prompt_inner(prompt, true);
        }
    }

    fn take_pending_steer(&mut self, text: String) -> QueuedPrompt {
        if let Some(pos) = self.pending_steers.iter().position(|p| p.text == text) {
            if let Some(p) = self.pending_steers.remove(pos) {
                return p;
            }
        }
        QueuedPrompt::text_only(text)
    }

    /// Answer a pending permission request (`None` cancels the turn).
    pub fn answer_permission(&mut self, option_id: Option<String>) {
        if self.pending.take().is_some() {
            self.status = Status::Running;
            let _ = self.perm_tx.send(option_id);
        }
    }

    /// Answer a pending interactive question (`elicitation/create`).
    pub fn answer_question(&mut self, response: ElicitationResponse) {
        if self.pending_question.take().is_some() {
            self.status = Status::Running;
            let _ = self.question_tx.send(response);
        }
    }

    /// Interrupt the running turn (explicit user cancel; pauses any queued
    /// prompts instead of auto-dispatching them on cancellation).
    pub fn cancel(&mut self) {
        self.interrupt_for_next = false;
        self.cancel_raw();
    }

    fn cancel_raw(&mut self) {
        if !self.is_busy() {
            return;
        }
        // Any pending permission or question must be answered cancelled first.
        self.answer_permission(None);
        self.answer_question(ElicitationResponse::Cancel);
        if let Some(h) = &self.cancel {
            let _ = h.cancel();
        }
    }

    /// Stop the agent, then release the worktree (on a background thread, so
    /// the UI never waits). Reports back with `UiMsg::Closed`.
    pub fn close(mut self, ui_tx: Sender<Msg>) {
        self.cancel();
        let _ = self.cmd_tx.send(WorkerCmd::Quit);
        let id = self.id;
        let key = self.key.clone();
        let thread = self.thread.take();
        let worktree = self.worktree.take();
        let name = self.display_title();
        thread::spawn(move || {
            if let Some(t) = thread {
                let _ = t.join();
            }
            let (message, kept_worktree, worktree_removed) = match worktree {
                None => (format!("{name} session closed"), None, false),
                Some(w) => match w.release() {
                    Ok(Released::Removed) => {
                        (format!("{name} session closed (no changes)"), None, true)
                    }
                    Ok(Released::Kept {
                        path,
                        branch,
                        state,
                    }) => (
                        format!("{name} session closed; kept {branch} at {}", path.display()),
                        Some(KeptWorktree { worktree: w, state }),
                        false,
                    ),
                    Err(e) => (
                        format!("{name} session closed; worktree cleanup failed: {e}"),
                        None,
                        false,
                    ),
                },
            };
            let _ = ui_tx.send(Msg {
                session: id,
                body: UiMsg::Closed(ClosedSession {
                    name,
                    key,
                    message,
                    kept_worktree,
                    worktree_removed,
                }),
            });
        });
    }

    pub fn apply(&mut self, body: UiMsg) {
        if self.awaiting_reset
            && !matches!(body, UiMsg::Ready(_) | UiMsg::Error(_) | UiMsg::Closed(_))
        {
            return;
        }
        match body {
            UiMsg::Closed(_) => {}
            UiMsg::Ready(info) => {
                self.awaiting_reset = false;
                let info = *info;
                self.acp_session_id = Some(info.acp_session_id);
                self.cancel = Some(info.cancel);
                self.steer = Some(info.steer);
                self.supports_steering = info.supports_steering;
                self.embedded_context = info.embedded_context;
                self.supports_image = info.supports_image;
                self.status = Status::Idle;
                self.models = info.models;
                self.preferred_model = None;
                self.effort = info.effort;
                self.preferred_effort = None;
                self.modes = info.modes;
                self.extra_config = info.extra_config;
                self.preferred_mode = None;
                self.commands = info.commands;
                if let Some(u) = info.usage {
                    self.usage.apply_update(u);
                }
                let restored_from_disk = std::mem::take(&mut self.restored_from_disk);
                match info.resume_outcome {
                    ResumeOutcome::Resumed => {
                        self.entries
                            .push(Entry::Notice("resumed previous session context".into()));
                    }
                    ResumeOutcome::Fallback(reason) => {
                        self.entries.push(Entry::Notice(reason));
                    }
                    ResumeOutcome::Fresh if restored_from_disk => {
                        self.entries.push(Entry::Notice(
                            "restored from a previous run; the agent does not remember it".into(),
                        ));
                    }
                    ResumeOutcome::Fresh => {}
                }
                self.dispatch_next(true);
            }
            UiMsg::ModelFailed(e) => self
                .entries
                .push(Entry::Notice(format!("could not change model: {e}"))),
            UiMsg::EffortFailed(e) => self
                .entries
                .push(Entry::Notice(format!("could not change effort: {e}"))),
            UiMsg::ModeFailed(e) => self
                .entries
                .push(Entry::Notice(format!("could not change mode: {e}"))),
            UiMsg::Event(e) => self.apply_event(e),
            UiMsg::Permission(req) => {
                self.pending = Some(req);
                self.status = Status::AwaitingPermission;
            }
            UiMsg::Question(req) => {
                self.pending_question = Some(req);
                self.status = Status::AwaitingQuestion;
            }
            UiMsg::TurnDone(stop) => {
                let interrupting = std::mem::take(&mut self.interrupt_for_next);
                self.pending_steers.clear();
                self.status = Status::Idle;
                self.turn_started = None;
                self.pending = None;
                self.pending_question = None;
                if stop != StopReason::EndTurn && !(stop == StopReason::Cancelled && interrupting) {
                    self.entries
                        .push(Entry::Notice(format!("stopped: {stop:?}")));
                }
                let auto_drain =
                    stop == StopReason::EndTurn || (stop == StopReason::Cancelled && interrupting);
                self.dispatch_next(auto_drain);
            }
            UiMsg::Error(e) => {
                self.awaiting_reset = false;
                self.status = Status::Failed;
                self.interrupt_for_next = false;
                self.steer_fallback.clear();
                self.pending_steers.clear();
                self.turn_started = None;
                self.pending = None;
                self.pending_question = None;
                self.entries.push(Entry::Notice(format!("error: {e}")));
            }
        }
    }

    fn apply_subagent_update(&mut self, update: SubagentUpdate) {
        if let Some(Entry::Subagent {
            title,
            description,
            state,
            ..
        }) = find_subagent_mut(&mut self.entries, &update.session_id)
        {
            if let Some(t) = update.title {
                *title = t;
            }
            if let Some(d) = update.description {
                *description = Some(d);
            }
            if let Some(mut next_state) = update.state {
                if let (
                    SubagentState::Idle {
                        usage: prev_usage,
                        error: prev_error,
                        ..
                    },
                    SubagentState::Idle {
                        usage: next_usage,
                        error: next_error,
                        ..
                    },
                ) = (&state, &mut next_state)
                {
                    if next_usage.is_none() {
                        *next_usage = prev_usage.clone();
                    }
                    if next_error.is_none() {
                        *next_error = prev_error.clone();
                    }
                }
                *state = next_state;
            }
            return;
        }
        let entry = Entry::Subagent {
            session_id: update.session_id,
            title: update.title.unwrap_or_default(),
            description: update.description,
            state: update.state.unwrap_or(SubagentState::Running),
            entries: Vec::new(),
        };
        if let Some(parent_sid) = update.parent_session_id {
            if let Some(Entry::Subagent { entries, .. }) =
                find_subagent_mut(&mut self.entries, &parent_sid)
            {
                entries.push(entry);
                return;
            }
        }
        self.entries.push(entry);
    }

    fn apply_event(&mut self, e: Event) {
        match e {
            Event::AgentText(_)
            | Event::AgentThought(_)
            | Event::ToolCall { .. }
            | Event::ToolUpdate { .. }
            | Event::Plan(_)
            | Event::SessionMessage { .. } => apply_transcript_event(&mut self.entries, e),
            Event::SubagentUpdated(update) => self.apply_subagent_update(update),
            Event::SubagentActivity { session_id, event } => {
                if let Some(Entry::Subagent { entries, .. }) =
                    find_subagent_mut(&mut self.entries, &session_id)
                {
                    apply_transcript_event(entries, *event);
                }
            }
            Event::ModelChanged(id) => self.note_model(id),
            Event::EffortChanged(id) => self.note_effort(id),
            Event::ModeChanged(id) => self.note_mode(id),
            Event::ConfigOptionsUpdated {
                models,
                effort,
                modes,
                extra,
            } => {
                let model_updated = models.is_some();
                if let Some(m) = models {
                    let prev = self.models.current.clone();
                    let next = m.current.clone();
                    self.models = m;
                    if let Some(id) = next {
                        if prev.as_deref() != Some(id.as_str()) {
                            let name = self.models.display(&id);
                            self.entries.push(Entry::Notice(format!("model: {name}")));
                            self.usage.invalidate_cache_for_model_switch();
                        }
                    }
                }
                let prev_effort = self.effort.current.clone();
                let next_effort = effort.unwrap_or_default();
                let next_effort_id = next_effort.current.clone();
                self.effort = next_effort;
                if let Some(id) = next_effort_id {
                    if prev_effort.as_deref() != Some(id.as_str())
                        && (!model_updated || prev_effort.is_some() || id != "default")
                    {
                        let name = self.effort.display(&id);
                        self.entries.push(Entry::Notice(format!("effort: {name}")));
                    }
                }
                if let Some(m) = modes {
                    let prev_mode = self.modes.current.clone();
                    let next_mode_id = m.current.clone();
                    self.modes = m;
                    if let Some(id) = next_mode_id {
                        if prev_mode.as_deref() != Some(id.as_str()) {
                            let name = self.modes.display(&id);
                            self.entries.push(Entry::Notice(format!("mode: {name}")));
                        }
                    }
                } else if self.modes.config_id.is_some() {
                    self.modes = SessionModeState::default();
                }
                self.extra_config = extra;
            }
            Event::AvailableCommands(cmds) => {
                self.commands = cmds;
            }
            Event::UsageUpdated(u) => {
                self.usage.apply_update(u);
            }
            Event::TurnUsage(t) => {
                self.usage.apply_tokens(t);
            }
            Event::LiveUsage { message_id, usage } => {
                self.usage.apply_live_tokens(message_id, usage);
            }
            Event::CacheActivity { ttl } => {
                self.usage.record_cache(ttl);
            }
            Event::SteerPromptRequired(text) => {
                let prompt = self.take_pending_steer(text);
                if self.can_prompt() {
                    self.send_prompt_inner(prompt, false);
                } else {
                    self.steer_fallback.push_back(prompt);
                }
            }
            Event::SteerFailed { text, .. } => {
                self.supports_steering = false;
                let prompt = self.take_pending_steer(text);
                if self.can_prompt() {
                    self.send_prompt_inner(prompt, false);
                } else {
                    self.steer_fallback.push_back(prompt);
                    self.interrupt_for_next = true;
                    self.cancel_raw();
                }
            }
            Event::Other(_) => {}
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WorkerCmd::Quit);
    }
}

fn apply_transcript_event(entries: &mut Vec<Entry>, e: Event) {
    match e {
        Event::AgentText(t) => match entries.last_mut() {
            Some(Entry::Agent(s)) => s.push_str(&t),
            _ => entries.push(Entry::Agent(t)),
        },
        Event::AgentThought(t) => match entries.last_mut() {
            Some(Entry::Thought(s)) => s.push_str(&t),
            _ => entries.push(Entry::Thought(t)),
        },
        Event::ToolCall {
            id,
            title,
            kind,
            status,
            content,
        } => entries.push(Entry::Tool {
            id,
            title,
            kind,
            status,
            detail: content,
        }),
        Event::ToolUpdate {
            id,
            title,
            status,
            content,
        } => {
            if status.is_some() || title.is_some() || !content.is_empty() {
                for entry in entries.iter_mut().rev() {
                    if let Entry::Tool {
                        id: tid,
                        title: cur_title,
                        status: cur_status,
                        detail,
                        ..
                    } = entry
                    {
                        if *tid == id {
                            if let Some(new_status) = status {
                                *cur_status = new_status;
                            }
                            if let Some(new_title) = title {
                                if !new_title.is_empty() {
                                    *cur_title = new_title;
                                }
                            }
                            if !content.is_empty() {
                                *detail = content;
                            }
                            break;
                        }
                    }
                }
            }
        }
        Event::Plan(items) => {
            let list = items
                .iter()
                .map(|i| format!("- {i}"))
                .collect::<Vec<_>>()
                .join("\n");
            entries.push(Entry::Notice(format!("plan:\n{list}")));
        }
        Event::SessionMessage { text, chunk, .. } => {
            if text.is_empty() {
                return;
            }
            if chunk {
                match entries.last_mut() {
                    Some(Entry::User(s)) => s.push_str(&text),
                    _ => entries.push(Entry::User(text)),
                }
            } else {
                entries.push(Entry::User(text));
            }
        }
        _ => {}
    }
}

fn find_subagent<'a>(entries: &'a [Entry], session_id: &str) -> Option<&'a Entry> {
    for entry in entries.iter().rev() {
        if let Entry::Subagent {
            session_id: sid,
            entries: children,
            ..
        } = entry
        {
            if sid == session_id {
                return Some(entry);
            }
            if let Some(found) = find_subagent(children, session_id) {
                return Some(found);
            }
        }
    }
    None
}

fn find_subagent_mut<'a>(entries: &'a mut [Entry], session_id: &str) -> Option<&'a mut Entry> {
    for entry in entries.iter_mut().rev() {
        let is_match =
            matches!(entry, Entry::Subagent { session_id: sid, .. } if sid == session_id);
        if is_match {
            return Some(entry);
        }
        if let Entry::Subagent {
            entries: children, ..
        } = entry
        {
            if let Some(found) = find_subagent_mut(children, session_id) {
                return Some(found);
            }
        }
    }
    None
}

fn count_active_subagents(entries: &[Entry]) -> usize {
    let mut count = 0;
    for entry in entries {
        if let Entry::Subagent {
            state,
            entries: children,
            ..
        } = entry
        {
            if state.is_active() {
                count += 1;
            }
            count += count_active_subagents(children);
        }
    }
    count
}

/// Establish an ACP session on `client`: prefer `session/resume` (no history
/// replay) then `session/load` when `resume_session_id` is given and supported,
/// falling back cleanly to `session/new` if unsupported or rejected.
pub(crate) fn open_or_resume_session(
    client: &mut AcpClient,
    spec_name: &str,
    cwd: &std::path::Path,
    resume_session_id: Option<&str>,
    session_meta: Option<serde_json::Value>,
) -> Result<(String, ResumeOutcome), String> {
    if let Some(want_sid) = resume_session_id {
        if client.supports_resume_session() {
            match client.resume_session_with_meta(want_sid, cwd, session_meta.clone()) {
                Ok(sid) => return Ok((sid, ResumeOutcome::Resumed)),
                Err(e) => {
                    let sid = client
                        .new_session_with_meta(cwd, session_meta)
                        .map_err(|ne| ne.to_string())?;
                    return Ok((
                        sid,
                        ResumeOutcome::Fallback(format!(
                            "could not resume previous session ({e}); started a fresh agent"
                        )),
                    ));
                }
            }
        }
        if client.supports_load_session() {
            match client.load_session_with_meta(want_sid, cwd, session_meta.clone()) {
                Ok(sid) => return Ok((sid, ResumeOutcome::Resumed)),
                Err(e) => {
                    let sid = client
                        .new_session_with_meta(cwd, session_meta)
                        .map_err(|ne| ne.to_string())?;
                    return Ok((
                        sid,
                        ResumeOutcome::Fallback(format!(
                            "could not load previous session ({e}); started a fresh agent"
                        )),
                    ));
                }
            }
        }
        let sid = client
            .new_session_with_meta(cwd, session_meta)
            .map_err(|e| e.to_string())?;
        return Ok((
            sid,
            ResumeOutcome::Fallback(format!(
                "{spec_name} does not support session resume; started a fresh agent"
            )),
        ));
    }
    let sid = client
        .new_session_with_meta(cwd, session_meta)
        .map_err(|e| e.to_string())?;
    Ok((sid, ResumeOutcome::Fresh))
}

fn session_meta_for(spec: &AgentSpec) -> Option<serde_json::Value> {
    (spec.id == "claude").then(|| {
        serde_json::json!({
            "claudeCode": {
                "emitRawSDKMessages": [
                    { "type": "assistant" },
                    { "type": "result" },
                ],
            },
        })
    })
}

fn apply_preferred_config(
    client: &mut AcpClient,
    sid: &str,
    preferred_model: Option<String>,
    preferred_effort: Option<String>,
    preferred_mode: Option<String>,
) {
    // Re-apply a restored model first (changing models may update available
    // effort levels), then re-apply any restored effort level and mode.
    if let Some(want) = preferred_model {
        let m = client.models();
        if m.current.as_deref() != Some(&want) && m.available.iter().any(|a| a.id == want) {
            let _ = client.set_model(sid, &want);
        }
    }
    if let Some(want) = preferred_effort {
        let e = client.effort();
        if e.current.as_deref() != Some(&want) && e.available.iter().any(|a| a.id == want) {
            let _ = client.set_effort(sid, &want);
        }
    }
    if let Some(want) = preferred_mode {
        let m = client.modes();
        if let Some(chosen) = m
            .available
            .iter()
            .find(|a| a.id.eq_ignore_ascii_case(&want) || a.name.eq_ignore_ascii_case(&want))
            .map(|a| a.id.clone())
        {
            if m.current.as_deref() != Some(chosen.as_str()) {
                let _ = client.set_mode(sid, &chosen);
            }
        }
    }
}

fn build_ready_info(client: &AcpClient, sid: &str, resume_outcome: ResumeOutcome) -> ReadyInfo {
    ReadyInfo {
        acp_session_id: sid.to_string(),
        resume_outcome,
        cancel: client.cancel_handle(sid),
        steer: client.steer_handle(sid),
        supports_steering: client.supports_steering(),
        embedded_context: client.supports_embedded_context(),
        supports_image: client.supports_image(),
        models: client.models().clone(),
        effort: client.effort().clone(),
        modes: client.modes().clone(),
        extra_config: client.extra_config().to_vec(),
        commands: client.commands().to_vec(),
        usage: client.usage().cloned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn worker(
    id: usize,
    spec: &'static AgentSpec,
    cwd: PathBuf,
    resume_session_id: Option<String>,
    preferred_model: Option<String>,
    preferred_effort: Option<String>,
    preferred_mode: Option<String>,
    ui_tx: Sender<Msg>,
    cmd_rx: Receiver<WorkerCmd>,
    perm_rx: Receiver<Option<String>>,
    question_rx: Receiver<ElicitationResponse>,
) {
    let send = |body: UiMsg| {
        let _ = ui_tx.send(Msg { session: id, body });
    };
    let run = || -> Result<(), String> {
        let program = install::ensure(spec).map_err(|e| e.to_string())?;
        let mut client = AcpClient::spawn(&program.to_string_lossy(), spec.args, &cwd)
            .map_err(|e| e.to_string())?;
        client.initialize().map_err(|e| e.to_string())?;
        let session_meta = session_meta_for(spec);
        let (mut sid, resume_outcome) = open_or_resume_session(
            &mut client,
            spec.name,
            &cwd,
            resume_session_id.as_deref(),
            session_meta.clone(),
        )?;
        apply_preferred_config(
            &mut client,
            &sid,
            preferred_model,
            preferred_effort,
            preferred_mode,
        );
        send(UiMsg::Ready(Box::new(build_ready_info(
            &client,
            &sid,
            resume_outcome,
        ))));
        loop {
            let _ = client.poll_updates(|e| send(UiMsg::Event(e)));
            let cmd = match cmd_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(cmd) => cmd,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let prompt = match cmd {
                WorkerCmd::Prompt(prompt) => prompt,
                WorkerCmd::Reset {
                    preferred_model,
                    preferred_effort,
                    preferred_mode,
                } => {
                    sid = match client.new_session_with_meta(&cwd, session_meta.clone()) {
                        Ok(new_sid) => new_sid,
                        Err(_) => {
                            // Some ACP adapters only support one session per process;
                            // transparently respawn a fresh process on fallback.
                            let mut fresh =
                                AcpClient::spawn(&program.to_string_lossy(), spec.args, &cwd)
                                    .map_err(|e| e.to_string())?;
                            fresh.initialize().map_err(|e| e.to_string())?;
                            let new_sid = fresh
                                .new_session_with_meta(&cwd, session_meta.clone())
                                .map_err(|e| e.to_string())?;
                            client = fresh;
                            new_sid
                        }
                    };
                    apply_preferred_config(
                        &mut client,
                        &sid,
                        preferred_model,
                        preferred_effort,
                        preferred_mode,
                    );
                    send(UiMsg::Ready(Box::new(build_ready_info(
                        &client,
                        &sid,
                        ResumeOutcome::Fresh,
                    ))));
                    continue;
                }
                WorkerCmd::SetModel(id) => {
                    let prev_cmds = client.commands().to_vec();
                    let prev_usage = client.usage().cloned();
                    match client.set_model(&sid, &id) {
                        Ok(()) => {
                            let effort = (!client.effort().available.is_empty())
                                .then(|| client.effort().clone());
                            let modes = (!client.modes().available.is_empty()
                                && client.modes().config_id.is_some())
                            .then(|| client.modes().clone());
                            send(UiMsg::Event(Event::ConfigOptionsUpdated {
                                models: Some(client.models().clone()),
                                effort,
                                modes,
                                extra: client.extra_config().to_vec(),
                            }));
                            if client.commands() != prev_cmds.as_slice() {
                                send(UiMsg::Event(Event::AvailableCommands(
                                    client.commands().to_vec(),
                                )));
                            }
                            if client.usage() != prev_usage.as_ref() {
                                if let Some(u) = client.usage().cloned() {
                                    send(UiMsg::Event(Event::UsageUpdated(u)));
                                }
                            }
                        }
                        Err(e) => send(UiMsg::ModelFailed(e.to_string())),
                    }
                    continue;
                }
                WorkerCmd::SetEffort(id) => {
                    let prev_cmds = client.commands().to_vec();
                    let prev_usage = client.usage().cloned();
                    match client.set_effort(&sid, &id) {
                        Ok(()) => {
                            if client.effort().available.is_empty() {
                                send(UiMsg::Event(Event::EffortChanged(id)));
                            } else {
                                let modes = (!client.modes().available.is_empty()
                                    && client.modes().config_id.is_some())
                                .then(|| client.modes().clone());
                                send(UiMsg::Event(Event::ConfigOptionsUpdated {
                                    models: None,
                                    effort: Some(client.effort().clone()),
                                    modes,
                                    extra: client.extra_config().to_vec(),
                                }));
                            }
                            if client.commands() != prev_cmds.as_slice() {
                                send(UiMsg::Event(Event::AvailableCommands(
                                    client.commands().to_vec(),
                                )));
                            }
                            if client.usage() != prev_usage.as_ref() {
                                if let Some(u) = client.usage().cloned() {
                                    send(UiMsg::Event(Event::UsageUpdated(u)));
                                }
                            }
                        }
                        Err(e) => send(UiMsg::EffortFailed(e.to_string())),
                    }
                    continue;
                }
                WorkerCmd::SetMode(id) => {
                    let prev_cmds = client.commands().to_vec();
                    let prev_usage = client.usage().cloned();
                    match client.set_mode(&sid, &id) {
                        Ok(()) => {
                            if client.modes().config_id.is_some()
                                && !client.modes().available.is_empty()
                            {
                                let effort = (!client.effort().available.is_empty())
                                    .then(|| client.effort().clone());
                                send(UiMsg::Event(Event::ConfigOptionsUpdated {
                                    models: None,
                                    effort,
                                    modes: Some(client.modes().clone()),
                                    extra: client.extra_config().to_vec(),
                                }));
                            } else {
                                send(UiMsg::Event(Event::ModeChanged(id)));
                            }
                            if client.commands() != prev_cmds.as_slice() {
                                send(UiMsg::Event(Event::AvailableCommands(
                                    client.commands().to_vec(),
                                )));
                            }
                            if client.usage() != prev_usage.as_ref() {
                                if let Some(u) = client.usage().cloned() {
                                    send(UiMsg::Event(Event::UsageUpdated(u)));
                                }
                            }
                        }
                        Err(e) => send(UiMsg::ModeFailed(e.to_string())),
                    }
                    continue;
                }
                WorkerCmd::SetConfigOption { config_id, value } => {
                    let prev_cmds = client.commands().to_vec();
                    let prev_usage = client.usage().cloned();
                    match client.set_config_option(&sid, &config_id, &value) {
                        Ok(()) => {
                            let effort = (!client.effort().available.is_empty())
                                .then(|| client.effort().clone());
                            let modes = (!client.modes().available.is_empty()
                                && client.modes().config_id.is_some())
                            .then(|| client.modes().clone());
                            send(UiMsg::Event(Event::ConfigOptionsUpdated {
                                models: Some(client.models().clone()),
                                effort,
                                modes,
                                extra: client.extra_config().to_vec(),
                            }));
                            if client.commands() != prev_cmds.as_slice() {
                                send(UiMsg::Event(Event::AvailableCommands(
                                    client.commands().to_vec(),
                                )));
                            }
                            if client.usage() != prev_usage.as_ref() {
                                if let Some(u) = client.usage().cloned() {
                                    send(UiMsg::Event(Event::UsageUpdated(u)));
                                }
                            }
                        }
                        Err(e) => send(UiMsg::ModelFailed(e.to_string())),
                    }
                    continue;
                }
                WorkerCmd::Quit => break,
            };
            let attachments = prompt.attachments();
            let (blocks, _) = crate::files::expand_prompt(
                &prompt.text,
                &attachments,
                &cwd,
                client.supports_embedded_context(),
                client.supports_image(),
            );
            let stop = client
                .prompt_blocks(
                    &sid,
                    &blocks,
                    |e| send(UiMsg::Event(e)),
                    |req| {
                        send(UiMsg::Permission(req.clone()));
                        perm_rx.recv().ok().flatten()
                    },
                    |req| {
                        send(UiMsg::Question(req.clone()));
                        question_rx.recv().unwrap_or(ElicitationResponse::Cancel)
                    },
                )
                .map_err(|e| e.to_string())?;
            send(UiMsg::TurnDone(stop));
        }
        Ok(())
    };
    if let Err(e) = run() {
        send(UiMsg::Error(e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::acp::PermissionOption;
    use crate::agent::find;

    fn session() -> (Session, Receiver<Option<String>>) {
        Session::detached(0, find("claude").unwrap())
    }

    #[test]
    fn text_chunks_merge_and_tool_updates_apply() {
        let (mut s, _) = session();
        s.status = Status::Running;
        s.apply(UiMsg::Event(Event::AgentText("hel".into())));
        s.apply(UiMsg::Event(Event::AgentText("lo".into())));
        s.apply(UiMsg::Event(Event::ToolCall {
            id: "t1".into(),
            title: "ls".into(),
            kind: "execute".into(),
            status: "pending".into(),
            content: vec![ToolContent::Text("running...".into())],
        }));
        s.apply(UiMsg::Event(Event::ToolUpdate {
            id: "t1".into(),
            title: Some("ls -la".into()),
            status: None,
            content: vec![ToolContent::Text("Cargo.toml\nsrc".into())],
        }));
        // A status-only update must keep the existing detail intact.
        s.apply(UiMsg::Event(Event::ToolUpdate {
            id: "t1".into(),
            title: None,
            status: Some("completed".into()),
            content: vec![],
        }));
        assert_eq!(s.entries[0], Entry::Agent("hello".into()));
        assert_eq!(
            s.entries[1],
            Entry::Tool {
                id: "t1".into(),
                title: "ls -la".into(),
                kind: "execute".into(),
                status: "completed".into(),
                detail: vec![ToolContent::Text("Cargo.toml\nsrc".into())],
            }
        );
        s.apply(UiMsg::TurnDone(StopReason::EndTurn));
        assert_eq!(s.status, Status::Idle);
    }

    #[test]
    fn old_tool_entry_without_detail_deserializes() {
        let legacy = r#"{"Tool":{"id":"t1","title":"ls","kind":"execute","status":"completed"}}"#;
        let entry: Entry = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            entry,
            Entry::Tool {
                id: "t1".into(),
                title: "ls".into(),
                kind: "execute".into(),
                status: "completed".into(),
                detail: vec![],
            }
        );
    }

    #[test]
    fn permission_round_trip_and_cancel() {
        let (mut s, perm_rx) = session();
        s.apply(UiMsg::Permission(PermissionRequest {
            tool_call_id: "c".into(),
            options: vec![PermissionOption {
                id: "ok".into(),
                name: "Allow".into(),
                kind: "allow_once".into(),
            }],
            ..Default::default()
        }));
        assert_eq!(s.status, Status::AwaitingPermission);
        s.answer_permission(Some("ok".into()));
        assert_eq!(perm_rx.try_recv().unwrap(), Some("ok".into()));
        assert_eq!(s.status, Status::Running);

        s.apply(UiMsg::Permission(PermissionRequest {
            tool_call_id: "c2".into(),
            ..Default::default()
        }));
        s.cancel();
        assert_eq!(perm_rx.try_recv().unwrap(), None);
    }

    #[test]
    fn question_round_trip_and_cancel() {
        let (mut s, _, question_rx) = Session::detached_with_questions(0, find("claude").unwrap());
        s.apply(UiMsg::Question(ElicitationRequest {
            session_id: None,
            message: "Pick one".into(),
            fields: vec![],
        }));
        assert_eq!(s.status, Status::AwaitingQuestion);
        let mut content = serde_json::Map::new();
        content.insert("k".into(), serde_json::json!("v"));
        s.answer_question(ElicitationResponse::Accept(content.clone()));
        assert_eq!(
            question_rx.try_recv().unwrap(),
            ElicitationResponse::Accept(content)
        );
        assert_eq!(s.status, Status::Running);

        s.apply(UiMsg::Question(ElicitationRequest {
            session_id: None,
            message: "Another".into(),
            fields: vec![],
        }));
        s.cancel();
        assert_eq!(question_rx.try_recv().unwrap(), ElicitationResponse::Cancel);
    }

    #[test]
    fn model_changes_are_logged_once() {
        use crate::agent::acp::ModelInfo;
        let (mut s, _) = session();
        s.models = ModelState {
            current: Some("a".into()),
            available: vec![
                ModelInfo {
                    id: "a".into(),
                    name: "Alpha".into(),
                },
                ModelInfo {
                    id: "b".into(),
                    name: "Beta".into(),
                },
            ],
            ..Default::default()
        };
        s.apply(UiMsg::Event(Event::ModelChanged("a".into())));
        assert!(s.entries.is_empty());
        s.apply(UiMsg::Event(Event::ModelChanged("b".into())));
        assert_eq!(s.entries, vec![Entry::Notice("model: Beta".into())]);
        assert_eq!(s.model_name().as_deref(), Some("Beta"));
        assert_eq!(
            s.record(std::path::Path::new(".")).model.as_deref(),
            Some("b")
        );
    }

    #[test]
    fn effort_changes_and_config_sync_update_state_and_record() {
        use crate::agent::acp::{ModelInfo, SelectOptionInfo};
        let (mut s, _) = session();
        s.models = ModelState {
            current: Some("opus".into()),
            available: vec![
                ModelInfo {
                    id: "opus".into(),
                    name: "Opus".into(),
                },
                ModelInfo {
                    id: "haiku".into(),
                    name: "Haiku".into(),
                },
            ],
            config_id: Some("model".into()),
        };
        s.effort = EffortState {
            current: Some("default".into()),
            available: vec![
                SelectOptionInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: None,
                },
                SelectOptionInfo {
                    id: "high".into(),
                    name: "High".into(),
                    description: None,
                },
            ],
            config_id: Some("effort".into()),
        };

        // Re-applying current effort is a no-op.
        s.apply(UiMsg::Event(Event::EffortChanged("default".into())));
        assert!(s.entries.is_empty());

        // Switching to high logs once and updates record.
        s.apply(UiMsg::Event(Event::EffortChanged("high".into())));
        assert_eq!(s.entries, vec![Entry::Notice("effort: High".into())]);
        assert_eq!(s.effort_name().as_deref(), Some("High"));
        assert_eq!(
            s.record(std::path::Path::new(".")).effort.as_deref(),
            Some("high")
        );

        // Switching to a model with no effort clears effort state and logs model.
        s.apply(UiMsg::Event(Event::ConfigOptionsUpdated {
            models: Some(ModelState {
                current: Some("haiku".into()),
                available: s.models.available.clone(),
                config_id: Some("model".into()),
            }),
            effort: None,
            modes: None,
            extra: Vec::new(),
        }));
        assert_eq!(s.model_name().as_deref(), Some("Haiku"));
        assert!(s.effort.available.is_empty());
        assert_eq!(s.effort(), None);
        assert_eq!(
            s.entries.last(),
            Some(&Entry::Notice("model: Haiku".into()))
        );

        // Failure notice is logged cleanly.
        s.apply(UiMsg::EffortFailed("rpc error".into()));
        assert_eq!(
            s.entries.last(),
            Some(&Entry::Notice("could not change effort: rpc error".into()))
        );
    }

    #[test]
    fn mode_updates_log_persist_and_preserve_legacy_modes() {
        use crate::agent::acp::SelectOptionInfo;

        let (mut s, _) = session();
        s.modes = SessionModeState {
            current: Some("default".into()),
            available: vec![
                SelectOptionInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: None,
                },
                SelectOptionInfo {
                    id: "plan".into(),
                    name: "Plan Mode".into(),
                    description: Some("Read-only planning".into()),
                },
                SelectOptionInfo {
                    id: "bypassPermissions".into(),
                    name: "Auto".into(),
                    description: None,
                },
            ],
            config_id: None, // legacy modes
        };

        // Re-applying current mode is a no-op.
        s.apply(UiMsg::Event(Event::ModeChanged("default".into())));
        assert!(s.entries.is_empty());

        // Switching logs once and updates record.
        s.apply(UiMsg::Event(Event::ModeChanged("bypassPermissions".into())));
        assert_eq!(s.entries, vec![Entry::Notice("mode: Auto".into())]);
        assert_eq!(s.session_mode_name().as_deref(), Some("Auto"));
        assert_eq!(
            s.record(std::path::Path::new(".")).mode.as_deref(),
            Some("bypassPermissions")
        );

        // A config_option_update with `modes: None` does not clobber legacy modes.
        s.apply(UiMsg::Event(Event::ConfigOptionsUpdated {
            models: None,
            effort: None,
            modes: None,
            extra: Vec::new(),
        }));
        assert_eq!(s.session_mode(), Some("bypassPermissions"));

        // A config_option_update with `modes: Some(...)` updates mode state & logs.
        let mut cfg_modes = s.modes.clone();
        cfg_modes.config_id = Some("mode".into());
        cfg_modes.current = Some("plan".into());
        s.apply(UiMsg::Event(Event::ConfigOptionsUpdated {
            models: None,
            effort: None,
            modes: Some(cfg_modes),
            extra: Vec::new(),
        }));
        assert_eq!(s.session_mode_name().as_deref(), Some("Plan Mode"));
        assert_eq!(
            s.entries.last(),
            Some(&Entry::Notice("mode: Plan Mode".into()))
        );

        // Failure notice is logged cleanly.
        s.apply(UiMsg::ModeFailed("unsupported".into()));
        assert_eq!(
            s.entries.last(),
            Some(&Entry::Notice("could not change mode: unsupported".into()))
        );
    }

    #[test]
    fn prompt_only_when_idle() {
        let (mut s, _) = session();
        s.send_prompt("nope".into());
        assert!(s.entries.is_empty());
        s.status = Status::Idle;
        s.send_prompt("yes".into());
        assert_eq!(s.entries, vec![Entry::User("yes".into())]);
        assert_eq!(s.status, Status::Running);
    }

    #[test]
    fn display_title_and_record_include_custom_label() {
        let (mut s, _) = session();
        assert_eq!(s.display_title(), "Claude Code");
        assert_eq!(s.record(std::path::Path::new(".")).label, None);

        s.label = Some("fix-retry".into());
        assert_eq!(s.display_title(), "fix-retry · Claude Code");
        assert_eq!(
            s.record(std::path::Path::new(".")).label.as_deref(),
            Some("fix-retry")
        );
    }

    #[test]
    fn refresh_worktree_state_tracks_dirty_and_ahead_commits() {
        use std::process::Command;

        let run = |dir: &std::path::Path, args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };

        let repo = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        run(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo.path().join("a.txt"), "a").unwrap();
        run(repo.path(), &["add", "."]);
        run(repo.path(), &["commit", "-q", "-m", "init"]);

        let wt = Worktree::create(repo.path(), root.path(), "claude").unwrap();
        let (mut s, _) = session();
        s.worktree = Some(wt);
        s.refresh_worktree_state();
        assert_eq!(
            s.worktree_state,
            Some(WorktreeState {
                dirty: false,
                commits: 0
            })
        );

        let wt_path = s.worktree.as_ref().unwrap().path.clone();
        std::fs::write(wt_path.join("b.txt"), "b").unwrap();
        s.refresh_worktree_state();
        assert_eq!(
            s.worktree_state,
            Some(WorktreeState {
                dirty: true,
                commits: 0
            })
        );

        run(&wt_path, &["add", "."]);
        run(&wt_path, &["commit", "-q", "-m", "work"]);
        s.refresh_worktree_state();
        assert_eq!(
            s.worktree_state,
            Some(WorktreeState {
                dirty: false,
                commits: 1
            })
        );
    }

    #[test]
    fn available_commands_update_replaces_session_commands() {
        let (mut s, _) = session();
        assert!(s.commands.is_empty());
        let first = vec![
            AvailableCommand {
                name: "compact".into(),
                description: "Compact history".into(),
                input_hint: None,
            },
            AvailableCommand {
                name: "web".into(),
                description: "Search the web".into(),
                input_hint: Some("query".into()),
            },
        ];
        s.apply(UiMsg::Event(Event::AvailableCommands(first.clone())));
        assert_eq!(s.commands, first);

        // Replacement clears previous commands.
        s.apply(UiMsg::Event(Event::AvailableCommands(vec![])));
        assert!(s.commands.is_empty());
    }

    #[test]
    fn usage_events_update_context_preserve_cost_and_handle_compaction() {
        let (mut s, _) = session();
        assert!(!s.usage.has_data());
        assert_eq!(s.usage.context_pct(), None);

        // Turn 1 end-of-turn update includes cost.
        s.apply(UiMsg::Event(Event::UsageUpdated(UsageUpdate {
            used: 80_000,
            size: 200_000,
            cost: Some(CostInfo {
                amount: 0.12,
                currency: "USD".into(),
            }),
        })));
        assert!(s.usage.has_data());
        assert_eq!(s.usage.context_used, Some(80_000));
        assert_eq!(s.usage.context_size, Some(200_000));
        assert!((s.usage.context_pct().unwrap() - 40.0).abs() < 1e-6);
        assert_eq!(
            s.usage.cost,
            Some(CostInfo {
                amount: 0.12,
                currency: "USD".into(),
            })
        );

        // Mid-turn update on Turn 2 omits cost: previous cost is preserved.
        s.apply(UiMsg::Event(Event::UsageUpdated(UsageUpdate {
            used: 120_000,
            size: 200_000,
            cost: None,
        })));
        assert_eq!(s.usage.context_used, Some(120_000));
        assert!((s.usage.context_pct().unwrap() - 60.0).abs() < 1e-6);
        assert_eq!(
            s.usage.cost,
            Some(CostInfo {
                amount: 0.12,
                currency: "USD".into(),
            })
        );

        // Compaction drops used tokens while keeping window size and cost.
        s.apply(UiMsg::Event(Event::UsageUpdated(UsageUpdate {
            used: 15_000,
            size: 200_000,
            cost: None,
        })));
        assert_eq!(s.usage.context_used, Some(15_000));
        assert!((s.usage.context_pct().unwrap() - 7.5).abs() < 1e-6);
        assert!(s.usage.cost.is_some());

        // TurnUsage stores token breakdown.
        let tok = TokenUsage {
            total_tokens: 15_000,
            input_tokens: 12_000,
            output_tokens: 3_000,
            thought_tokens: Some(400),
            cached_read_tokens: Some(8_000),
            cached_write_tokens: Some(500),
        };
        s.apply(UiMsg::Event(Event::TurnUsage(tok.clone())));
        assert_eq!(s.usage.tokens, Some(tok));
    }

    #[test]
    fn live_usage_deduplicates_message_ids_resets_across_turns_and_yields_to_turn_usage() {
        let (mut s, _) = session();
        s.send_prompt("first".into());

        // Multi-block assistant message repeats the same API message id: update in place.
        s.apply(UiMsg::Event(Event::LiveUsage {
            message_id: Some("msg_1".into()),
            usage: TokenUsage {
                total_tokens: 40_110,
                input_tokens: 10,
                output_tokens: 100,
                thought_tokens: None,
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(40_000),
            },
        }));
        s.apply(UiMsg::Event(Event::LiveUsage {
            message_id: Some("msg_1".into()),
            usage: TokenUsage {
                total_tokens: 40_310,
                input_tokens: 10,
                output_tokens: 300,
                thought_tokens: None,
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(40_000),
            },
        }));
        assert_eq!(
            s.usage
                .tokens
                .as_ref()
                .and_then(TokenUsage::uncached_input_tokens),
            Some(40_010)
        );

        // Second API call within the same turn accumulates cleanly.
        s.apply(UiMsg::Event(Event::LiveUsage {
            message_id: Some("msg_2".into()),
            usage: TokenUsage {
                total_tokens: 41_905,
                input_tokens: 5,
                output_tokens: 200,
                thought_tokens: None,
                cached_read_tokens: Some(40_500),
                cached_write_tokens: Some(1_200),
            },
        }));
        assert_eq!(
            s.usage
                .tokens
                .as_ref()
                .and_then(TokenUsage::uncached_input_tokens),
            Some(41_215)
        );

        // Starting a new turn preserves the previous badge until the next live call arrives.
        s.status = Status::Idle;
        s.send_prompt("second".into());
        assert_eq!(
            s.usage
                .tokens
                .as_ref()
                .and_then(TokenUsage::uncached_input_tokens),
            Some(41_215)
        );
        s.apply(UiMsg::Event(Event::LiveUsage {
            message_id: Some("msg_3".into()),
            usage: TokenUsage {
                total_tokens: 42_508,
                input_tokens: 8,
                output_tokens: 100,
                thought_tokens: None,
                cached_read_tokens: Some(42_000),
                cached_write_tokens: Some(400),
            },
        }));
        assert_eq!(
            s.usage
                .tokens
                .as_ref()
                .and_then(TokenUsage::uncached_input_tokens),
            Some(408)
        );

        // Authoritative TurnUsage at turn completion replaces live snapshots.
        let final_tok = TokenUsage {
            total_tokens: 42_600,
            input_tokens: 10,
            output_tokens: 190,
            thought_tokens: None,
            cached_read_tokens: Some(42_000),
            cached_write_tokens: Some(400),
        };
        s.apply(UiMsg::Event(Event::TurnUsage(final_tok.clone())));
        assert_eq!(s.usage.tokens, Some(final_tok));
    }

    #[test]
    fn cache_state_tracks_ttl_expiration_refresh_and_model_switch() {
        let mut cache = CacheState::default();
        assert_eq!(cache.status(), None);

        let t0 = Instant::now();
        // First turn writes a 1h cache.
        cache.record(Some(CacheTtl::OneHour), t0);
        assert_eq!(
            cache.status_at(t0 + Duration::from_secs(600)),
            Some(CacheStatus::Warm {
                ttl: CacheTtl::OneHour,
                remaining: Duration::from_secs(3000),
            })
        );

        // Pure cache read refreshes the timer and preserves the 1h tier.
        let t1 = t0 + Duration::from_secs(1200);
        cache.record(None, t1);
        assert_eq!(
            cache.status_at(t1 + Duration::from_secs(600)),
            Some(CacheStatus::Warm {
                ttl: CacheTtl::OneHour,
                remaining: Duration::from_secs(3000),
            })
        );

        // Passing the 1h mark transitions to Expired.
        assert_eq!(
            cache.status_at(t1 + Duration::from_secs(3600)),
            Some(CacheStatus::Expired {
                ttl: CacheTtl::OneHour,
                by_model_switch: false,
            })
        );

        // Downgrading to 5m tier (e.g. overage credits) updates TTL.
        let t2 = t1 + Duration::from_secs(4000);
        cache.record(Some(CacheTtl::FiveMinutes), t2);
        assert_eq!(
            cache.status_at(t2 + Duration::from_secs(300)),
            Some(CacheStatus::Expired {
                ttl: CacheTtl::FiveMinutes,
                by_model_switch: false,
            })
        );

        // Switching models invalidates the prompt cache immediately.
        let (mut s, _) = session();
        s.models.current = Some("sonnet".into());
        s.apply(UiMsg::Event(Event::CacheActivity {
            ttl: Some(CacheTtl::OneHour),
        }));
        assert!(matches!(
            s.usage.cache.status(),
            Some(CacheStatus::Warm { .. })
        ));
        s.apply(UiMsg::Event(Event::ModelChanged("opus".into())));
        assert_eq!(
            s.usage.cache.status(),
            Some(CacheStatus::Expired {
                ttl: CacheTtl::OneHour,
                by_model_switch: true,
            })
        );
    }

    #[test]
    fn queue_drains_on_ready_and_fifo_across_turns() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (perm_tx, _perm_rx) = mpsc::channel();
        let (question_tx, _question_rx) = mpsc::channel();
        let mut s = Session::new(
            0,
            find("claude").unwrap(),
            PathBuf::from("."),
            cmd_tx,
            perm_tx,
            question_tx,
        );
        assert_eq!(s.status, Status::Starting);

        // Queue two prompts before Ready arrives.
        assert_eq!(s.queue_prompt("first".into()), SubmitOutcome::Queued);
        assert_eq!(s.queue_prompt("second".into()), SubmitOutcome::Queued);
        assert_eq!(s.queue.len(), 2);
        assert!(s.entries.is_empty());

        // Emulate Ready -> immediately dispatches "first".
        let client = AcpClient::spawn("sh", &["-c", "sleep 5"], std::path::Path::new(".")).unwrap();
        let cancel = client.cancel_handle("s1");
        let steer = client.steer_handle("s1");
        s.apply(UiMsg::Ready(Box::new(ReadyInfo {
            acp_session_id: "s1".into(),
            resume_outcome: ResumeOutcome::Fresh,
            cancel,
            steer,
            supports_steering: false,
            embedded_context: false,
            supports_image: false,
            models: ModelState::default(),
            effort: EffortState::default(),
            modes: SessionModeState::default(),
            extra_config: Vec::new(),
            commands: Vec::new(),
            usage: None,
        })));
        drop(client);
        assert_eq!(s.status, Status::Running);
        assert_eq!(s.entries, vec![Entry::User("first".into())]);
        assert_eq!(s.queue, VecDeque::from(vec![QueuedPrompt::from("second")]));
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Prompt(ref t)) if t == "first"));

        // First turn finishes -> automatically dispatches "second".
        s.apply(UiMsg::TurnDone(StopReason::EndTurn));
        assert_eq!(s.status, Status::Running);
        assert_eq!(
            s.entries,
            vec![Entry::User("first".into()), Entry::User("second".into())]
        );
        assert!(s.queue.is_empty());
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Prompt(ref t)) if t == "second"));

        // Second turn finishes -> becomes Idle.
        s.apply(UiMsg::TurnDone(StopReason::EndTurn));
        assert_eq!(s.status, Status::Idle);
    }

    #[test]
    fn send_now_interrupts_and_prepends_while_manual_cancel_pauses_queue() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (perm_tx, _perm_rx) = mpsc::channel();
        let (question_tx, _question_rx) = mpsc::channel();
        let mut s = Session::new(
            0,
            find("codex").unwrap(),
            PathBuf::from("."),
            cmd_tx,
            perm_tx,
            question_tx,
        );
        s.status = Status::Idle;
        assert_eq!(s.queue_prompt("t1".into()), SubmitOutcome::Sent);
        let _ = cmd_rx.try_recv();

        // Queue a follow-up, then send an urgent message immediately (no steering support).
        assert_eq!(s.queue_prompt("later".into()), SubmitOutcome::Queued);
        assert_eq!(s.send_now("urgent".into()), SubmitOutcome::Interrupting);
        assert!(s.is_interrupting());
        assert_eq!(
            s.queue,
            VecDeque::from(vec![
                QueuedPrompt::from("urgent"),
                QueuedPrompt::from("later"),
            ])
        );

        // Cancelled turn from interrupt-and-send suppresses `stopped: Cancelled` and runs "urgent".
        s.apply(UiMsg::TurnDone(StopReason::Cancelled));
        assert_eq!(s.status, Status::Running);
        assert!(!s.is_interrupting());
        assert_eq!(
            s.entries,
            vec![Entry::User("t1".into()), Entry::User("urgent".into())]
        );
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Prompt(ref t)) if t == "urgent"));

        // Explicit manual cancel pauses the remaining queue instead of auto-dispatching.
        s.cancel();
        s.apply(UiMsg::TurnDone(StopReason::Cancelled));
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.queue, VecDeque::from(vec![QueuedPrompt::from("later")]));
        assert!(matches!(s.entries.last(), Some(Entry::Notice(n)) if n.contains("Cancelled")));
        assert!(cmd_rx.try_recv().is_err());

        // Resuming dispatches the paused item.
        assert_eq!(s.send_next_queued(), SubmitOutcome::Sent);
        assert_eq!(s.status, Status::Running);
        assert!(s.queue.is_empty());
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Prompt(ref t)) if t == "later"));
    }

    #[test]
    fn steer_fallback_dispatches_without_duplicating_user_entry() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (perm_tx, _perm_rx) = mpsc::channel();
        let (question_tx, _question_rx) = mpsc::channel();
        let mut s = Session::new(
            0,
            find("claude").unwrap(),
            PathBuf::from("."),
            cmd_tx,
            perm_tx,
            question_tx,
        );
        s.status = Status::Idle;
        s.send_prompt("t1".into());
        let _ = cmd_rx.try_recv();

        // Simulate a steered message already echoed, then SteerPromptRequired arrives before TurnDone.
        s.entries.push(Entry::User("steered".into()));
        s.apply(UiMsg::Event(Event::SteerPromptRequired("steered".into())));
        s.apply(UiMsg::TurnDone(StopReason::EndTurn));
        assert_eq!(s.status, Status::Running);
        assert_eq!(
            s.entries,
            vec![Entry::User("t1".into()), Entry::User("steered".into())]
        );
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Prompt(ref t)) if t == "steered"));

        // SteerFailed disables steering, cancels, and dispatches on Cancelled without duplicate entry.
        s.supports_steering = true;
        s.entries.push(Entry::User("retry".into()));
        s.apply(UiMsg::Event(Event::SteerFailed {
            text: "retry".into(),
            message: "unsupported".into(),
        }));
        assert!(!s.supports_steering());
        assert!(s.is_interrupting());
        s.apply(UiMsg::TurnDone(StopReason::Cancelled));
        assert_eq!(s.status, Status::Running);
        assert_eq!(
            s.entries,
            vec![
                Entry::User("t1".into()),
                Entry::User("steered".into()),
                Entry::User("retry".into()),
            ]
        );
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Prompt(ref t)) if t == "retry"));
    }

    #[test]
    fn queued_image_prompt_round_trips_and_notes_unsupported_clipboard_images() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (perm_tx, _perm_rx) = mpsc::channel();
        let (question_tx, _question_rx) = mpsc::channel();
        let mut s = Session::new(
            0,
            find("claude").unwrap(),
            PathBuf::from("."),
            cmd_tx,
            perm_tx,
            question_tx,
        );
        s.status = Status::Idle;
        s.set_supports_image(true);

        let img = crate::files::load_image_bytes(
            b"\x89PNG\r\n\x1a\npayload",
            None,
            "clipboard".into(),
            None,
        )
        .unwrap();
        let prompt = QueuedPrompt::with_images(
            "describe [Image #1]".into(),
            vec![("[Image #1]".into(), img.clone())],
        );

        // Send when idle forwards attached image to worker.
        assert_eq!(s.queue_prompt(prompt.clone()), SubmitOutcome::Sent);
        assert_eq!(s.entries, vec![Entry::User("describe [Image #1]".into())]);
        match cmd_rx.try_recv().unwrap() {
            WorkerCmd::Prompt(sent) => {
                assert_eq!(sent.text, "describe [Image #1]");
                assert_eq!(sent.images.len(), 1);
                assert_eq!(sent.images[0].1.mime_type, "image/png");
            }
            _ => panic!("expected WorkerCmd::Prompt"),
        }

        // Queue while running, pop back preserves the attachment.
        assert_eq!(s.queue_prompt(prompt.clone()), SubmitOutcome::Queued);
        let popped = s.pop_last_queued().unwrap();
        assert_eq!(popped.text, "describe [Image #1]");
        assert_eq!(popped.images.len(), 1);

        // When supports_image is false, sending a clipboard-only image logs a clear notice.
        s.apply(UiMsg::TurnDone(StopReason::EndTurn));
        s.set_supports_image(false);
        assert_eq!(s.queue_prompt(prompt), SubmitOutcome::Sent);
        assert!(s
            .entries
            .iter()
            .any(|e| matches!(e, Entry::Notice(n) if n.contains("omitted 1 clipboard image"))));
    }

    #[test]
    fn open_or_resume_session_prefers_resume_then_load_then_falls_back_to_new() {
        let dir = tempfile::tempdir().unwrap();
        let make_script = |caps: &str, fail_resume: bool| {
            format!(
                r#"
import json, sys
caps = json.loads({caps:?})
for line in sys.stdin:
    msg = json.loads(line)
    m, mid = msg.get("method"), msg.get("id")
    if m == "initialize":
        print(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{
            "protocolVersion":1,
            "agentCapabilities":caps,
            "agentInfo":{{"name":"fake"}}
        }}}}), flush=True)
    elif m == "session/resume":
        if {fail}:
            print(json.dumps({{"jsonrpc":"2.0","id":mid,"error":{{"code":-32000,"message":"unknown session"}}}}), flush=True)
        else:
            print(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{}}}}), flush=True)
    elif m == "session/load":
        print(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{}}}}), flush=True)
    elif m == "session/new":
        print(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"sessionId":"fresh-1"}}}}), flush=True)
"#,
                fail = if fail_resume { "True" } else { "False" }
            )
        };

        // 1. Prefers session/resume when both resume and load are advertised.
        let s1 = make_script(
            r#"{"loadSession":true,"sessionCapabilities":{"resume":{}}}"#,
            false,
        );
        let mut c1 = AcpClient::spawn("python3", &["-c", &s1], dir.path()).unwrap();
        c1.initialize().unwrap();
        let (sid, outcome) =
            open_or_resume_session(&mut c1, "Claude", dir.path(), Some("old-1"), None).unwrap();
        assert_eq!(sid, "old-1");
        assert_eq!(outcome, ResumeOutcome::Resumed);

        // 2. Uses session/load when only loadSession is advertised.
        let s2 = make_script(r#"{"loadSession":true}"#, false);
        let mut c2 = AcpClient::spawn("python3", &["-c", &s2], dir.path()).unwrap();
        c2.initialize().unwrap();
        let (sid, outcome) =
            open_or_resume_session(&mut c2, "Claude", dir.path(), Some("old-2"), None).unwrap();
        assert_eq!(sid, "old-2");
        assert_eq!(outcome, ResumeOutcome::Resumed);

        // 3. Falls back to session/new when session/resume returns an RPC error.
        let s3 = make_script(r#"{"sessionCapabilities":{"resume":{}}}"#, true);
        let mut c3 = AcpClient::spawn("python3", &["-c", &s3], dir.path()).unwrap();
        c3.initialize().unwrap();
        let (sid, outcome) =
            open_or_resume_session(&mut c3, "Claude", dir.path(), Some("gone"), None).unwrap();
        assert_eq!(sid, "fresh-1");
        assert!(matches!(outcome, ResumeOutcome::Fallback(ref m) if m.contains("unknown session")));

        // 4. Falls back to session/new when neither capability is advertised.
        let s4 = make_script(r#"{}"#, false);
        let mut c4 = AcpClient::spawn("python3", &["-c", &s4], dir.path()).unwrap();
        c4.initialize().unwrap();
        let (sid, outcome) =
            open_or_resume_session(&mut c4, "Codex", dir.path(), Some("old-3"), None).unwrap();
        assert_eq!(sid, "fresh-1");
        assert!(matches!(
            outcome,
            ResumeOutcome::Fallback(ref m) if m.contains("does not support session resume")
        ));
    }

    #[test]
    fn restored_session_starts_dormant_preserves_session_id_and_applies_resume_outcome() {
        let (tx, _rx) = mpsc::channel();
        let rec = Record {
            agent: "claude".into(),
            cwd: PathBuf::from("/proj"),
            worktree: None,
            entries: vec![Entry::User("hi".into()), Entry::Agent("hello".into())],
            model: Some("sonnet".into()),
            effort: Some("high".into()),
            mode: Some("plan".into()),
            label: Some("demo".into()),
            session_id: Some("acp-77".into()),
            task: None,
            closed: false,
            updated_at: None,
            pr: None,
        };
        let mut s = Session::restored(
            1,
            "100-claude".into(),
            find("claude").unwrap(),
            PathBuf::from("/proj"),
            None,
            rec,
            tx,
        );
        assert_eq!(s.status, Status::Dormant);
        assert!(s.thread.is_none());
        assert_eq!(s.acp_session_id.as_deref(), Some("acp-77"));
        // Persisting while still dormant preserves session_id and preferred settings.
        let saved = s.record(std::path::Path::new("/proj"));
        assert_eq!(saved.session_id.as_deref(), Some("acp-77"));
        assert_eq!(saved.model.as_deref(), Some("sonnet"));
        assert_eq!(saved.effort.as_deref(), Some("high"));
        assert_eq!(saved.mode.as_deref(), Some("plan"));

        // Ready with Resumed logs a confirmation notice and keeps acp_session_id.
        let client = AcpClient::spawn("sh", &["-c", "sleep 5"], std::path::Path::new(".")).unwrap();
        s.apply(UiMsg::Ready(Box::new(ReadyInfo {
            acp_session_id: "acp-77".into(),
            resume_outcome: ResumeOutcome::Resumed,
            cancel: client.cancel_handle("acp-77"),
            steer: client.steer_handle("acp-77"),
            supports_steering: false,
            embedded_context: false,
            supports_image: false,
            models: ModelState::default(),
            effort: EffortState::default(),
            modes: SessionModeState::default(),
            extra_config: Vec::new(),
            commands: Vec::new(),
            usage: None,
        })));
        drop(client);
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.acp_session_id.as_deref(), Some("acp-77"));
        assert_eq!(
            s.entries.last(),
            Some(&Entry::Notice("resumed previous session context".into()))
        );
    }

    #[test]
    fn reset_clears_transcript_usage_queue_and_guards_stale_events() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (perm_tx, _perm_rx) = mpsc::channel();
        let (question_tx, _question_rx) = mpsc::channel();
        let mut s = Session::new(
            0,
            find("claude").unwrap(),
            PathBuf::from("."),
            cmd_tx,
            perm_tx,
            question_tx,
        );
        // Simulate a live worker thread handle so `reset()` sends `WorkerCmd::Reset`.
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        s.thread = Some(thread::spawn(move || {
            let _ = stop_rx.recv();
        }));
        s.status = Status::Idle;
        s.label = Some("oauth".into());
        s.task = Some("auth".into());
        s.acp_session_id = Some("old-sid".into());
        s.models.current = Some("opus".into());
        s.effort.current = Some("high".into());
        s.modes.current = Some("plan".into());
        s.entries.push(Entry::User("hello".into()));
        s.entries.push(Entry::Agent("world".into()));
        s.queue.push_back("queued".into());
        s.usage.apply_update(UsageUpdate {
            used: 42_000,
            size: 200_000,
            cost: None,
        });
        assert!(s.has_conversation());

        // Busy and starting sessions refuse reset.
        s.status = Status::Running;
        assert!(!s.reset());
        s.status = Status::Starting;
        assert!(!s.reset());

        // Idle live session resets and sends WorkerCmd::Reset with preserved preferences.
        s.status = Status::Idle;
        assert!(s.reset());
        assert_eq!(s.status, Status::Starting);
        assert!(s.entries.is_empty());
        assert!(s.queue.is_empty());
        assert!(!s.usage.has_data());
        assert_eq!(s.acp_session_id, None);
        assert_eq!(s.label.as_deref(), Some("oauth"));
        assert_eq!(s.task.as_deref(), Some("auth"));
        match cmd_rx.try_recv().unwrap() {
            WorkerCmd::Reset {
                preferred_model,
                preferred_effort,
                preferred_mode,
            } => {
                assert_eq!(preferred_model.as_deref(), Some("opus"));
                assert_eq!(preferred_effort.as_deref(), Some("high"));
                assert_eq!(preferred_mode.as_deref(), Some("plan"));
            }
            _ => panic!("expected WorkerCmd::Reset"),
        }

        // Late events arriving before the fresh Ready are ignored.
        s.apply(UiMsg::Event(Event::AgentText("stale chunk".into())));
        s.apply(UiMsg::Event(Event::UsageUpdated(UsageUpdate {
            used: 99_000,
            size: 200_000,
            cost: None,
        })));
        assert!(s.entries.is_empty());
        assert!(!s.usage.has_data());

        // Fresh Ready completes the reset and re-enables events.
        let client = AcpClient::spawn("sh", &["-c", "sleep 5"], std::path::Path::new(".")).unwrap();
        s.apply(UiMsg::Ready(Box::new(ReadyInfo {
            acp_session_id: "new-sid".into(),
            resume_outcome: ResumeOutcome::Fresh,
            cancel: client.cancel_handle("new-sid"),
            steer: client.steer_handle("new-sid"),
            supports_steering: false,
            embedded_context: false,
            supports_image: false,
            models: ModelState::default(),
            effort: EffortState::default(),
            modes: SessionModeState::default(),
            extra_config: Vec::new(),
            commands: Vec::new(),
            usage: None,
        })));
        drop(client);
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.acp_session_id.as_deref(), Some("new-sid"));
        assert!(s.entries.is_empty());

        // Failed session clears cleanly back to Dormant while preserving preferences.
        s.status = Status::Failed;
        s.entries.push(Entry::Notice("error: boom".into()));
        s.preferred_model = Some("opus".into());
        assert!(!s.has_conversation());
        assert!(s.reset());
        assert_eq!(s.status, Status::Dormant);
        assert!(s.entries.is_empty());
        assert_eq!(
            s.record(std::path::Path::new(".")).model.as_deref(),
            Some("opus")
        );

        let _ = stop_tx.send(());
    }

    #[test]
    fn subagent_lifecycle_nesting_resume_and_persistence() {
        let (mut s, _) = session();
        s.apply(UiMsg::Event(Event::SubagentUpdated(SubagentUpdate {
            session_id: "sub-1".into(),
            parent_session_id: None,
            title: Some("Explore".into()),
            description: Some("Scan ACP handlers".into()),
            can_cancel: Some(false),
            state: Some(SubagentState::Running),
        })));
        assert_eq!(s.active_subagent_count(), 1);
        assert_eq!(s.subagent_label("sub-1").as_deref(), Some("Explore"));

        s.apply(UiMsg::Event(Event::SubagentActivity {
            session_id: "sub-1".into(),
            event: Box::new(Event::SessionMessage {
                message_id: "m1".into(),
                text: "Check subagent_update".into(),
                chunk: false,
            }),
        }));
        s.apply(UiMsg::Event(Event::SubagentActivity {
            session_id: "sub-1".into(),
            event: Box::new(Event::ToolCall {
                id: "t1".into(),
                title: "Read acp.rs".into(),
                kind: "read".into(),
                status: "in_progress".into(),
                content: vec![],
            }),
        }));
        s.apply(UiMsg::Event(Event::SubagentActivity {
            session_id: "sub-1".into(),
            event: Box::new(Event::ToolUpdate {
                id: "t1".into(),
                title: None,
                status: Some("completed".into()),
                content: vec![ToolContent::Text("ok".into())],
            }),
        }));
        s.apply(UiMsg::Event(Event::SubagentActivity {
            session_id: "sub-1".into(),
            event: Box::new(Event::AgentText("Found it.".into())),
        }));

        // Nested grandchild subagent attaches inside sub-1.
        s.apply(UiMsg::Event(Event::SubagentUpdated(SubagentUpdate {
            session_id: "grand-1".into(),
            parent_session_id: Some("sub-1".into()),
            title: Some("Helper".into()),
            description: None,
            can_cancel: None,
            state: Some(SubagentState::RequiresAction),
        })));
        assert_eq!(s.active_subagent_count(), 2);
        assert_eq!(s.subagent_label("grand-1").as_deref(), Some("Helper"));

        // Finish both and confirm idle usage persists across follow-up error-only idle patch.
        s.apply(UiMsg::Event(Event::SubagentUpdated(SubagentUpdate {
            session_id: "grand-1".into(),
            parent_session_id: Some("sub-1".into()),
            title: None,
            description: None,
            can_cancel: None,
            state: Some(SubagentState::Idle {
                stop_reason: Some("end_turn".into()),
                error: None,
                usage: None,
            }),
        })));
        s.apply(UiMsg::Event(Event::SubagentUpdated(SubagentUpdate {
            session_id: "sub-1".into(),
            parent_session_id: None,
            title: None,
            description: None,
            can_cancel: None,
            state: Some(SubagentState::Idle {
                stop_reason: Some("error".into()),
                error: None,
                usage: Some(TokenUsage {
                    total_tokens: 1500,
                    input_tokens: 1000,
                    output_tokens: 500,
                    ..Default::default()
                }),
            }),
        })));
        s.apply(UiMsg::Event(Event::SubagentUpdated(SubagentUpdate {
            session_id: "sub-1".into(),
            parent_session_id: None,
            title: None,
            description: None,
            can_cancel: None,
            state: Some(SubagentState::Idle {
                stop_reason: Some("error".into()),
                error: Some("rate limited".into()),
                usage: None,
            }),
        })));
        assert_eq!(s.active_subagent_count(), 0);

        // Verify JSON persistence round-trip through store::Record.
        let rec = s.record(std::path::Path::new("."));
        let raw = serde_json::to_string(&rec).unwrap();
        let back: Record = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.entries.len(), 1);
        match &back.entries[0] {
            Entry::Subagent {
                session_id,
                title,
                state,
                entries,
                ..
            } => {
                assert_eq!(session_id, "sub-1");
                assert_eq!(title, "Explore");
                assert!(state.is_failed());
                assert_eq!(state.error_message(), Some("rate limited"));
                assert_eq!(state.usage().map(|u| u.total_tokens), Some(1500));
                assert_eq!(entries.len(), 4);
                assert!(matches!(&entries[0], Entry::User(p) if p == "Check subagent_update"));
                assert!(matches!(
                    &entries[1],
                    Entry::Tool { status, .. } if status == "completed"
                ));
                assert!(matches!(&entries[2], Entry::Agent(t) if t == "Found it."));
                assert!(matches!(
                    &entries[3],
                    Entry::Subagent { session_id, .. } if session_id == "grand-1"
                ));
            }
            other => panic!("expected Entry::Subagent, got {other:?}"),
        }
    }
}
