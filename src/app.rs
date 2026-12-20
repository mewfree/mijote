//! TUI application state and key handling. No rendering here.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use crate::agent::acp::{ElicitationRequest, ElicitationResponse, Event, FieldKind, QuestionField};
use crate::agent::install::AgentStatus;
use crate::agent::quota::{self, QuotaFetcher, QuotaReport};
use crate::agent::{self, AgentSpec};
use crate::clipboard::ClipboardImage;
use crate::editor::Editor;
use crate::files::{self, FileMatch, ImageAttachment};
use crate::git_status::{BranchStatus, BranchTarget, PrInfo, StatusPoller, GH_POLL_INTERVAL};
use crate::selection::Selection;
use crate::session::{Entry, Msg, QueuedPrompt, Session, Status, SubmitOutcome, UiMsg};
use crate::store::{Store, UiPrefs};
use crate::ui::{self, Region};
use crate::worktree::Worktree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    /// Navigating the collapsible left session sidebar.
    Sidebar,
    Picker,
    /// Choosing a model for the current session.
    Model,
    /// Choosing a reasoning/effort level for the current session's model.
    Effort,
    /// Choosing an ACP execution/permission mode for the current session.
    SessionModes,
    /// Floating session list.
    Switcher,
    /// Key-binding help overlay.
    Help,
    /// Renaming a session's label.
    Rename,
    /// Assigning or changing a session's task group.
    Task,
    /// Browsing, searching, and reopening saved sessions across directories.
    History,
    /// Searching the current session's transcript.
    Search,
    /// Context window & token usage breakdown modal for the current session.
    Usage,
}

/// One selectable entry in the left session sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarItem {
    /// Open session (`index` into `App::sessions`).
    Active(usize),
    /// Archived / closed saved session (`index` into `App::sidebar_recent`).
    Recent(usize),
}

/// Action triggered by clicking a region inside the left sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarHitAction {
    ToggleScope,
    Active(usize),
    Recent(String),
}

/// Click target recorded by `ui::render` for the left sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarHit {
    pub x_start: u16,
    pub x_end: u16,
    pub y_start: u16,
    pub y_end: u16,
    pub action: SidebarHitAction,
}

/// One saved session record displayed in `Mode::History`.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub key: String,
    pub record: crate::store::Record,
    /// True when this record is already open in `App::sessions`.
    pub is_open: bool,
    /// Short one-line preview extracted from the transcript.
    pub preview: String,
}

/// How long a fetched account quota snapshot stays fresh before `/usage`
/// automatically refreshes it in the background.
const QUOTA_CACHE_TTL: Duration = Duration::from_secs(30);

/// Per-agent account quota cache state (populated asynchronously by
/// `QuotaFetcher` when opening `/usage` or pressing `leader + u`).
#[derive(Debug, Clone, Default)]
pub struct QuotaCacheEntry {
    pub report: Option<QuotaReport>,
    pub fetched_at: Option<Instant>,
    pub loading_since: Option<Instant>,
    pub error: Option<String>,
}

/// A destructive action waiting for the user to confirm it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    CloseSession,
    Quit,
}

/// One visible form item in a question modal or CLI prompt, optionally folding
/// an accompanying optional `<key>_custom` free-text field in as an inline
/// "Other" option on its parent select field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionItem {
    /// Index of the primary field in `ElicitationRequest::fields`.
    pub field_idx: usize,
    /// Optional index of the paired `<key>_custom` text field in `ElicitationRequest::fields`.
    pub custom_idx: Option<usize>,
}

/// Fold optional `<key>_custom` free-text companion fields into their parent
/// `SingleSelect` / `MultiSelect` field so callers can present them as an
/// inline "Other" option while still replying with the original ACP wire keys.
pub fn pair_question_fields(fields: &[QuestionField]) -> Vec<QuestionItem> {
    let mut paired_custom = vec![false; fields.len()];
    let mut custom_for: Vec<Option<usize>> = vec![None; fields.len()];

    for (i, field) in fields.iter().enumerate() {
        if !matches!(
            field.kind,
            FieldKind::SingleSelect { .. } | FieldKind::MultiSelect { .. }
        ) {
            continue;
        }
        let custom_key = format!("{}_custom", field.key);
        if let Some(ci) = fields.iter().enumerate().position(|(j, cand)| {
            j != i
                && !paired_custom[j]
                && cand.key == custom_key
                && !cand.required
                && matches!(cand.kind, FieldKind::Text { .. })
        }) {
            paired_custom[ci] = true;
            custom_for[i] = Some(ci);
        }
    }

    fields
        .iter()
        .enumerate()
        .filter(|(i, _)| !paired_custom[*i])
        .map(|(i, _)| QuestionItem {
            field_idx: i,
            custom_idx: custom_for[i],
        })
        .collect()
}

/// In-progress value for one field of an active interactive question modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldDraft {
    Single {
        selected: Option<usize>,
        other_selected: bool,
        other_text: String,
    },
    Multi {
        checks: Vec<bool>,
        other_checked: bool,
        other_text: String,
    },
    Text(String),
    Bool(bool),
}

/// Interactive state for the active session's pending `elicitation/create` modal.
#[derive(Debug, Clone)]
pub struct QuestionDraft {
    pub session_id: usize,
    pub raw_field_count: usize,
    pub items: Vec<QuestionItem>,
    pub field_idx: usize,
    pub option_idx: usize,
    pub values: Vec<FieldDraft>,
    pub error: Option<String>,
}

impl QuestionDraft {
    pub fn from_request(session_id: usize, req: &ElicitationRequest) -> Self {
        let items = pair_question_fields(&req.fields);
        let values: Vec<FieldDraft> = items
            .iter()
            .map(|item| {
                let f = &req.fields[item.field_idx];
                let custom_default = item.custom_idx.and_then(|ci| match &req.fields[ci].kind {
                    FieldKind::Text { default } => default.clone(),
                    _ => None,
                });
                match &f.kind {
                    FieldKind::SingleSelect { options, default } => {
                        let selected = default
                            .as_deref()
                            .and_then(|d| options.iter().position(|o| o.value == d));
                        let other_text = custom_default.unwrap_or_default();
                        let other_selected = selected.is_none()
                            && item.custom_idx.is_some()
                            && !other_text.trim().is_empty();
                        FieldDraft::Single {
                            selected,
                            other_selected,
                            other_text,
                        }
                    }
                    FieldKind::MultiSelect { options, default } => {
                        let checks = options
                            .iter()
                            .map(|o| default.iter().any(|d| d == &o.value))
                            .collect();
                        let other_text = custom_default.unwrap_or_default();
                        let other_checked =
                            item.custom_idx.is_some() && !other_text.trim().is_empty();
                        FieldDraft::Multi {
                            checks,
                            other_checked,
                            other_text,
                        }
                    }
                    FieldKind::Text { default } | FieldKind::Number { default, .. } => {
                        FieldDraft::Text(default.clone().unwrap_or_default())
                    }
                    FieldKind::Bool { default } => FieldDraft::Bool(default.unwrap_or(false)),
                }
            })
            .collect();
        let mut draft = Self {
            session_id,
            raw_field_count: req.fields.len(),
            items,
            field_idx: 0,
            option_idx: 0,
            values,
            error: None,
        };
        draft.option_idx = draft.default_option_idx(0, req);
        draft
    }

    pub fn matches_request(&self, session_id: usize, req: &ElicitationRequest) -> bool {
        self.session_id == session_id
            && self.raw_field_count == req.fields.len()
            && self.values.len() == self.items.len()
            && self.items.iter().all(|item| {
                item.field_idx < req.fields.len()
                    && item.custom_idx.is_none_or(|ci| ci < req.fields.len())
            })
    }

    /// Initial option cursor when focusing item `idx`.
    fn default_option_idx(&self, idx: usize, req: &ElicitationRequest) -> usize {
        let Some(item) = self.items.get(idx) else {
            return 0;
        };
        match (self.values.get(idx), &req.fields[item.field_idx].kind) {
            (
                Some(FieldDraft::Single {
                    selected: Some(i), ..
                }),
                _,
            ) => *i,
            (
                Some(FieldDraft::Single {
                    other_selected: true,
                    ..
                }),
                FieldKind::SingleSelect { options, .. },
            ) if item.custom_idx.is_some() => options.len(),
            _ => 0,
        }
    }

    /// True when the current focus sits on an inline "Other" option.
    pub fn focused_on_other(&self, req: &ElicitationRequest) -> bool {
        let Some(item) = self.items.get(self.field_idx) else {
            return false;
        };
        if item.custom_idx.is_none() {
            return false;
        }
        match &req.fields[item.field_idx].kind {
            FieldKind::SingleSelect { options, .. } | FieldKind::MultiSelect { options, .. } => {
                self.option_idx == options.len()
            }
            _ => false,
        }
    }
}

/// Active `@` file-mention autocomplete state while typing in Insert mode.
#[derive(Debug, Clone)]
pub struct MentionPopup {
    /// Char index of the triggering `@` in `App::input`.
    pub at_start: usize,
    pub query: String,
    pub matches: Vec<FileMatch>,
    pub cursor: usize,
    pub total_files: usize,
}

/// One slash command shown in the `/` autocomplete popup (local built-in or
/// advertised by the agent via ACP `available_commands_update`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandEntry {
    pub name: String,
    pub description: String,
    pub input_hint: Option<String>,
    pub local: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashMatch {
    pub command: SlashCommandEntry,
    /// Character indices in `command.name` that matched the query (for highlighting).
    pub positions: Vec<usize>,
    pub score: i64,
}

/// Active `/` slash-command autocomplete state while typing in Insert mode.
#[derive(Debug, Clone)]
pub struct SlashPopup {
    /// Char index of the triggering `/` in `App::input`.
    pub slash_start: usize,
    pub query: String,
    pub matches: Vec<SlashMatch>,
    pub cursor: usize,
    pub total_commands: usize,
}

/// If the cursor sits inside a leading `/command` token on the first line,
/// returns `(slash_char_index, query)`.
pub fn active_slash_command(chars: &[char], cursor: usize) -> Option<(usize, String)> {
    let cursor = cursor.min(chars.len());
    let mut slash_start = 0;
    while slash_start < cursor && chars[slash_start] == ' ' {
        slash_start += 1;
    }
    if slash_start >= cursor || chars[slash_start] != '/' {
        return None;
    }
    if chars[slash_start + 1..cursor]
        .iter()
        .any(|c| c.is_whitespace())
    {
        return None;
    }
    let query: String = chars[slash_start + 1..cursor].iter().collect();
    Some((slash_start, query))
}

/// Build the combined slash-command list for `session`: local built-ins
/// (`/model`, `/effort`, `/mode`, `/task`, `/history`, `/sidebar`, `/clear`)
/// alongside agent-advertised commands (deduplicated case-insensitively with
/// local commands taking precedence).
pub fn session_slash_commands(session: &Session) -> Vec<SlashCommandEntry> {
    let mut out = vec![
        SlashCommandEntry {
            name: "model".to_string(),
            description: "Switch session model".to_string(),
            input_hint: Some("[model]".to_string()),
            local: true,
        },
        SlashCommandEntry {
            name: "effort".to_string(),
            description: "Switch reasoning effort level".to_string(),
            input_hint: Some("[level]".to_string()),
            local: true,
        },
        SlashCommandEntry {
            name: "mode".to_string(),
            description: "Switch session mode".to_string(),
            input_hint: Some("[mode]".to_string()),
            local: true,
        },
        SlashCommandEntry {
            name: "task".to_string(),
            description: "Assign or clear session task group".to_string(),
            input_hint: Some("[name]".to_string()),
            local: true,
        },
        SlashCommandEntry {
            name: "history".to_string(),
            description: "Browse and reopen saved sessions".to_string(),
            input_hint: None,
            local: true,
        },
        SlashCommandEntry {
            name: "sidebar".to_string(),
            description: "Toggle or configure session sidebar".to_string(),
            input_hint: Some("[show|hide|repo|all]".to_string()),
            local: true,
        },
        SlashCommandEntry {
            name: "usage".to_string(),
            description: "Show context usage and account quota".to_string(),
            input_hint: None,
            local: true,
        },
        SlashCommandEntry {
            name: "clear".to_string(),
            description: "Clear transcript and start a fresh conversation".to_string(),
            input_hint: None,
            local: true,
        },
    ];
    for cmd in &session.commands {
        if out
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&cmd.name))
        {
            continue;
        }
        out.push(SlashCommandEntry {
            name: cmd.name.clone(),
            description: cmd.description.clone(),
            input_hint: cmd.input_hint.clone(),
            local: false,
        });
    }
    out
}

/// Rank and filter slash commands against `query`.
pub fn filter_slash_commands(commands: &[SlashCommandEntry], query: &str) -> Vec<SlashMatch> {
    let query = query.trim();
    if query.is_empty() {
        return commands
            .iter()
            .cloned()
            .map(|command| SlashMatch {
                command,
                positions: Vec::new(),
                score: 0,
            })
            .collect();
    }
    let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let needle_str: String = needle.iter().collect();
    let mut scored: Vec<SlashMatch> = commands
        .iter()
        .filter_map(|cmd| score_slash_command(cmd, &needle, &needle_str))
        .collect();
    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.command.local.cmp(&a.command.local))
            .then_with(|| a.command.name.cmp(&b.command.name))
    });
    scored
}

fn score_slash_command(
    cmd: &SlashCommandEntry,
    needle: &[char],
    needle_str: &str,
) -> Option<SlashMatch> {
    let chars: Vec<char> = cmd.name.chars().collect();
    let lowered: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();

    if let Some(positions) = find_char_subsequence(&lowered, needle) {
        let mut score: i64 = 1_000;
        if lowered == needle {
            score += 200;
        } else if lowered.starts_with(needle) {
            score += 100;
        }
        let mut prev: Option<usize> = None;
        for &idx in &positions {
            score += 10;
            if idx == 0 {
                score += 25;
            } else if matches!(chars[idx - 1], '-' | '_' | ':' | '.' | '/') {
                score += 15;
            }
            if let Some(p) = prev {
                if idx == p + 1 {
                    score += 12;
                } else {
                    score -= (idx - p - 1).min(10) as i64;
                }
            }
            prev = Some(idx);
        }
        score -= (chars.len() as i64).min(100) / 4;
        return Some(SlashMatch {
            command: cmd.clone(),
            positions,
            score,
        });
    }

    if needle.len() >= 2 {
        let desc_lower = cmd.description.to_lowercase();
        if let Some(byte_pos) = desc_lower.find(needle_str) {
            let char_pos = desc_lower[..byte_pos].chars().count();
            return Some(SlashMatch {
                command: cmd.clone(),
                positions: Vec::new(),
                score: 100 - (char_pos as i64).min(80),
            });
        }
    }

    None
}

fn find_char_subsequence(haystack: &[char], needle: &[char]) -> Option<Vec<usize>> {
    let mut positions = Vec::with_capacity(needle.len());
    let mut ni = 0;
    for (hi, &ch) in haystack.iter().enumerate() {
        if ch == needle[ni] {
            positions.push(hi);
            ni += 1;
            if ni == needle.len() {
                return Some(positions);
            }
        }
    }
    None
}

/// A paste with more lines or characters than this is collapsed to a placeholder.
const PASTE_COLLAPSE_LINES: usize = 3;
const PASTE_COLLAPSE_CHARS: usize = 500;

/// How long a transient status-bar notice stays visible before expiring.
const NOTICE_TTL: Duration = Duration::from_secs(4);

/// Idle time after pressing the leader key before the floating which-key
/// popup appears, so fluent typists never see it flash.
const LEADER_HINT_DELAY: Duration = Duration::from_millis(350);

struct Notice {
    text: String,
    expires_at: Instant,
}

struct HistoryDraft {
    text: String,
    cursor: usize,
    pastes: Vec<(String, String)>,
    images: Vec<(String, ImageAttachment)>,
}

struct HistoryNav {
    /// Index into `App::history` currently loaded in `App::input`.
    index: usize,
    /// Prompt state saved before entering history navigation.
    draft: HistoryDraft,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelVariant {
    pub id: String,
    pub name: String,
    pub short_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRow {
    pub label: String,
    pub is_orchestrator: bool,
    pub variants: Vec<ModelVariant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelField {
    List,
    Variant,
    Effort,
    ExtraConfig(String),
}

/// Extract `<variant>` from names like `"Orchestrator (Neon)"`.
fn parse_orchestrator_variant(name: &str) -> Option<&str> {
    let trimmed = name.trim();
    let rest = trimmed
        .get(..12)
        .filter(|p| p.eq_ignore_ascii_case("orchestrator"))
        .and_then(|_| trimmed.get(12..))?
        .trim();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?.trim();
    (!inner.is_empty()).then_some(inner)
}

fn is_orchestrator_model_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed
        .get(..12)
        .is_some_and(|p| p.eq_ignore_ascii_case("orchestrator"))
        && trimmed
            .as_bytes()
            .get(12)
            .is_none_or(|b| matches!(b, b' ' | b'(' | b'-' | b'_'))
}

fn is_orchestrator_extra_option(opt: &crate::agent::acp::ExtraConfigOption) -> bool {
    let hay = format!(
        "{} {} {}",
        opt.id,
        opt.name,
        opt.category.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    hay.contains("planner") || hay.contains("executor") || hay.contains("orchestrator")
}

pub fn is_effort_extra_option(opt: &crate::agent::acp::ExtraConfigOption) -> bool {
    let hay = format!(
        "{} {} {}",
        opt.id,
        opt.name,
        opt.category.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    hay.contains("effort") || hay.contains("thought_level")
}

pub struct App {
    pub sessions: Vec<Session>,
    pub selected: usize,
    pub mode: Mode,
    pub input: Editor,
    /// Previously submitted prompts, oldest first (persisted in `store`).
    history: Vec<String>,
    /// Active prompt-history browsing state (`Up`/`Down` or Normal-mode `k`/`j`).
    history_nav: Option<HistoryNav>,
    /// Active `@` file-mention completion popup in Insert mode.
    pub mention: Option<MentionPopup>,
    /// Cached file list for the currently open `@` completion session.
    mention_files: Option<(PathBuf, Vec<String>)>,
    /// Active `/` slash-command completion popup in Insert mode.
    pub slash: Option<SlashPopup>,
    /// Large pastes shown in `input` as a placeholder: (placeholder, text).
    /// Expanded on submit.
    pastes: Vec<(String, String)>,
    /// Pasted/dropped images shown in `input` as `[Image #N]` placeholders.
    /// Sent as ACP `image` blocks on submit while their placeholder remains.
    images: Vec<(String, ImageAttachment)>,
    /// The leader key was pressed; the next key is an app-level command.
    pub leader: bool,
    /// Whether the delayed floating which-key popup is currently visible.
    pub leader_hint: bool,
    /// When to reveal the floating which-key popup after entering leader mode.
    leader_due: Option<Instant>,
    /// Agents offered by the new-session picker.
    pub picker: Vec<&'static AgentSpec>,
    /// Cached local install/login status for each entry in `picker`.
    pub picker_status: Vec<AgentStatus>,
    pub picker_cursor: usize,
    /// Whether the picked session gets its own worktree (`n`) or runs
    /// directly in the current directory/branch (`N`).
    pub picker_isolated: bool,
    pub model_cursor: usize,
    pub model_search: String,
    pub model_search_active: bool,
    pub model_focus: ModelField,
    pub model_variant_cursor: usize,
    pub model_effort_cursor: Option<usize>,
    pub model_extra_cursors: HashMap<String, usize>,
    pub effort_cursor: usize,
    pub session_mode_cursor: usize,
    pub switcher_cursor: usize,
    /// Optional default ACP session mode (from `--mode`) applied to newly
    /// opened sessions when supported by the agent.
    pub default_mode: Option<String>,
    /// Buffer edited while in `Mode::Rename`.
    pub rename_buf: String,
    /// Index in `sessions` being renamed in `Mode::Rename`.
    pub rename_target: usize,
    /// Mode to return to once `Mode::Rename` closes.
    rename_return: Mode,
    /// Buffer edited while in `Mode::Task`.
    pub task_buf: String,
    /// Index in `sessions` being assigned a task in `Mode::Task`.
    pub task_target: usize,
    /// Mode to return to once `Mode::Task` closes.
    task_return: Mode,
    /// All saved records loaded for `Mode::History` (newest first).
    pub history_items: Vec<HistoryEntry>,
    /// Indices into `history_items` matching the active filter and scope.
    pub history_filtered: Vec<usize>,
    /// Live search query inside `Mode::History`.
    pub history_query: String,
    /// Whether the search input inside `Mode::History` is focused (`/` enters, `Esc` exits).
    pub history_searching: bool,
    /// Cursor index into `history_filtered`.
    pub history_cursor: usize,
    /// When `false`, `Mode::History` filters to `self.cwd`; when `true`, shows all directories.
    pub history_all_dirs: bool,
    /// Whether the left session sidebar is shown (persisted in `UiPrefs`).
    pub sidebar_visible: bool,
    /// When `false`, sidebar filters to the current repo/dir; when `true`, shows all repos.
    pub sidebar_all_repos: bool,
    /// Highlighted row index into `sidebar_items()` while `Mode::Sidebar` is active.
    pub sidebar_cursor: usize,
    /// Vertical scroll offset (in rendered rows) inside the left sidebar.
    pub sidebar_scroll: Cell<u16>,
    /// Largest useful `sidebar_scroll`, reported by the last render.
    pub sidebar_max_scroll: Cell<u16>,
    /// Saved (non-open) session records shown in the sidebar's Recent section.
    pub sidebar_recent: Vec<HistoryEntry>,
    /// Live local git + GitHub PR status per session key.
    pub branch_statuses: HashMap<String, BranchStatus>,
    /// Clickable rows/buttons recorded during the last sidebar render.
    pub sidebar_hits: RefCell<Vec<SidebarHit>>,
    /// Memoized `store::project_root` per directory so repo-scoping never
    /// re-runs `git` during renders.
    repo_root_cache: RefCell<HashMap<PathBuf, PathBuf>>,
    /// Background git & `gh` PR poller (started only by the live TUI).
    status_poller: Option<StatusPoller>,
    /// Next scheduled automatic git/PR status refresh.
    next_status_poll: Option<Instant>,
    /// Vertical scroll offset inside `Mode::Usage`.
    pub usage_scroll: Cell<u16>,
    /// Largest useful `usage_scroll`, reported by the last render.
    pub usage_max_scroll: Cell<u16>,
    /// Visible line count inside `Mode::Usage`, used for page scrolling.
    pub usage_page: Cell<u16>,
    /// Cached per-agent account quota snapshots (`agent_id -> entry`).
    pub quotas: HashMap<String, QuotaCacheEntry>,
    /// Background CLI quota fetcher (started only by the live TUI).
    quota_fetcher: Option<QuotaFetcher>,
    /// Lines scrolled up from the bottom of the transcript (0 = follow).
    pub scroll: u16,
    /// Largest useful `scroll`, reported by the last render so scrolling
    /// stops at the top instead of piling up invisible overscroll.
    pub max_scroll: Cell<u16>,
    /// Last rendered transcript viewport height, used for half-page scrolling
    /// and centering search matches.
    pub transcript_height: Cell<u16>,
    /// Active transcript search query (case-insensitive substring).
    pub search_query: String,
    /// Line indices in `transcript_text` matching `search_query`.
    pub search_matches: Vec<usize>,
    /// Index into `search_matches` of the currently focused match.
    pub search_current: Option<usize>,
    /// Mouse selection over the transcript, in content coordinates.
    pub selection: Option<Selection>,
    /// Plain text of the transcript lines from the last render, for copying.
    pub transcript_text: RefCell<Vec<String>>,
    /// Clickable markdown links currently visible on screen (for OSC 8).
    pub visible_links: RefCell<Vec<ui::ScreenLink>>,
    /// Inline image thumbnail slots currently visible in the prompt box.
    pub visible_thumbs: RefCell<Vec<ui::ScreenThumb>>,
    /// Whether the active terminal supports Kitty graphics thumbnail previews.
    pub image_previews: bool,
    /// Visual column width for each inline thumbnail slot.
    pub thumb_cols: u16,
    /// Rendered transcript line index -> trace block start entry index, for
    /// clicking `▸`/`▾` summary rows to expand or collapse individual blocks.
    pub trace_toggles: RefCell<Vec<(usize, usize)>>,
    /// Cursor position requested during the last render, if visible.
    pub cursor_pos: Cell<Option<(u16, u16)>>,
    /// Text to put on the clipboard; the event loop owns the terminal I/O.
    pub pending_copy: Option<String>,
    /// Set when the user requests pasting an image from the system clipboard;
    /// the event loop reads the clipboard and passes it to `handle_clipboard_image`.
    pub pending_image_paste: bool,
    /// Set when a background session needs attention; the event loop rings BEL.
    pub pending_bell: bool,
    pub should_quit: bool,
    /// Whether the terminal reports mouse events (`m` toggles; off lets the
    /// terminal select text natively).
    pub mouse: bool,
    /// Whether chain-of-thought and tool-call details are expanded globally
    /// (`Ctrl-o` or `leader + t`). Defaults to `false` (compact summary lines).
    pub show_trace: bool,
    /// Per-block overrides `(session_id, block_start_entry_idx)` inverting
    /// `show_trace`, toggled by clicking a block's `▸`/`▾` line.
    pub trace_overrides: HashSet<(usize, usize)>,
    /// Action awaiting y/n; owns the keyboard while set.
    pub confirm: Option<Confirm>,
    /// In-progress form state for the active session's pending question modal.
    pub question_draft: Option<QuestionDraft>,
    /// One-line notice shown in the status bar until its TTL expires or a newer
    /// notice replaces it.
    notice: Option<Notice>,
    cwd: PathBuf,
    /// Canonical project root used to scope persistent prompt history.
    project: PathBuf,
    worktrees_root: PathBuf,
    store: Store,
    ui_tx: Sender<Msg>,
    next_id: usize,
}

impl App {
    pub fn new(cwd: PathBuf, worktrees_root: PathBuf, store: Store, ui_tx: Sender<Msg>) -> Self {
        let project = crate::store::project_root(&cwd);
        let history = store.load_history(&project);
        let ui_prefs = store.load_ui_prefs();
        let mut repo_root_cache = HashMap::new();
        repo_root_cache.insert(cwd.clone(), project.clone());
        let mut app = Self {
            sessions: Vec::new(),
            selected: 0,
            mode: Mode::Normal,
            input: Editor::default(),
            history,
            history_nav: None,
            mention: None,
            mention_files: None,
            slash: None,
            pastes: Vec::new(),
            images: Vec::new(),
            leader: false,
            leader_hint: false,
            leader_due: None,
            picker: Vec::new(),
            picker_status: Vec::new(),
            picker_cursor: 0,
            picker_isolated: true,
            model_cursor: 0,
            model_search: String::new(),
            model_search_active: false,
            model_focus: ModelField::List,
            model_variant_cursor: 0,
            model_effort_cursor: None,
            model_extra_cursors: HashMap::new(),
            effort_cursor: 0,
            session_mode_cursor: 0,
            switcher_cursor: 0,
            default_mode: None,
            rename_buf: String::new(),
            rename_target: 0,
            rename_return: Mode::Normal,
            task_buf: String::new(),
            task_target: 0,
            task_return: Mode::Normal,
            history_items: Vec::new(),
            history_filtered: Vec::new(),
            history_query: String::new(),
            history_searching: false,
            history_cursor: 0,
            history_all_dirs: false,
            sidebar_visible: ui_prefs.sidebar_visible,
            sidebar_all_repos: ui_prefs.sidebar_all_repos,
            sidebar_cursor: 0,
            sidebar_scroll: Cell::new(0),
            sidebar_max_scroll: Cell::new(0),
            sidebar_recent: Vec::new(),
            branch_statuses: HashMap::new(),
            sidebar_hits: RefCell::new(Vec::new()),
            repo_root_cache: RefCell::new(repo_root_cache),
            status_poller: None,
            next_status_poll: None,
            usage_scroll: Cell::new(0),
            usage_max_scroll: Cell::new(0),
            usage_page: Cell::new(10),
            quotas: HashMap::new(),
            quota_fetcher: None,
            scroll: 0,
            max_scroll: Cell::new(u16::MAX),
            transcript_height: Cell::new(20),
            search_query: String::new(),
            search_matches: Vec::new(),
            search_current: None,
            selection: None,
            transcript_text: RefCell::new(Vec::new()),
            visible_links: RefCell::new(Vec::new()),
            visible_thumbs: RefCell::new(Vec::new()),
            image_previews: false,
            thumb_cols: ui::DEFAULT_THUMB_COLS,
            trace_toggles: RefCell::new(Vec::new()),
            cursor_pos: Cell::new(None),
            pending_copy: None,
            pending_image_paste: false,
            pending_bell: false,
            should_quit: false,
            mouse: true,
            show_trace: false,
            trace_overrides: HashSet::new(),
            confirm: None,
            question_draft: None,
            notice: None,
            cwd,
            project,
            worktrees_root,
            store,
            ui_tx,
            next_id: 0,
        };
        app.refresh_sidebar_recent();
        app
    }

    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// Whether the trace block starting at `block_start` in `session_id` is
    /// currently expanded.
    pub fn is_trace_expanded(&self, session_id: usize, block_start: usize) -> bool {
        self.show_trace ^ self.trace_overrides.contains(&(session_id, block_start))
    }

    /// Flip global expansion of chain-of-thought and tool-call details, clearing
    /// any per-block overrides so all blocks match the new global state.
    pub fn toggle_trace(&mut self) {
        self.show_trace = !self.show_trace;
        self.trace_overrides.clear();
        self.set_message(if self.show_trace {
            "showing full thoughts & tool details"
        } else {
            "compact view: thoughts & tools collapsed"
        });
    }

    /// Toggle expansion of one specific trace block in the current session.
    fn toggle_trace_block(&mut self, block_start: usize) {
        let Some(sid) = self.current().map(|s| s.id) else {
            return;
        };
        let key = (sid, block_start);
        if !self.trace_overrides.remove(&key) {
            self.trace_overrides.insert(key);
        }
    }

    /// Show a transient notice in the status bar for `NOTICE_TTL`.
    pub fn set_message(&mut self, msg: impl Into<String>) {
        self.notice = Some(Notice {
            text: msg.into(),
            expires_at: Instant::now() + NOTICE_TTL,
        });
    }

    /// Active status-bar notice, if one is set and has not expired yet.
    pub fn message(&self) -> Option<&str> {
        self.notice
            .as_ref()
            .filter(|n| Instant::now() < n.expires_at)
            .map(|n| n.text.as_str())
    }

    /// Periodic housekeeping called from the event loop (expires old notices,
    /// reveals the delayed leader which-key popup, and drains git/PR status updates).
    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.notice.as_ref().is_some_and(|n| now >= n.expires_at) {
            self.notice = None;
        }
        if self.leader && self.leader_due.is_some_and(|due| now >= due) {
            self.leader_due = None;
            self.leader_hint = true;
        }
        if let Some(snap) = self
            .status_poller
            .as_ref()
            .and_then(StatusPoller::try_recv_latest)
        {
            self.apply_branch_statuses(snap.statuses);
        }
        if self.status_poller.is_some() && self.next_status_poll.is_some_and(|due| now >= due) {
            self.request_status_poll(false);
        }
        if let Some(results) = self.quota_fetcher.as_ref().map(QuotaFetcher::try_recv_all) {
            for res in results {
                let entry = self.quotas.entry(res.agent_id).or_default();
                entry.loading_since = None;
                match res.outcome {
                    Ok(report) => {
                        entry.report = Some(report);
                        entry.fetched_at = Some(now);
                        entry.error = None;
                    }
                    Err(err) => {
                        entry.error = Some(err);
                    }
                }
            }
        }
    }

    fn enter_leader(&mut self) {
        self.leader = true;
        self.leader_hint = false;
        self.leader_due = Some(Instant::now() + LEADER_HINT_DELAY);
    }

    fn clear_leader(&mut self) {
        self.leader = false;
        self.leader_hint = false;
        self.leader_due = None;
    }

    pub fn current(&self) -> Option<&Session> {
        self.sessions.get(self.selected)
    }

    fn current_mut(&mut self) -> Option<&mut Session> {
        self.sessions.get_mut(self.selected)
    }

    pub fn handle_msg(&mut self, msg: Msg) {
        if let UiMsg::Closed(closed) = msg.body {
            if closed.worktree_removed {
                self.store.clear_worktree(&closed.key);
            }
            self.refresh_sidebar_recent();
            self.request_status_poll(false);
            self.set_message(closed.message);
            return;
        }
        let is_ready = matches!(msg.body, UiMsg::Ready(..));
        let is_commands = matches!(msg.body, UiMsg::Event(Event::AvailableCommands(_)));
        let is_turn_done = matches!(msg.body, UiMsg::TurnDone(_));
        let is_permission = matches!(msg.body, UiMsg::Permission(_));
        let is_question = matches!(msg.body, UiMsg::Question(_));
        let settled = is_turn_done || matches!(msg.body, UiMsg::Error(_));
        let Some(idx) = self.sessions.iter().position(|s| s.id == msg.session) else {
            return;
        };
        let background = idx != self.selected;
        let s = &mut self.sessions[idx];
        let prev_status = s.status;
        let agent = s.spec.id;
        s.apply(msg.body);
        let auto_dispatched = (is_ready || is_turn_done || prev_status == Status::Idle)
            && s.status == Status::Running;
        let finished_idle = is_turn_done && s.status == Status::Idle;
        if is_turn_done && s.worktree.is_some() {
            s.refresh_worktree_state();
        }
        if background && (finished_idle || is_permission || is_question) {
            if finished_idle {
                s.attention = true;
            }
            self.pending_bell = true;
        }
        if !background && (is_ready || is_commands) && self.slash.is_some() {
            self.update_completions();
        }
        if !background && is_question {
            self.sync_question_draft();
        } else if !background && settled {
            self.question_draft = None;
        }
        if settled || auto_dispatched || is_ready {
            self.persist(msg.session);
        }
        if is_turn_done {
            self.request_status_poll(false);
        }
        if auto_dispatched {
            let _ = self.store.save_last_agent(agent);
        }
    }

    /// Write one session's record. A failure is shown, never fatal.
    fn persist(&mut self, id: usize) {
        let Some(s) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        if !s.has_content() {
            return;
        }
        if let Err(e) = self.store.save(&s.key, &s.record(&self.cwd)) {
            self.set_message(format!("could not save session: {e}"));
        }
    }

    /// Reopen the most recently updated session saved for this directory lazily
    /// (`Status::Dormant`). Its worker only spawns when the user prompts or
    /// wakes it, resuming live ACP context via `session/resume` or
    /// `session/load` when available. Older sessions remain accessible in the
    /// history browser (`leader + h`).
    pub fn restore(&mut self) {
        let Some((key, rec, spec)) = self
            .store
            .load(&self.cwd)
            .into_iter()
            .find_map(|(key, rec)| agent::find(&rec.agent).map(|spec| (key, rec, spec)))
        else {
            return;
        };
        let was_closed = rec.closed;
        let mut missing_wt_note = None;
        let worktree = match rec.worktree.clone() {
            Some(w) if w.path.is_dir() => Some(w),
            Some(w) => {
                missing_wt_note = Some(format!(
                    "worktree {} is gone, running in the current directory",
                    w.path.display()
                ));
                None
            }
            None => None,
        };
        let id = self.next_id;
        self.next_id += 1;
        let mut s = Session::restored(
            id,
            key,
            spec,
            self.cwd.clone(),
            worktree,
            rec,
            self.ui_tx.clone(),
        );
        if let Some(note) = missing_wt_note {
            s.entries.push(Entry::Notice(note));
        }
        self.sessions.push(s);
        self.selected = self.sessions.len().saturating_sub(1);
        if was_closed {
            self.persist(id);
        }
        // If no persisted prompt history file exists yet, seed from the restored transcript.
        if self.history.is_empty() {
            for s in &self.sessions {
                for entry in &s.entries {
                    if let Entry::User(text) = entry {
                        let text = text.trim();
                        if !text.is_empty() && self.history.last().map(String::as_str) != Some(text)
                        {
                            self.history.push(text.to_string());
                        }
                    }
                }
            }
            if self.history.len() > crate::store::HISTORY_LIMIT {
                let excess = self.history.len() - crate::store::HISTORY_LIMIT;
                self.history.drain(..excess);
            }
        }
        self.refresh_sidebar_recent();
        self.request_status_poll(false);
    }

    pub fn open_session(&mut self, spec: &'static AgentSpec, isolated: bool) {
        let id = self.next_id;
        self.next_id += 1;
        let worktree = if isolated {
            match Worktree::create(&self.cwd, &self.worktrees_root, spec.id) {
                Ok(w) => Some(w),
                Err(e) => {
                    self.set_message(format!(
                        "no worktree ({e}); running in the current directory"
                    ));
                    None
                }
            }
        } else {
            None
        };
        self.sessions.push(Session::spawn(
            id,
            spec,
            self.cwd.clone(),
            worktree,
            None,
            None,
            self.default_mode.clone(),
            self.ui_tx.clone(),
        ));
        self.selected = self.sessions.len() - 1;
        self.scroll = 0;
        self.clear_search();
        self.clear_completions();
        self.mode = Mode::Insert;
        self.refresh_sidebar_recent();
        self.request_status_poll(false);
    }

    /// Agent to open on startup: the one used in the previous conversation
    /// (if still known), falling back to `agent::default_agent`.
    pub fn default_agent(&self) -> Option<&'static AgentSpec> {
        self.store
            .last_agent()
            .and_then(|id| agent::find(&id))
            .or_else(agent::default_agent)
    }

    /// Open a default session in the current directory (no worktree).
    pub fn open_default_session(&mut self) {
        if let Some(spec) = self.default_agent() {
            self.open_session(spec, false);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.selection = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.clear_leader();
            match self.current_mut() {
                Some(s)
                    if matches!(
                        s.status,
                        Status::Running | Status::AwaitingPermission | Status::AwaitingQuestion
                    ) =>
                {
                    s.cancel();
                    self.question_draft = None;
                }
                _ => self.request_quit(),
            }
            return;
        }
        let modal_open = self.confirm.is_some()
            || self
                .current()
                .is_some_and(|s| s.pending.is_some() || s.pending_question.is_some());
        if ctrl && key.code == KeyCode::Char('d') {
            let scroll_ctx = !modal_open
                && !self.sessions.is_empty()
                && (self.leader || self.mode == Mode::Normal);
            if !scroll_ctx {
                self.should_quit = true;
                return;
            }
        }
        // A pending permission or question request owns the keyboard.
        if self.current().is_some_and(|s| s.pending.is_some()) {
            self.handle_permission_key(key);
            return;
        }
        if self.current().is_some_and(|s| s.pending_question.is_some()) {
            self.handle_question_key(key);
            return;
        }
        if let Some(action) = self.confirm.take() {
            if matches!(key.code, KeyCode::Char('y') | KeyCode::Enter) {
                match action {
                    Confirm::CloseSession => self.close_selected(),
                    Confirm::Quit => self.should_quit = true,
                }
            }
            return;
        }
        if self.leader {
            self.clear_leader();
            self.handle_command(key);
            if self.mode != Mode::Insert {
                self.clear_completions();
            }
            return;
        }
        if matches!(self.mode, Mode::Normal | Mode::Insert | Mode::Sidebar)
            && !self.sessions.is_empty()
            && (ctrl && key.code == KeyCode::Char('a')
                || matches!(self.mode, Mode::Normal | Mode::Sidebar)
                    && key.code == KeyCode::Char(' '))
        {
            self.enter_leader();
            return;
        }
        if matches!(self.mode, Mode::Normal | Mode::Insert)
            && !self.sessions.is_empty()
            && ctrl
            && key.code == KeyCode::Char('o')
        {
            self.toggle_trace();
            return;
        }
        if matches!(self.mode, Mode::Normal | Mode::Insert)
            && !self.sessions.is_empty()
            && self.slash.is_none()
            && self.mention.is_none()
            && key.code == KeyCode::BackTab
        {
            self.cycle_session_mode();
            return;
        }
        match self.mode {
            Mode::Normal => self.handle_normal(key),
            Mode::Insert => self.handle_insert(key),
            Mode::Sidebar => self.handle_sidebar(key),
            Mode::Picker => self.handle_picker(key),
            Mode::Model => self.handle_model(key),
            Mode::Effort => self.handle_effort(key),
            Mode::SessionModes => self.handle_session_mode(key),
            Mode::Switcher => self.handle_switcher(key),
            Mode::Help => self.handle_help(key),
            Mode::Rename => self.handle_rename(key),
            Mode::Task => self.handle_task(key),
            Mode::History => self.handle_history(key),
            Mode::Search => self.handle_search(key),
            Mode::Usage => self.handle_usage(key),
        }
    }

    /// Insert bracketed-paste `text` into the prompt. Pastes longer than
    /// `PASTE_COLLAPSE_LINES` lines or `PASTE_COLLAPSE_CHARS` chars show as
    /// `[Pasted text #1 +12 lines]` and are expanded when the prompt is sent.
    pub fn handle_paste(&mut self, text: &str) {
        if let Some(req) = self.current().and_then(|s| s.pending_question.clone()) {
            self.sync_question_draft();
            if let Some(draft) = self.question_draft.as_mut() {
                let on_other = draft.focused_on_other(&req);
                let clean: String = text
                    .replace("\r\n", " ")
                    .replace(['\r', '\n', '\t'], " ")
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                match draft.values.get_mut(draft.field_idx) {
                    Some(FieldDraft::Text(buf)) => {
                        buf.push_str(&clean);
                        draft.error = None;
                    }
                    Some(FieldDraft::Single {
                        selected,
                        other_selected,
                        other_text,
                    }) if on_other => {
                        other_text.push_str(&clean);
                        if !clean.is_empty() {
                            *other_selected = true;
                            *selected = None;
                        }
                        draft.error = None;
                    }
                    Some(FieldDraft::Multi {
                        other_checked,
                        other_text,
                        ..
                    }) if on_other => {
                        other_text.push_str(&clean);
                        if !clean.is_empty() {
                            *other_checked = true;
                        }
                        draft.error = None;
                    }
                    _ => {}
                }
            }
            return;
        }
        if self.mode != Mode::Insert
            || self.sessions.is_empty()
            || self.confirm.is_some()
            || self.current().is_some_and(|s| s.pending.is_some())
        {
            return;
        }
        self.selection = None;
        if text.is_empty() {
            // Some terminals emit an empty bracketed paste when Cmd-v is pressed
            // while the system clipboard holds an image instead of text.
            self.pending_image_paste = true;
            return;
        }
        // Terminals send \r or \r\n for line breaks; tabs would break the
        // cursor column maths, and other control chars can corrupt the screen.
        let text: String = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ")
            .chars()
            .filter(|&c| c == '\n' || !c.is_control())
            .collect();
        let dir = self
            .current()
            .map(|s| s.dir(&self.cwd).to_path_buf())
            .unwrap_or_else(|| self.cwd.clone());
        if let Some(paths) = files::parse_pasted_image_paths(&text, &dir) {
            let mut loaded = Vec::new();
            let mut last_err = None;
            for path in paths {
                match files::load_image_file(&path) {
                    Ok(att) => loaded.push(att),
                    Err(e) => last_err = Some(e),
                }
            }
            if loaded.is_empty() {
                if let Some(err) = last_err {
                    self.set_message(err);
                }
            } else {
                self.attach_images(loaded);
            }
            return;
        }
        let lines = text.matches('\n').count() + 1;
        if lines <= PASTE_COLLAPSE_LINES && text.chars().count() <= PASTE_COLLAPSE_CHARS {
            self.input.insert_str(&text);
            self.update_completions();
            return;
        }
        let n = self.pastes.len() + 1;
        let placeholder = format!("[Pasted text #{n} +{lines} lines]");
        self.input.insert_str(&placeholder);
        self.pastes.push((placeholder, text));
        self.update_completions();
    }

    /// Ask the event loop to read an image from the system clipboard and insert
    /// it into the prompt box.
    pub fn request_clipboard_image(&mut self) {
        if self.sessions.is_empty()
            || self.confirm.is_some()
            || self
                .current()
                .is_some_and(|s| s.pending.is_some() || s.pending_question.is_some())
        {
            return;
        }
        if self.mode == Mode::Normal {
            self.input.checkpoint();
            self.mode = Mode::Insert;
        }
        if self.mode != Mode::Insert {
            return;
        }
        self.selection = None;
        self.pending_image_paste = true;
    }

    /// Handle the result of reading an image from the system clipboard.
    pub fn handle_clipboard_image(&mut self, result: Result<Option<ClipboardImage>, String>) {
        if self.mode != Mode::Insert
            || self.sessions.is_empty()
            || self.confirm.is_some()
            || self
                .current()
                .is_some_and(|s| s.pending.is_some() || s.pending_question.is_some())
        {
            return;
        }
        let item = match result {
            Ok(Some(item)) => item,
            Ok(None) => {
                self.set_message("no image on clipboard");
                return;
            }
            Err(e) => {
                self.set_message(format!("clipboard image error: {e}"));
                return;
            }
        };
        let loaded = match item {
            ClipboardImage::Bytes { data, mime_type } => {
                files::load_image_bytes(&data, Some(&mime_type), "clipboard".to_string(), None)
            }
            ClipboardImage::File(path) => files::load_image_file(&path),
        };
        match loaded {
            Ok(att) => self.attach_images(vec![att]),
            Err(e) => self.set_message(e),
        }
    }

    /// Insert `[Image #N]` placeholder(s) into the prompt and retain their
    /// encoded payloads until submitted.
    fn attach_images(&mut self, attachments: Vec<ImageAttachment>) {
        if attachments.is_empty() {
            return;
        }
        let ready_no_image = self
            .current()
            .is_some_and(|s| s.status != Status::Starting && !s.supports_image());
        let agent_name = self.current().map_or("agent", |s| s.spec.name);
        let kept: Vec<ImageAttachment> = if ready_no_image {
            attachments
                .into_iter()
                .filter(|att| att.uri.is_some())
                .collect()
        } else {
            attachments
        };
        if kept.is_empty() {
            self.set_message(format!("{agent_name} does not support image attachments"));
            return;
        }

        let start_id = self.images.len() + 1;
        let count = kept.len();
        let total_bytes: usize = kept.iter().map(|a| a.byte_len).sum();
        let first_desc = kept.first().map(|a| {
            if a.label == "clipboard" {
                format!(
                    "{}, {}",
                    a.format_label(),
                    files::format_byte_size(a.byte_len)
                )
            } else {
                format!("{}, {}", a.label, files::format_byte_size(a.byte_len))
            }
        });

        let mut placeholders = Vec::with_capacity(count);
        for att in kept {
            let n = self.images.len() + 1;
            let placeholder = format!("[Image #{n}]");
            placeholders.push(placeholder.clone());
            self.images.push((placeholder, att));
        }
        self.input.insert_str(&placeholders.join(" "));
        self.update_completions();

        let suffix = if ready_no_image { " as file link" } else { "" };
        if count == 1 {
            let desc = first_desc.unwrap_or_default();
            self.set_message(format!("attached Image #{start_id} ({desc}){suffix}"));
        } else {
            self.set_message(format!(
                "attached {count} images ({}){suffix}",
                files::format_byte_size(total_bytes)
            ));
        }
    }

    /// Number of attached images whose `[Image #N]` placeholder is still in the
    /// prompt editor.
    pub fn active_image_count(&self) -> usize {
        if self.images.is_empty() {
            return 0;
        }
        let text = self.input.text();
        self.images
            .iter()
            .filter(|(ph, _)| text.contains(ph.as_str()))
            .count()
    }

    /// Active `(placeholder, image_id)` pairs ordered by their first appearance
    /// in the prompt editor (without cloning encoded image payloads).
    pub fn active_image_entries(&self) -> Vec<(String, u32)> {
        if self.images.is_empty() {
            return Vec::new();
        }
        let text = self.input.text();
        let mut found: Vec<(usize, &str, u32)> = self
            .images
            .iter()
            .filter_map(|(ph, att)| text.find(ph.as_str()).map(|pos| (pos, ph.as_str(), att.id)))
            .collect();
        found.sort_by_key(|(pos, _, _)| *pos);
        found
            .into_iter()
            .map(|(_, ph, id)| (ph.to_string(), id))
            .collect()
    }

    /// Look up a retained prompt image attachment by its process-unique ID.
    pub fn image_by_id(&self, id: u32) -> Option<&ImageAttachment> {
        self.images
            .iter()
            .find_map(|(_, att)| (att.id == id).then_some(att))
    }

    /// Process-unique IDs of all image attachments currently retained by the prompt.
    pub fn retained_image_ids(&self) -> Vec<u32> {
        self.images.iter().map(|(_, att)| att.id).collect()
    }

    /// Return attached images whose placeholder still appears in `text`,
    /// ordered by their first appearance in `text`.
    fn active_images_for(&self, text: &str) -> Vec<(String, ImageAttachment)> {
        let mut found: Vec<(usize, &(String, ImageAttachment))> = self
            .images
            .iter()
            .filter_map(|entry| text.find(entry.0.as_str()).map(|pos| (pos, entry)))
            .collect();
        found.sort_by_key(|(pos, _)| *pos);
        found.into_iter().map(|(_, entry)| entry.clone()).collect()
    }

    /// `text` with paste placeholders replaced by what was pasted. A
    /// placeholder the user edited or deleted is left alone.
    fn expand_pastes(&self, text: &str) -> String {
        self.pastes
            .iter()
            .fold(text.to_string(), |t, (ph, full)| t.replacen(ph, full, 1))
    }

    /// React to a mouse event on a terminal of `area`. Modals (picker,
    /// permission, confirm, help) own the screen, so the mouse is ignored then.
    pub fn handle_mouse(&mut self, ev: MouseEvent, area: Rect) {
        if self.mode == Mode::Usage
            && self.confirm.is_none()
            && !self
                .current()
                .is_some_and(|s| s.pending.is_some() || s.pending_question.is_some())
        {
            match ev.kind {
                MouseEventKind::ScrollUp => self.usage_scroll_up(3),
                MouseEventKind::ScrollDown => self.usage_scroll_down(3),
                _ => {}
            }
            return;
        }
        if matches!(
            self.mode,
            Mode::Picker
                | Mode::Model
                | Mode::Effort
                | Mode::SessionModes
                | Mode::Switcher
                | Mode::Help
                | Mode::Rename
                | Mode::Task
                | Mode::History
                | Mode::Usage
        ) || self.confirm.is_some()
            || self
                .current()
                .is_some_and(|s| s.pending.is_some() || s.pending_question.is_some())
        {
            return;
        }
        let queue_rows = self.current().map_or(0, ui::queue_height);
        let thumb_rows = ui::thumb_height(self);
        let region = ui::locate(
            area,
            self.sidebar_visible,
            self.input.line_count(),
            queue_rows,
            thumb_rows,
            ev.column,
            ev.row,
        );
        match ev.kind {
            MouseEventKind::ScrollUp if region == Region::Sidebar => {
                self.sidebar_scroll
                    .set(self.sidebar_scroll.get().saturating_sub(3));
            }
            MouseEventKind::ScrollDown if region == Region::Sidebar => {
                let next = self
                    .sidebar_scroll
                    .get()
                    .saturating_add(3)
                    .min(self.sidebar_max_scroll.get());
                self.sidebar_scroll.set(next);
            }
            MouseEventKind::ScrollUp if region != Region::Other => self.scroll_up(3),
            MouseEventKind::ScrollDown if region != Region::Other => {
                self.scroll = self.scroll.saturating_sub(3)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.clear_leader();
                self.selection = None;
                match region {
                    Region::Sidebar => {
                        let hit = self.sidebar_hits.borrow().iter().find_map(|h| {
                            (ev.column >= h.x_start
                                && ev.column < h.x_end
                                && ev.row >= h.y_start
                                && ev.row < h.y_end)
                                .then(|| h.action.clone())
                        });
                        match hit {
                            Some(SidebarHitAction::ToggleScope) => self.toggle_sidebar_scope(),
                            Some(SidebarHitAction::Active(si)) => {
                                self.switch_to(si);
                            }
                            Some(SidebarHitAction::Recent(key)) => {
                                self.reopen_session_by_key(&key);
                            }
                            None => self.focus_sidebar(),
                        }
                    }
                    Region::Transcript => {
                        if self.mode == Mode::Sidebar {
                            self.mode = Mode::Normal;
                        }
                        self.selection = self.content_pos(area, ev).map(Selection::new)
                    }
                    Region::Input if !self.sessions.is_empty() => {
                        if self.mode != Mode::Insert {
                            self.input.checkpoint();
                        }
                        self.mode = Mode::Insert;
                    }
                    _ => {}
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selection.is_some() => {
                // Dragging past an edge scrolls, so a selection can grow
                // beyond one screen.
                let view = ui::transcript_area(
                    area,
                    self.sidebar_visible,
                    self.input.line_count(),
                    queue_rows,
                    thumb_rows,
                );
                if ev.row < view.y {
                    self.scroll_up(1);
                } else if ev.row >= view.bottom() {
                    self.scroll = self.scroll.saturating_sub(1);
                }
                if let (Some(pos), Some(sel)) = (self.content_pos(area, ev), &mut self.selection) {
                    sel.head = pos;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(sel) = self.selection {
                    if sel.is_empty() {
                        self.selection = None;
                        let clicked_line = sel.anchor.0;
                        let block_start = self
                            .trace_toggles
                            .borrow()
                            .iter()
                            .find_map(|&(line, start)| (line == clicked_line).then_some(start));
                        if let Some(start) = block_start {
                            self.toggle_trace_block(start);
                        }
                    } else {
                        let text = sel.extract(&self.transcript_text.borrow());
                        if !text.is_empty() {
                            self.pending_copy = Some(text);
                            self.set_message("copied selection");
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Transcript content position under the mouse, clamping to the
    /// transcript area so drags past its edges keep extending the selection.
    fn content_pos(&self, area: Rect, ev: MouseEvent) -> Option<(usize, u16)> {
        let queue_rows = self.current().map_or(0, ui::queue_height);
        let thumb_rows = ui::thumb_height(self);
        let view = ui::transcript_area(
            area,
            self.sidebar_visible,
            self.input.line_count(),
            queue_rows,
            thumb_rows,
        );
        if view.height == 0 || view.width == 0 {
            return None;
        }
        let row = ev.row.clamp(view.y, view.bottom() - 1) - view.y;
        let col = ev.column.clamp(view.x, view.right() - 1) - view.x;
        let max = self.max_scroll.get();
        let top = max.saturating_sub(self.scroll.min(max));
        Some((top as usize + row as usize, col))
    }

    fn handle_permission_key(&mut self, key: KeyEvent) {
        let Some(s) = self.current_mut() else { return };
        let Some(req) = &s.pending else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let choice = match key.code {
            KeyCode::Char('a') if !ctrl => {
                req.allow_index().map(|i| Some(req.options[i].id.clone()))
            }
            KeyCode::Char('r') if !ctrl => {
                Some(req.reject_index().map(|i| req.options[i].id.clone()))
            }
            KeyCode::Char(c) if !ctrl => c
                .to_digit(10)
                .and_then(|n| (n as usize).checked_sub(1))
                .and_then(|i| req.options.get(i))
                .map(|o| Some(o.id.clone())),
            KeyCode::Esc => Some(req.reject_index().map(|i| req.options[i].id.clone())),
            _ => None,
        };
        match choice {
            Some(Some(id)) => s.answer_permission(Some(id)),
            // No reject option offered: cancel the whole turn.
            Some(None) => s.cancel(),
            None => {}
        }
    }

    /// Ensure `question_draft` matches the currently selected session's pending question.
    pub fn sync_question_draft(&mut self) {
        let Some(s) = self.current() else {
            self.question_draft = None;
            return;
        };
        let Some(req) = &s.pending_question else {
            self.question_draft = None;
            return;
        };
        let matches = self
            .question_draft
            .as_ref()
            .is_some_and(|d| d.matches_request(s.id, req));
        if !matches {
            self.question_draft = Some(QuestionDraft::from_request(s.id, req));
        }
    }

    fn handle_question_key(&mut self, key: KeyEvent) {
        self.sync_question_draft();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(req) = self.current().and_then(|s| s.pending_question.clone()) else {
            return;
        };
        if key.code == KeyCode::Esc {
            if let Some(s) = self.current_mut() {
                s.answer_question(ElicitationResponse::Cancel);
            }
            self.question_draft = None;
            return;
        }
        if ctrl && key.code == KeyCode::Char('s') {
            self.submit_question(&req);
            return;
        }

        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };
        let n_items = draft.items.len();
        if n_items == 0 {
            match key.code {
                KeyCode::Enter => self.submit_question(&req),
                KeyCode::Char('d') if !ctrl => {
                    if let Some(s) = self.current_mut() {
                        s.answer_question(ElicitationResponse::Decline);
                    }
                    self.question_draft = None;
                }
                _ => {}
            }
            return;
        }

        let fi = draft.field_idx.min(n_items - 1);
        draft.field_idx = fi;
        let item = draft.items[fi].clone();
        let kind = &req.fields[item.field_idx].kind;
        let has_other = item.custom_idx.is_some();

        match key.code {
            KeyCode::Tab => {
                let next = (fi + 1) % n_items;
                draft.field_idx = next;
                draft.option_idx = draft.default_option_idx(next, &req);
                draft.error = None;
                return;
            }
            KeyCode::BackTab => {
                let prev = (fi + n_items - 1) % n_items;
                draft.field_idx = prev;
                draft.option_idx = draft.default_option_idx(prev, &req);
                draft.error = None;
                return;
            }
            _ => {}
        }

        match kind {
            FieldKind::SingleSelect { options, .. } => {
                let n_opts = options.len();
                let total_opts = n_opts + usize::from(has_other);
                let on_other = has_other && draft.option_idx == n_opts;
                if on_other {
                    match key.code {
                        KeyCode::Down if !ctrl && total_opts > 0 => {
                            draft.option_idx = (draft.option_idx + 1) % total_opts;
                        }
                        KeyCode::Up if !ctrl && total_opts > 0 => {
                            draft.option_idx = (draft.option_idx + total_opts - 1) % total_opts;
                        }
                        KeyCode::Backspace => {
                            if let Some(FieldDraft::Single {
                                other_selected,
                                other_text,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                other_text.pop();
                                if other_text.is_empty() {
                                    *other_selected = false;
                                }
                                draft.error = None;
                            }
                        }
                        KeyCode::Char('u') if ctrl => {
                            if let Some(FieldDraft::Single {
                                other_selected,
                                other_text,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                other_text.clear();
                                *other_selected = false;
                                draft.error = None;
                            }
                        }
                        KeyCode::Char(' ') if !ctrl => {
                            if let Some(FieldDraft::Single {
                                selected,
                                other_selected,
                                other_text,
                            }) = draft.values.get_mut(fi)
                            {
                                if !*other_selected {
                                    *other_selected = true;
                                    *selected = None;
                                } else if other_text.is_empty() {
                                    *other_selected = false;
                                } else {
                                    other_text.push(' ');
                                }
                                draft.error = None;
                            }
                        }
                        KeyCode::Char(c) if !ctrl => {
                            if let Some(FieldDraft::Single {
                                selected,
                                other_selected,
                                other_text,
                            }) = draft.values.get_mut(fi)
                            {
                                other_text.push(c);
                                *other_selected = true;
                                *selected = None;
                                draft.error = None;
                            }
                        }
                        KeyCode::Enter => {
                            if fi + 1 < n_items {
                                draft.field_idx = fi + 1;
                                draft.option_idx = draft.default_option_idx(fi + 1, &req);
                                draft.error = None;
                            } else {
                                self.submit_question(&req);
                            }
                        }
                        _ => {}
                    }
                    return;
                }

                match key.code {
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && total_opts > 0 => {
                        draft.option_idx = (draft.option_idx + 1) % total_opts;
                    }
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && total_opts > 0 => {
                        draft.option_idx = (draft.option_idx + total_opts - 1) % total_opts;
                    }
                    KeyCode::Char(' ') if !ctrl && !options.is_empty() => {
                        if let Some(FieldDraft::Single {
                            selected,
                            other_selected,
                            ..
                        }) = draft.values.get_mut(fi)
                        {
                            *selected = if *selected == Some(draft.option_idx) {
                                None
                            } else {
                                Some(draft.option_idx)
                            };
                            *other_selected = false;
                            draft.error = None;
                        }
                    }
                    KeyCode::Char('d') if !ctrl => {
                        if let Some(s) = self.current_mut() {
                            s.answer_question(ElicitationResponse::Decline);
                        }
                        self.question_draft = None;
                    }
                    KeyCode::Char(c) if !ctrl => {
                        if let Some(idx) = c
                            .to_digit(10)
                            .and_then(|n| (n as usize).checked_sub(1))
                            .filter(|&i| i < total_opts)
                        {
                            draft.option_idx = idx;
                            if let Some(FieldDraft::Single {
                                selected,
                                other_selected,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                if idx == n_opts {
                                    *selected = None;
                                    *other_selected = true;
                                } else {
                                    *selected = Some(idx);
                                    *other_selected = false;
                                }
                                draft.error = None;
                            }
                        }
                    }
                    KeyCode::Enter => {
                        if !options.is_empty() {
                            if let Some(FieldDraft::Single {
                                selected,
                                other_selected,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                if selected.is_none() && !*other_selected {
                                    *selected = Some(draft.option_idx.min(options.len() - 1));
                                }
                            }
                        }
                        if fi + 1 < n_items {
                            draft.field_idx = fi + 1;
                            draft.option_idx = draft.default_option_idx(fi + 1, &req);
                            draft.error = None;
                        } else {
                            self.submit_question(&req);
                        }
                    }
                    _ => {}
                }
            }
            FieldKind::MultiSelect { options, .. } => {
                let n_opts = options.len();
                let total_opts = n_opts + usize::from(has_other);
                let on_other = has_other && draft.option_idx == n_opts;
                if on_other {
                    match key.code {
                        KeyCode::Down if !ctrl && total_opts > 0 => {
                            draft.option_idx = (draft.option_idx + 1) % total_opts;
                        }
                        KeyCode::Up if !ctrl && total_opts > 0 => {
                            draft.option_idx = (draft.option_idx + total_opts - 1) % total_opts;
                        }
                        KeyCode::Backspace => {
                            if let Some(FieldDraft::Multi {
                                other_checked,
                                other_text,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                other_text.pop();
                                if other_text.is_empty() {
                                    *other_checked = false;
                                }
                                draft.error = None;
                            }
                        }
                        KeyCode::Char('u') if ctrl => {
                            if let Some(FieldDraft::Multi {
                                other_checked,
                                other_text,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                other_text.clear();
                                *other_checked = false;
                                draft.error = None;
                            }
                        }
                        KeyCode::Char(' ') if !ctrl => {
                            if let Some(FieldDraft::Multi {
                                other_checked,
                                other_text,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                if !*other_checked {
                                    *other_checked = true;
                                } else if other_text.is_empty() {
                                    *other_checked = false;
                                } else {
                                    other_text.push(' ');
                                }
                                draft.error = None;
                            }
                        }
                        KeyCode::Char(c) if !ctrl => {
                            if let Some(FieldDraft::Multi {
                                other_checked,
                                other_text,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                other_text.push(c);
                                *other_checked = true;
                                draft.error = None;
                            }
                        }
                        KeyCode::Enter => {
                            if fi + 1 < n_items {
                                draft.field_idx = fi + 1;
                                draft.option_idx = draft.default_option_idx(fi + 1, &req);
                                draft.error = None;
                            } else {
                                self.submit_question(&req);
                            }
                        }
                        _ => {}
                    }
                    return;
                }

                match key.code {
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && total_opts > 0 => {
                        draft.option_idx = (draft.option_idx + 1) % total_opts;
                    }
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && total_opts > 0 => {
                        draft.option_idx = (draft.option_idx + total_opts - 1) % total_opts;
                    }
                    KeyCode::Char(' ') if !ctrl && !options.is_empty() => {
                        if let Some(FieldDraft::Multi { checks, .. }) = draft.values.get_mut(fi) {
                            if let Some(slot) = checks.get_mut(draft.option_idx) {
                                *slot = !*slot;
                                draft.error = None;
                            }
                        }
                    }
                    KeyCode::Char('d') if !ctrl => {
                        if let Some(s) = self.current_mut() {
                            s.answer_question(ElicitationResponse::Decline);
                        }
                        self.question_draft = None;
                    }
                    KeyCode::Char(c) if !ctrl => {
                        if let Some(idx) = c
                            .to_digit(10)
                            .and_then(|n| (n as usize).checked_sub(1))
                            .filter(|&i| i < total_opts)
                        {
                            draft.option_idx = idx;
                            if let Some(FieldDraft::Multi {
                                checks,
                                other_checked,
                                ..
                            }) = draft.values.get_mut(fi)
                            {
                                if idx == n_opts {
                                    *other_checked = true;
                                    draft.error = None;
                                } else if let Some(slot) = checks.get_mut(idx) {
                                    *slot = !*slot;
                                    draft.error = None;
                                }
                            }
                        }
                    }
                    KeyCode::Enter => {
                        if fi + 1 < n_items {
                            draft.field_idx = fi + 1;
                            draft.option_idx = draft.default_option_idx(fi + 1, &req);
                            draft.error = None;
                        } else {
                            self.submit_question(&req);
                        }
                    }
                    _ => {}
                }
            }
            FieldKind::Bool { .. } => match key.code {
                KeyCode::Char(' ') if !ctrl => {
                    if let Some(FieldDraft::Bool(b)) = draft.values.get_mut(fi) {
                        *b = !*b;
                        draft.error = None;
                    }
                }
                KeyCode::Char('y') if !ctrl => {
                    if let Some(FieldDraft::Bool(b)) = draft.values.get_mut(fi) {
                        *b = true;
                        draft.error = None;
                    }
                }
                KeyCode::Char('n') if !ctrl => {
                    if let Some(FieldDraft::Bool(b)) = draft.values.get_mut(fi) {
                        *b = false;
                        draft.error = None;
                    }
                }
                KeyCode::Char('d') if !ctrl => {
                    if let Some(s) = self.current_mut() {
                        s.answer_question(ElicitationResponse::Decline);
                    }
                    self.question_draft = None;
                }
                KeyCode::Enter => {
                    if fi + 1 < n_items {
                        draft.field_idx = fi + 1;
                        draft.option_idx = draft.default_option_idx(fi + 1, &req);
                        draft.error = None;
                    } else {
                        self.submit_question(&req);
                    }
                }
                _ => {}
            },
            FieldKind::Text { .. } | FieldKind::Number { .. } => match key.code {
                KeyCode::Backspace => {
                    if let Some(FieldDraft::Text(buf)) = draft.values.get_mut(fi) {
                        buf.pop();
                        draft.error = None;
                    }
                }
                KeyCode::Char('u') if ctrl => {
                    if let Some(FieldDraft::Text(buf)) = draft.values.get_mut(fi) {
                        buf.clear();
                        draft.error = None;
                    }
                }
                KeyCode::Char(c) if !ctrl => {
                    if let Some(FieldDraft::Text(buf)) = draft.values.get_mut(fi) {
                        buf.push(c);
                        draft.error = None;
                    }
                }
                KeyCode::Enter => {
                    if fi + 1 < n_items {
                        draft.field_idx = fi + 1;
                        draft.option_idx = draft.default_option_idx(fi + 1, &req);
                        draft.error = None;
                    } else {
                        self.submit_question(&req);
                    }
                }
                _ => {}
            },
        }
    }

    fn submit_question(&mut self, req: &ElicitationRequest) {
        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };
        let mut content = serde_json::Map::new();
        for (i, item) in draft.items.iter().enumerate() {
            let field = &req.fields[item.field_idx];
            let label = field.title.as_deref().unwrap_or(&field.key);
            match (&field.kind, draft.values.get(i)) {
                (
                    FieldKind::SingleSelect { options, .. },
                    Some(FieldDraft::Single {
                        selected,
                        other_selected,
                        other_text,
                    }),
                ) => {
                    if *other_selected {
                        let trimmed = other_text.trim();
                        if let Some(ci) = item.custom_idx {
                            if !trimmed.is_empty() {
                                content.insert(
                                    req.fields[ci].key.clone(),
                                    serde_json::Value::String(trimmed.to_string()),
                                );
                            } else if field.required {
                                draft.field_idx = i;
                                draft.option_idx = options.len();
                                draft.error = Some(format!("{label} is required"));
                                return;
                            }
                        }
                    } else if let Some(opt) = selected.and_then(|idx| options.get(idx)) {
                        content.insert(
                            field.key.clone(),
                            serde_json::Value::String(opt.value.clone()),
                        );
                    } else if field.required {
                        draft.field_idx = i;
                        draft.error = Some(format!("{label} is required"));
                        return;
                    }
                }
                (
                    FieldKind::MultiSelect { options, .. },
                    Some(FieldDraft::Multi {
                        checks,
                        other_checked,
                        other_text,
                    }),
                ) => {
                    let chosen: Vec<serde_json::Value> = options
                        .iter()
                        .zip(checks.iter())
                        .filter(|(_, &on)| on)
                        .map(|(o, _)| serde_json::Value::String(o.value.clone()))
                        .collect();
                    let custom_trimmed = if *other_checked {
                        other_text.trim()
                    } else {
                        ""
                    };
                    if !chosen.is_empty() {
                        content.insert(field.key.clone(), serde_json::Value::Array(chosen));
                    }
                    if !custom_trimmed.is_empty() {
                        if let Some(ci) = item.custom_idx {
                            content.insert(
                                req.fields[ci].key.clone(),
                                serde_json::Value::String(custom_trimmed.to_string()),
                            );
                        }
                    }
                    if !content.contains_key(&field.key)
                        && custom_trimmed.is_empty()
                        && field.required
                    {
                        draft.field_idx = i;
                        draft.error = Some(format!("{label} requires at least one choice"));
                        return;
                    }
                }
                (FieldKind::Bool { .. }, Some(FieldDraft::Bool(val))) => {
                    content.insert(field.key.clone(), serde_json::Value::Bool(*val));
                }
                (FieldKind::Text { .. }, Some(FieldDraft::Text(buf))) => {
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        content.insert(
                            field.key.clone(),
                            serde_json::Value::String(trimmed.to_string()),
                        );
                    } else if field.required {
                        draft.field_idx = i;
                        draft.error = Some(format!("{label} is required"));
                        return;
                    }
                }
                (FieldKind::Number { integer, .. }, Some(FieldDraft::Text(buf))) => {
                    let trimmed = buf.trim();
                    if trimmed.is_empty() {
                        if field.required {
                            draft.field_idx = i;
                            draft.error = Some(format!("{label} is required"));
                            return;
                        }
                    } else if *integer {
                        match trimmed.parse::<i64>() {
                            Ok(n) => {
                                content.insert(field.key.clone(), serde_json::json!(n));
                            }
                            Err(_) => {
                                draft.field_idx = i;
                                draft.error = Some(format!("{label} must be an integer"));
                                return;
                            }
                        }
                    } else {
                        match trimmed.parse::<f64>() {
                            Ok(n) if n.is_finite() => {
                                content.insert(field.key.clone(), serde_json::json!(n));
                            }
                            _ => {
                                draft.field_idx = i;
                                draft.error = Some(format!("{label} must be a number"));
                                return;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(s) = self.current_mut() {
            s.answer_question(ElicitationResponse::Accept(content));
        }
        self.question_draft = None;
    }
}

impl App {
    /// Normal mode edits the prompt vim-style; app-level commands sit behind
    /// the leader key. With no session there is no prompt, so they are direct.
    fn handle_normal(&mut self, key: KeyEvent) {
        if self.sessions.is_empty() {
            self.handle_command(key);
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl {
            match key.code {
                KeyCode::Char('u') => {
                    self.scroll_up(self.half_page());
                    return;
                }
                KeyCode::Char('d') => {
                    self.scroll = self.scroll.saturating_sub(self.half_page());
                    return;
                }
                KeyCode::Char('r') => {
                    self.input.redo();
                    return;
                }
                _ => {}
            }
        }
        if !ctrl && self.input.pending().is_empty() {
            match key.code {
                KeyCode::Char('?') => {
                    self.mode = Mode::Help;
                    return;
                }
                KeyCode::Char('/') => {
                    self.open_search();
                    return;
                }
                KeyCode::Char('n') if !self.search_query.is_empty() => {
                    self.search_step(true);
                    return;
                }
                KeyCode::Char('N') if !self.search_query.is_empty() => {
                    self.search_step(false);
                    return;
                }
                KeyCode::Up | KeyCode::Char('k') if self.input.cursor_pos().0 == 0 => {
                    if self.input.is_empty()
                        && self.history_nav.is_none()
                        && self.pop_queued_to_input()
                    {
                        return;
                    }
                    self.history_prev();
                    return;
                }
                KeyCode::Down | KeyCode::Char('j')
                    if self.input.cursor_pos().0 + 1 >= self.input.line_count() =>
                {
                    self.history_next();
                    return;
                }
                _ => {}
            }
        }
        let motion = match key.code {
            KeyCode::Char(c) if !ctrl => Some(c),
            KeyCode::Left => Some('h'),
            KeyCode::Right => Some('l'),
            KeyCode::Up => Some('k'),
            KeyCode::Down => Some('j'),
            KeyCode::Home => Some('0'),
            KeyCode::End => Some('$'),
            _ => None,
        };
        if let Some(c) = motion {
            if self.input.normal(c) {
                self.mode = Mode::Insert;
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if !self.input.pending().is_empty() {
                    self.input.cancel_pending();
                } else if !self.search_query.is_empty() {
                    self.clear_search();
                }
            }
            KeyCode::Enter => {
                self.input.checkpoint();
                self.mode = Mode::Insert;
            }
            KeyCode::Tab => self.open_switcher(),
            KeyCode::PageUp => self.scroll_up(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            _ => {}
        }
    }

    /// App-level commands: the key after the leader, or any key in normal mode
    /// when there is no session.
    fn handle_command(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('u') if ctrl => self.scroll_up(self.half_page()),
            KeyCode::Char('d') if ctrl => {
                self.scroll = self.scroll.saturating_sub(self.half_page());
            }
            KeyCode::Char('/') if !self.sessions.is_empty() => self.open_search(),
            KeyCode::Char('q') => self.request_quit(),
            KeyCode::Char('n') => self.open_picker(true),
            KeyCode::Char('N') => self.open_picker(false),
            KeyCode::Char('d') => self.request_close(),
            KeyCode::Char('r') => self.open_rename(self.selected, Mode::Normal),
            KeyCode::Char('T') => self.open_task(self.selected, Mode::Normal),
            KeyCode::Char('h') => self.open_history(),
            KeyCode::Char('b') => self.toggle_sidebar(),
            KeyCode::Char('B') => self.focus_sidebar(),
            KeyCode::Char('M') => self.open_models(),
            KeyCode::Char('e') => self.open_effort(),
            KeyCode::Char('o') => self.open_session_mode(),
            KeyCode::Char('u') => self.open_usage(),
            KeyCode::Char('v') if !self.sessions.is_empty() => self.request_clipboard_image(),
            KeyCode::Char('x') => self.clear_queue(),
            KeyCode::Char('s') | KeyCode::Tab => self.open_switcher(),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('t') => self.toggle_trace(),
            KeyCode::Char('m') => {
                self.mouse = !self.mouse;
                self.set_message(if self.mouse {
                    "mouse on"
                } else {
                    "mouse off: terminal text selection works"
                });
            }
            KeyCode::Char('j') => self.select(1),
            KeyCode::Char('k') => self.select(-1),
            // Terminals without mouse capture turn the wheel into arrow
            // keys on the alternate screen, so arrows scroll the transcript.
            KeyCode::Up => self.scroll_up(3),
            KeyCode::Down => self.scroll = self.scroll.saturating_sub(3),
            KeyCode::PageUp => self.scroll_up(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Char('g') | KeyCode::Home => self.scroll = self.max_scroll.get(),
            KeyCode::Char('G') | KeyCode::End => self.scroll = 0,
            KeyCode::Char('i') | KeyCode::Enter => {
                if self.sessions.is_empty() {
                    self.open_picker(false);
                } else {
                    self.input.checkpoint();
                    self.mode = Mode::Insert;
                }
            }
            _ => {}
        }
    }

    fn half_page(&self) -> u16 {
        (self.transcript_height.get() / 2).max(1)
    }

    fn scroll_up(&mut self, n: u16) {
        self.scroll = self.scroll.saturating_add(n).min(self.max_scroll.get());
    }

    fn open_search(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        self.clear_search();
        self.mode = Mode::Search;
    }

    fn clear_search(&mut self) {
        self.search_query.clear();
        self.search_matches.clear();
        self.search_current = None;
    }

    fn handle_search(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.clear_search();
                self.mode = Mode::Normal;
            }
            KeyCode::Enter => {
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                self.search_query.pop();
                self.update_search();
            }
            KeyCode::Char('u') if ctrl => {
                self.search_query.clear();
                self.update_search();
            }
            KeyCode::Char(c) if !ctrl => {
                self.search_query.push(c);
                self.update_search();
            }
            _ => {}
        }
    }

    fn update_search(&mut self) {
        if self.search_query.is_empty() {
            self.search_matches.clear();
            self.search_current = None;
            return;
        }
        let needle = self.search_query.to_lowercase();
        self.search_matches = self
            .transcript_text
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, line)| line.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect();
        if self.search_matches.is_empty() {
            self.search_current = None;
        } else {
            self.search_current = Some(0);
            self.scroll_to_current_match();
        }
    }

    fn search_step(&mut self, forward: bool) {
        if self.search_query.is_empty() {
            return;
        }
        let needle = self.search_query.to_lowercase();
        let fresh: Vec<usize> = self
            .transcript_text
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, line)| line.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect();
        if fresh.is_empty() {
            self.search_matches.clear();
            self.search_current = None;
            return;
        }
        let next = if fresh == self.search_matches {
            let n = fresh.len();
            match self.search_current {
                Some(i) if forward => (i + 1) % n,
                Some(i) => (i + n - 1) % n,
                None if forward => 0,
                None => n - 1,
            }
        } else {
            let prev_line = self
                .search_current
                .and_then(|i| self.search_matches.get(i).copied());
            self.search_matches = fresh;
            match prev_line {
                Some(line) if forward => self
                    .search_matches
                    .iter()
                    .position(|&l| l > line)
                    .unwrap_or(0),
                Some(line) => self
                    .search_matches
                    .iter()
                    .rposition(|&l| l < line)
                    .unwrap_or(self.search_matches.len() - 1),
                None if forward => 0,
                None => self.search_matches.len() - 1,
            }
        };
        self.search_current = Some(next);
        self.scroll_to_current_match();
    }

    fn scroll_to_current_match(&mut self) {
        let Some(line) = self
            .search_current
            .and_then(|i| self.search_matches.get(i).copied())
        else {
            return;
        };
        let total = self.transcript_text.borrow().len();
        let height = self.transcript_height.get().max(1) as usize;
        let max_scroll = total.saturating_sub(height);
        let target_top = line.saturating_sub(height / 2).min(max_scroll);
        let target_scroll = max_scroll.saturating_sub(target_top);
        self.scroll = u16::try_from(target_scroll).unwrap_or(u16::MAX);
    }

    /// Quit now, or ask first when an agent is mid-turn.
    fn request_quit(&mut self) {
        let busy = self.sessions.iter().any(|s| {
            matches!(
                s.status,
                Status::Running | Status::AwaitingPermission | Status::AwaitingQuestion
            )
        });
        if busy {
            self.confirm = Some(Confirm::Quit);
        } else {
            self.should_quit = true;
        }
    }

    /// Close the selected session, asking first if it is running or has history.
    fn request_close(&mut self) {
        let Some(s) = self.current() else { return };
        if s.is_busy() || !s.entries.is_empty() || !s.queue.is_empty() {
            self.confirm = Some(Confirm::CloseSession);
        } else {
            self.close_selected();
        }
    }

    fn clear_mention(&mut self) {
        self.mention = None;
        self.mention_files = None;
    }

    fn clear_slash(&mut self) {
        self.slash = None;
    }

    fn clear_completions(&mut self) {
        self.clear_mention();
        self.clear_slash();
    }

    fn update_completions(&mut self) {
        if self.mode != Mode::Insert || self.current().is_none() {
            self.clear_completions();
            return;
        }
        if let Some((slash_start, query)) =
            active_slash_command(self.input.chars(), self.input.cursor_index())
        {
            self.clear_mention();
            self.update_slash(slash_start, query);
            return;
        }
        self.clear_slash();
        self.update_mention();
    }

    fn update_slash(&mut self, slash_start: usize, query: String) {
        let Some(s) = self.current() else {
            self.clear_slash();
            return;
        };
        let commands = session_slash_commands(s);
        let prev_selected = self
            .slash
            .as_ref()
            .and_then(|p| p.matches.get(p.cursor))
            .map(|m| m.command.name.clone());
        let matches = filter_slash_commands(&commands, &query);
        let cursor = prev_selected
            .and_then(|name| {
                matches
                    .iter()
                    .position(|m| m.command.name.eq_ignore_ascii_case(&name))
            })
            .unwrap_or(0);
        self.slash = Some(SlashPopup {
            slash_start,
            query,
            matches,
            cursor,
            total_commands: commands.len(),
        });
    }

    fn accept_slash_command(&mut self, trailing_space: bool) -> bool {
        let Some(popup) = self.slash.as_ref() else {
            return false;
        };
        let Some(chosen) = popup.matches.get(popup.cursor) else {
            return false;
        };
        let slash_start = popup.slash_start;
        let end = self.input.cursor_index();
        let next_is_space = self
            .input
            .chars()
            .get(end)
            .is_some_and(|c| c.is_whitespace());
        let replacement = if trailing_space && !next_is_space {
            format!("/{} ", chosen.command.name)
        } else {
            format!("/{}", chosen.command.name)
        };
        self.input.replace_range(slash_start, end, &replacement);
        self.clear_slash();
        true
    }

    fn update_mention(&mut self) {
        if self.mode != Mode::Insert {
            self.clear_mention();
            return;
        }
        let Some(dir) = self.current().map(|s| s.dir(&self.cwd).to_path_buf()) else {
            self.clear_mention();
            return;
        };
        let Some((at_start, query)) =
            files::active_mention(self.input.chars(), self.input.cursor_index())
        else {
            self.clear_mention();
            return;
        };
        let needs_load = self
            .mention_files
            .as_ref()
            .is_none_or(|(cached_dir, _)| cached_dir != &dir);
        if needs_load {
            let listed = files::list_files(&dir);
            self.mention_files = Some((dir, listed));
        }
        let Some((_, listed)) = &self.mention_files else {
            return;
        };
        let prev_selected = self
            .mention
            .as_ref()
            .and_then(|m| m.matches.get(m.cursor))
            .map(|m| m.path.clone());
        let matches = files::fuzzy_filter(listed, &query, 50);
        let cursor = prev_selected
            .and_then(|p| matches.iter().position(|m| m.path == p))
            .unwrap_or(0);
        self.mention = Some(MentionPopup {
            at_start,
            query,
            matches,
            cursor,
            total_files: listed.len(),
        });
    }

    fn accept_mention(&mut self) -> bool {
        let Some(popup) = self.mention.as_ref() else {
            return false;
        };
        let Some(chosen) = popup.matches.get(popup.cursor) else {
            return false;
        };
        let at_start = popup.at_start;
        let replacement = files::format_mention(&chosen.path);
        let end = self.input.cursor_index();
        self.input.replace_range(at_start, end, &replacement);
        self.clear_mention();
        true
    }

    fn handle_insert(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(popup) = self.slash.as_mut() {
            match key.code {
                KeyCode::Esc => {
                    self.clear_slash();
                    return;
                }
                KeyCode::Down | KeyCode::Char('n') if key.code == KeyCode::Down || ctrl => {
                    if !popup.matches.is_empty() {
                        popup.cursor = (popup.cursor + 1) % popup.matches.len();
                    }
                    return;
                }
                KeyCode::Up | KeyCode::Char('p') if key.code == KeyCode::Up || ctrl => {
                    if !popup.matches.is_empty() {
                        popup.cursor =
                            (popup.cursor + popup.matches.len() - 1) % popup.matches.len();
                    }
                    return;
                }
                KeyCode::Tab => {
                    self.accept_slash_command(true);
                    return;
                }
                KeyCode::Enter
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
                {
                    let end = self.input.cursor_index();
                    let has_trailing = self.input.chars()[end..].iter().any(|c| !c.is_whitespace());
                    let chosen = popup.matches.get(popup.cursor).map(|m| {
                        (
                            popup.query.eq_ignore_ascii_case(&m.command.name),
                            m.command.local,
                            m.command.input_hint.is_some(),
                        )
                    });
                    match chosen {
                        None => self.clear_slash(),
                        Some(_) if has_trailing => {
                            self.accept_slash_command(false);
                            return;
                        }
                        Some((exact, local, has_hint)) => {
                            if exact || local || !has_hint {
                                self.accept_slash_command(false);
                                // Fall through to submit immediately.
                            } else {
                                self.accept_slash_command(true);
                                return;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(popup) = self.mention.as_mut() {
            match key.code {
                KeyCode::Esc => {
                    self.clear_mention();
                    return;
                }
                KeyCode::Down | KeyCode::Char('n') if key.code == KeyCode::Down || ctrl => {
                    if !popup.matches.is_empty() {
                        popup.cursor = (popup.cursor + 1) % popup.matches.len();
                    }
                    return;
                }
                KeyCode::Up | KeyCode::Char('p') if key.code == KeyCode::Up || ctrl => {
                    if !popup.matches.is_empty() {
                        popup.cursor =
                            (popup.cursor + popup.matches.len() - 1) % popup.matches.len();
                    }
                    return;
                }
                KeyCode::Tab => {
                    self.accept_mention();
                    return;
                }
                KeyCode::Enter
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
                {
                    if self.accept_mention() {
                        return;
                    }
                    self.clear_mention();
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc => {
                self.clear_completions();
                self.input.leave_insert();
                self.mode = Mode::Normal;
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n');
                self.update_completions();
            }
            KeyCode::Char('j') if ctrl => {
                self.input.insert('\n');
                self.update_completions();
            }
            KeyCode::Char('w') if ctrl => {
                self.input.delete_word_back();
                self.update_completions();
            }
            KeyCode::Char('u') if ctrl => {
                self.input.kill_line_back();
                self.update_completions();
            }
            KeyCode::Char('v') if ctrl || key.modifiers.contains(KeyModifiers::ALT) => {
                self.request_clipboard_image();
            }
            KeyCode::Char('s') if ctrl => {
                self.submit_input(true);
            }
            KeyCode::Char('x') if ctrl => {
                if self.current().is_some_and(|s| !s.queue.is_empty()) {
                    self.clear_queue();
                }
            }
            KeyCode::Enter if ctrl => {
                self.submit_input(true);
            }
            KeyCode::Enter => {
                self.submit_input(false);
            }
            KeyCode::PageUp => self.scroll_up(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Backspace => {
                self.input.backspace();
                self.update_completions();
            }
            KeyCode::Delete => {
                self.input.delete_forward();
                self.update_completions();
            }
            KeyCode::Left => {
                self.input.left();
                self.update_completions();
            }
            KeyCode::Right => {
                self.input.right();
                self.update_completions();
            }
            KeyCode::Up => {
                if self.input.cursor_pos().0 == 0 {
                    if self.input.is_empty()
                        && self.history_nav.is_none()
                        && self.pop_queued_to_input()
                    {
                        return;
                    }
                    self.history_prev();
                } else {
                    self.input.up();
                    self.update_completions();
                }
            }
            KeyCode::Down => {
                if self.input.cursor_pos().0 + 1 >= self.input.line_count() {
                    self.history_next();
                } else {
                    self.input.down();
                    self.update_completions();
                }
            }
            KeyCode::Home => {
                self.input.home();
                self.update_completions();
            }
            KeyCode::End => {
                self.input.end();
                self.update_completions();
            }
            KeyCode::Char(c) if !ctrl => {
                self.input.insert(c);
                self.update_completions();
            }
            _ => {}
        }
    }

    fn submit_input(&mut self, immediate: bool) {
        let text = self.input.text().trim().to_string();
        if text.is_empty() {
            let can_resume = immediate
                || self
                    .current()
                    .is_some_and(|s| s.can_prompt() && !s.queue.is_empty());
            if !can_resume {
                return;
            }
            let Some(s) = self.current_mut() else {
                return;
            };
            if s.queue.is_empty() {
                return;
            }
            let id = s.id;
            let agent = s.spec.id;
            let outcome = s.send_next_queued();
            self.finish_submit(outcome, id, agent, None);
            return;
        }
        if self.slash_model(&text)
            || self.slash_effort(&text)
            || self.slash_mode(&text)
            || self.slash_task(&text)
            || self.slash_history(&text)
            || self.slash_sidebar(&text)
            || self.slash_usage(&text)
            || self.slash_clear(&text)
        {
            self.history_nav = None;
            self.input.clear();
            self.pastes.clear();
            self.images.clear();
            self.clear_completions();
            return;
        }
        let text = self.expand_pastes(&text);
        let images = self.active_images_for(&text);
        let prompt = QueuedPrompt::with_images(text.clone(), images);
        let Some(s) = self.current_mut() else {
            return;
        };
        let id = s.id;
        let agent = s.spec.id;
        let outcome = if immediate {
            s.send_now(prompt)
        } else {
            s.queue_prompt(prompt)
        };
        self.finish_submit(outcome, id, agent, Some(text));
    }

    fn finish_submit(
        &mut self,
        outcome: SubmitOutcome,
        id: usize,
        agent: &str,
        submitted_text: Option<String>,
    ) {
        match outcome {
            SubmitOutcome::Rejected => {
                if self.current().is_some_and(|s| s.status == Status::Failed) {
                    self.set_message("session failed; open a new session");
                }
                return;
            }
            SubmitOutcome::Sent => {
                self.scroll = 0;
                self.persist(id);
                let _ = self.store.save_last_agent(agent);
            }
            SubmitOutcome::Steered => {
                self.scroll = 0;
                self.persist(id);
                let _ = self.store.save_last_agent(agent);
                self.set_message("sent immediately");
            }
            SubmitOutcome::Interrupting => {
                self.scroll = 0;
                self.set_message("interrupting turn to send immediately…");
            }
            SubmitOutcome::Queued => {
                let n = self.current().map_or(1, |s| s.queue.len());
                let msg = if self.current().is_some_and(|s| s.status == Status::Starting) {
                    format!("queued ({n}) · will send when ready")
                } else {
                    format!("queued ({n}) · ^S send now · ↑ edit")
                };
                self.set_message(msg);
            }
        }
        if let Some(text) = submitted_text {
            self.record_history(text);
            self.history_nav = None;
            self.input.clear();
            self.pastes.clear();
            self.images.clear();
            self.clear_completions();
        }
    }

    fn pop_queued_to_input(&mut self) -> bool {
        let popped = self.current_mut().and_then(Session::pop_last_queued);
        let Some(prompt) = popped else {
            return false;
        };
        let normal = self.mode == Mode::Normal;
        self.pastes.clear();
        self.images = prompt.images;
        self.clear_completions();
        self.input.set_text_at(&prompt.text, usize::MAX, normal);
        if !normal {
            self.input.checkpoint();
        }
        self.set_message("editing queued message");
        true
    }

    fn clear_queue(&mut self) {
        let n = self.current_mut().map_or(0, Session::clear_queue);
        if n == 0 {
            self.set_message("no queued messages");
        } else {
            let noun = if n == 1 { "message" } else { "messages" };
            self.set_message(format!("cleared {n} queued {noun}"));
        }
    }

    fn record_history(&mut self, prompt: String) {
        if prompt.trim().is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(prompt.as_str()) {
            self.history.push(prompt);
            if self.history.len() > crate::store::HISTORY_LIMIT {
                let excess = self.history.len() - crate::store::HISTORY_LIMIT;
                self.history.drain(..excess);
            }
            let _ = self.store.save_history(&self.project, &self.history);
        }
    }

    /// Return the active history index if `self.input` still matches the
    /// unmodified recalled entry; otherwise detach so user edits are preserved.
    fn active_history_index(&mut self) -> Option<usize> {
        let index = self.history_nav.as_ref()?.index;
        let matches = self
            .history
            .get(index)
            .is_some_and(|entry| self.input.text() == *entry);
        if matches {
            Some(index)
        } else {
            self.history_nav = None;
            None
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let normal = self.mode == Mode::Normal;
        let target = match self.active_history_index() {
            Some(0) => return,
            Some(i) => i - 1,
            None => {
                let draft = HistoryDraft {
                    text: self.input.text(),
                    cursor: self.input.cursor_index(),
                    pastes: std::mem::take(&mut self.pastes),
                    images: std::mem::take(&mut self.images),
                };
                let last = self.history.len() - 1;
                self.history_nav = Some(HistoryNav { index: last, draft });
                last
            }
        };
        if let Some(nav) = self.history_nav.as_mut() {
            nav.index = target;
        }
        let entry = self.history[target].clone();
        self.pastes.clear();
        self.images.clear();
        self.clear_completions();
        self.input.set_text_first_line_end(&entry, normal);
        if !normal {
            self.input.checkpoint();
        }
    }

    fn history_next(&mut self) {
        let Some(index) = self.active_history_index() else {
            return;
        };
        let normal = self.mode == Mode::Normal;
        if index + 1 < self.history.len() {
            let target = index + 1;
            if let Some(nav) = self.history_nav.as_mut() {
                nav.index = target;
            }
            let entry = self.history[target].clone();
            self.pastes.clear();
            self.images.clear();
            self.clear_completions();
            self.input.set_text_at(&entry, usize::MAX, normal);
        } else if let Some(nav) = self.history_nav.take() {
            self.pastes = nav.draft.pastes;
            self.images = nav.draft.images;
            self.clear_completions();
            self.input
                .set_text_at(&nav.draft.text, nav.draft.cursor, normal);
        }
        if !normal {
            self.input.checkpoint();
        }
    }

    /// Handle `/model` and `/model <name>` locally; returns whether `text`
    /// was that command. It is a terminal-UI command in Claude Code, so
    /// forwarding it to the agent is not reliable.
    fn slash_model(&mut self, text: &str) -> bool {
        let Some(rest) = text.strip_prefix("/model") else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return false; // e.g. `/models`
        }
        let want = rest.trim();
        if want.is_empty() {
            self.open_models();
            return true;
        }
        let Some(s) = self.current_mut() else {
            return true;
        };
        let found = s
            .models
            .available
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(want) || m.name.eq_ignore_ascii_case(want))
            .map(|m| m.id.clone());
        let msg = if s.models.available.is_empty() {
            if s.status == Status::Dormant && s.wake() {
                "starting agent…".into()
            } else if s.status == Status::Starting {
                "agent is still starting".into()
            } else {
                format!("{} does not offer model selection", s.spec.name)
            }
        } else if !s.can_prompt() {
            "change the model between turns".into()
        } else if let Some(id) = found {
            s.set_model(id);
            return true;
        } else {
            let names: Vec<_> = s.models.available.iter().map(|m| m.name.as_str()).collect();
            format!("unknown model `{want}`; try: {}", names.join(", "))
        };
        self.set_message(msg);
        true
    }

    /// Build grouped, search-filtered rows for the `Mode::Model` picker.
    pub fn model_rows(&self) -> Vec<ModelRow> {
        let Some(s) = self.current() else {
            return Vec::new();
        };
        let mut raw: Vec<ModelRow> = Vec::new();
        let mut orch_variants: Vec<ModelVariant> = Vec::new();
        let mut orch_slot: Option<usize> = None;

        for m in &s.models.available {
            if let Some(short) = parse_orchestrator_variant(&m.name) {
                if orch_slot.is_none() {
                    orch_slot = Some(raw.len());
                }
                orch_variants.push(ModelVariant {
                    id: m.id.clone(),
                    name: m.name.clone(),
                    short_label: short.to_string(),
                });
            } else {
                raw.push(ModelRow {
                    label: m.name.clone(),
                    is_orchestrator: is_orchestrator_model_name(&m.name),
                    variants: vec![ModelVariant {
                        id: m.id.clone(),
                        name: m.name.clone(),
                        short_label: m.name.clone(),
                    }],
                });
            }
        }

        if let Some(slot) = orch_slot {
            let label = if orch_variants.len() > 1 {
                "Orchestrator".to_string()
            } else {
                orch_variants[0].name.clone()
            };
            raw.insert(
                slot,
                ModelRow {
                    label,
                    is_orchestrator: true,
                    variants: orch_variants,
                },
            );
        }

        let query = self.model_search.trim().to_ascii_lowercase();
        if query.is_empty() {
            return raw;
        }
        raw.into_iter()
            .filter(|row| {
                row.label.to_ascii_lowercase().contains(&query)
                    || row.variants.iter().any(|v| {
                        v.id.to_ascii_lowercase().contains(&query)
                            || v.name.to_ascii_lowercase().contains(&query)
                            || v.short_label.to_ascii_lowercase().contains(&query)
                    })
            })
            .collect()
    }

    /// Extra ACP `configOptions` relevant to the currently highlighted model row.
    pub fn visible_model_extra_options(&self) -> Vec<crate::agent::acp::ExtraConfigOption> {
        let Some(s) = self.current() else {
            return Vec::new();
        };
        let rows = self.model_rows();
        let row_is_orch = rows
            .get(self.model_cursor)
            .is_some_and(|r| r.is_orchestrator);
        s.extra_config
            .iter()
            .filter(|opt| row_is_orch || !is_orchestrator_extra_option(opt))
            .cloned()
            .collect()
    }

    /// Focusable fields in the `Mode::Model` picker for the active row.
    pub fn model_fields(&self) -> Vec<ModelField> {
        let Some(s) = self.current() else {
            return vec![ModelField::List];
        };
        let rows = self.model_rows();
        let mut fields = vec![ModelField::List];
        if let Some(row) = rows.get(self.model_cursor) {
            if row.variants.len() > 1 {
                fields.push(ModelField::Variant);
            }
        }
        for opt in self.visible_model_extra_options() {
            if !opt.available.is_empty() {
                fields.push(ModelField::ExtraConfig(opt.id));
            }
        }
        if !s.effort.available.is_empty() {
            fields.push(ModelField::Effort);
        }
        fields
    }

    fn sync_model_variant_cursor(&mut self) {
        let rows = self.model_rows();
        if rows.is_empty() {
            self.model_cursor = 0;
            self.model_variant_cursor = 0;
            self.model_focus = ModelField::List;
            return;
        }
        if self.model_cursor >= rows.len() {
            self.model_cursor = rows.len() - 1;
        }
        let current_model = self.current().and_then(|s| s.model().map(str::to_string));
        let row = &rows[self.model_cursor];
        self.model_variant_cursor = current_model
            .as_deref()
            .and_then(|cur| row.variants.iter().position(|v| v.id == cur))
            .unwrap_or(0)
            .min(row.variants.len().saturating_sub(1));
        let fields = self.model_fields();
        if !fields.contains(&self.model_focus) {
            self.model_focus = ModelField::List;
        }
    }

    /// Field adjusted by `←`/`→` in the `Mode::Model` picker.
    ///
    /// When focus is on the model list, effort takes precedence by default over
    /// model/orchestrator variants (falling back to variants only when no effort
    /// slider is available).
    pub fn active_model_step_field(&self) -> Option<ModelField> {
        match &self.model_focus {
            ModelField::List => {
                if self
                    .current()
                    .is_some_and(|s| !s.effort.available.is_empty())
                {
                    return Some(ModelField::Effort);
                }
                if let Some(opt) = self
                    .visible_model_extra_options()
                    .into_iter()
                    .find(|o| !o.available.is_empty() && is_effort_extra_option(o))
                {
                    return Some(ModelField::ExtraConfig(opt.id));
                }
                if self
                    .model_rows()
                    .get(self.model_cursor)
                    .is_some_and(|r| r.variants.len() > 1)
                {
                    return Some(ModelField::Variant);
                }
                None
            }
            other => Some(other.clone()),
        }
    }

    fn step_model_field(&mut self, dir: isize) {
        let Some(target) = self.active_model_step_field() else {
            return;
        };
        match target {
            ModelField::Variant => {
                let rows = self.model_rows();
                let Some(row) = rows.get(self.model_cursor) else {
                    return;
                };
                let n = row.variants.len();
                if n > 1 {
                    let cur = self.model_variant_cursor.min(n - 1);
                    self.model_variant_cursor = if dir >= 0 {
                        (cur + 1) % n
                    } else {
                        (cur + n - 1) % n
                    };
                }
            }
            ModelField::Effort => {
                let n = self.current().map_or(0, |s| s.effort.available.len());
                if n > 0 {
                    let cur = self.model_effort_cursor.unwrap_or(0).min(n - 1);
                    let next = if dir >= 0 {
                        (cur + 1).min(n - 1)
                    } else {
                        cur.saturating_sub(1)
                    };
                    self.model_effort_cursor = Some(next);
                }
            }
            ModelField::ExtraConfig(id) => {
                let Some(opt) = self
                    .current()
                    .and_then(|s| s.extra_config.iter().find(|o| o.id == id))
                else {
                    return;
                };
                let n = opt.available.len();
                let is_slider = is_effort_extra_option(opt);
                if n > 0 {
                    let cur = self
                        .model_extra_cursors
                        .get(&id)
                        .copied()
                        .unwrap_or(0)
                        .min(n - 1);
                    let next = if is_slider {
                        if dir >= 0 {
                            (cur + 1).min(n - 1)
                        } else {
                            cur.saturating_sub(1)
                        }
                    } else if dir >= 0 {
                        (cur + 1) % n
                    } else {
                        (cur + n - 1) % n
                    };
                    self.model_extra_cursors.insert(id, next);
                }
            }
            ModelField::List => {}
        }
    }

    fn open_models(&mut self) {
        let Some(s) = self.current_mut() else { return };
        if s.models.available.is_empty() {
            let msg = if s.status == Status::Dormant && s.wake() {
                "starting agent…".into()
            } else if s.status == Status::Starting {
                "agent is still starting".into()
            } else {
                format!("{} does not offer model selection", s.spec.name)
            };
            self.set_message(msg);
        } else if !s.can_prompt() {
            self.set_message("change the model between turns");
        } else {
            let current_model = s.model().map(str::to_string);
            let effort_cursor = s
                .effort()
                .and_then(|cur| s.effort.available.iter().position(|e| e.id == cur))
                .or_else(|| (!s.effort.available.is_empty()).then_some(0));
            let mut extra_cursors = HashMap::new();
            for opt in &s.extra_config {
                let idx = opt
                    .current
                    .as_deref()
                    .and_then(|cur| opt.available.iter().position(|a| a.id == cur))
                    .unwrap_or(0);
                extra_cursors.insert(opt.id.clone(), idx);
            }
            self.model_search.clear();
            self.model_search_active = false;
            self.model_focus = ModelField::List;
            self.model_effort_cursor = effort_cursor;
            self.model_extra_cursors = extra_cursors;
            let rows = self.model_rows();
            let mut cursor = 0;
            let mut var_cursor = 0;
            if let Some(cur) = current_model.as_deref() {
                for (ri, row) in rows.iter().enumerate() {
                    if let Some(vi) = row.variants.iter().position(|v| v.id == cur) {
                        cursor = ri;
                        var_cursor = vi;
                        break;
                    }
                }
            }
            self.model_cursor = cursor;
            self.model_variant_cursor = var_cursor;
            self.mode = Mode::Model;
        }
    }

    fn handle_model(&mut self, key: KeyEvent) {
        if self.model_search_active {
            let n = self.model_rows().len();
            match key.code {
                KeyCode::Esc => {
                    if !self.model_search.is_empty() {
                        self.model_search.clear();
                        self.sync_model_variant_cursor();
                    }
                    self.model_search_active = false;
                }
                KeyCode::Enter => self.choose_model(self.model_cursor),
                KeyCode::Tab => {
                    self.model_search_active = false;
                    let fields = self.model_fields();
                    if fields.len() > 1 {
                        let i = fields
                            .iter()
                            .position(|f| f == &self.model_focus)
                            .unwrap_or(0);
                        self.model_focus = fields[(i + 1) % fields.len()].clone();
                    }
                }
                KeyCode::BackTab => {
                    self.model_search_active = false;
                    let fields = self.model_fields();
                    if fields.len() > 1 {
                        let i = fields
                            .iter()
                            .position(|f| f == &self.model_focus)
                            .unwrap_or(0);
                        self.model_focus = fields[(i + fields.len() - 1) % fields.len()].clone();
                    }
                }
                KeyCode::Down if n > 0 => {
                    self.model_cursor = (self.model_cursor + 1) % n;
                    self.sync_model_variant_cursor();
                }
                KeyCode::Up if n > 0 => {
                    self.model_cursor = (self.model_cursor + n - 1) % n;
                    self.sync_model_variant_cursor();
                }
                KeyCode::Left => self.step_model_field(-1),
                KeyCode::Right => self.step_model_field(1),
                KeyCode::Backspace => {
                    self.model_search.pop();
                    self.model_cursor = 0;
                    self.sync_model_variant_cursor();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.model_search.push(c);
                    self.model_cursor = 0;
                    self.sync_model_variant_cursor();
                }
                _ => {}
            }
            return;
        }

        let n = self.model_rows().len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Normal,
            KeyCode::Char('/') => {
                self.model_search_active = true;
                self.model_focus = ModelField::List;
            }
            KeyCode::Tab => {
                let fields = self.model_fields();
                if fields.len() > 1 {
                    let i = fields
                        .iter()
                        .position(|f| f == &self.model_focus)
                        .unwrap_or(0);
                    self.model_focus = fields[(i + 1) % fields.len()].clone();
                }
            }
            KeyCode::BackTab => {
                let fields = self.model_fields();
                if fields.len() > 1 {
                    let i = fields
                        .iter()
                        .position(|f| f == &self.model_focus)
                        .unwrap_or(0);
                    self.model_focus = fields[(i + fields.len() - 1) % fields.len()].clone();
                }
            }
            KeyCode::Char('j') | KeyCode::Down if n > 0 => {
                self.model_cursor = (self.model_cursor + 1) % n;
                self.sync_model_variant_cursor();
            }
            KeyCode::Char('k') | KeyCode::Up if n > 0 => {
                self.model_cursor = (self.model_cursor + n - 1) % n;
                self.sync_model_variant_cursor();
            }
            KeyCode::Left | KeyCode::Char('h') => self.step_model_field(-1),
            KeyCode::Right | KeyCode::Char('l') => self.step_model_field(1),
            KeyCode::Enter => self.choose_model(self.model_cursor),
            KeyCode::Char(c) => {
                if let Some(i) = c.to_digit(10).and_then(|d| (d as usize).checked_sub(1)) {
                    self.choose_model(i);
                }
            }
            _ => {}
        }
    }

    fn choose_model(&mut self, i: usize) {
        let rows = self.model_rows();
        let Some(row) = rows.get(i) else {
            return;
        };
        let vi = if i == self.model_cursor {
            self.model_variant_cursor
                .min(row.variants.len().saturating_sub(1))
        } else {
            0
        };
        let chosen_model_id = row.variants.get(vi).map(|v| v.id.clone());
        let effort_idx = self.model_effort_cursor;
        let extra_choices: Vec<(String, usize)> = self
            .model_extra_cursors
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();

        if let Some(s) = self.current_mut() {
            if let Some(id) = chosen_model_id {
                if s.model() != Some(id.as_str()) {
                    s.set_model(id);
                }
            }
            if let Some(ei) = effort_idx {
                if let Some(eff_id) = s.effort.available.get(ei).map(|e| e.id.clone()) {
                    if s.effort() != Some(eff_id.as_str()) {
                        s.set_effort(eff_id);
                    }
                }
            }
            for (cfg_id, ci) in extra_choices {
                let change = s
                    .extra_config
                    .iter()
                    .find(|o| o.id == cfg_id)
                    .and_then(|o| {
                        let val = o.available.get(ci)?.id.clone();
                        (o.current.as_deref() != Some(val.as_str())).then_some(val)
                    });
                if let Some(val) = change {
                    s.set_config_option(cfg_id, val);
                }
            }
            self.mode = Mode::Normal;
        }
    }

    /// Handle `/effort` and `/effort <level>` locally; returns whether `text`
    /// was that command.
    fn slash_effort(&mut self, text: &str) -> bool {
        let Some(rest) = text.strip_prefix("/effort") else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return false; // e.g. `/efforts`
        }
        let want = rest.trim();
        if want.is_empty() {
            self.open_effort();
            return true;
        }
        let Some(s) = self.current_mut() else {
            return true;
        };
        let found = s
            .effort
            .available
            .iter()
            .find(|e| e.id.eq_ignore_ascii_case(want) || e.name.eq_ignore_ascii_case(want))
            .map(|e| e.id.clone());
        let msg = if s.effort.available.is_empty() {
            if s.status == Status::Dormant && s.wake() {
                "starting agent…".into()
            } else if s.status == Status::Starting {
                "agent is still starting".into()
            } else {
                format!("{} does not offer effort selection", s.spec.name)
            }
        } else if !s.can_prompt() {
            "change the effort level between turns".into()
        } else if let Some(id) = found {
            s.set_effort(id);
            return true;
        } else {
            let names: Vec<_> = s.effort.available.iter().map(|e| e.name.as_str()).collect();
            format!("unknown effort `{want}`; try: {}", names.join(", "))
        };
        self.set_message(msg);
        true
    }

    fn open_effort(&mut self) {
        let Some(s) = self.current_mut() else { return };
        if s.effort.available.is_empty() {
            let msg = if s.status == Status::Dormant && s.wake() {
                "starting agent…".into()
            } else if s.status == Status::Starting {
                "agent is still starting".into()
            } else {
                format!("{} does not offer effort selection", s.spec.name)
            };
            self.set_message(msg);
        } else if !s.can_prompt() {
            self.set_message("change the effort level between turns");
        } else {
            self.effort_cursor = s
                .effort()
                .and_then(|cur| s.effort.available.iter().position(|e| e.id == cur))
                .unwrap_or(0);
            self.mode = Mode::Effort;
        }
    }

    fn handle_effort(&mut self, key: KeyEvent) {
        let n = self.current().map_or(0, |s| s.effort.available.len());
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Normal,
            KeyCode::Char('j') | KeyCode::Down if n > 0 => {
                self.effort_cursor = (self.effort_cursor + 1) % n
            }
            KeyCode::Char('k') | KeyCode::Up if n > 0 => {
                self.effort_cursor = (self.effort_cursor + n - 1) % n
            }
            KeyCode::Enter => self.choose_effort(self.effort_cursor),
            KeyCode::Char(c) => {
                if let Some(i) = c.to_digit(10).and_then(|d| (d as usize).checked_sub(1)) {
                    self.choose_effort(i);
                }
            }
            _ => {}
        }
    }

    fn choose_effort(&mut self, i: usize) {
        if let Some(s) = self.current_mut() {
            if let Some(id) = s.effort.available.get(i).map(|e| e.id.clone()) {
                s.set_effort(id);
                self.mode = Mode::Normal;
            }
        }
    }

    /// Handle `/mode` and `/mode <name>` locally; returns whether `text` was
    /// that command.
    fn slash_mode(&mut self, text: &str) -> bool {
        let Some(rest) = text.strip_prefix("/mode") else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return false; // e.g. `/modes`
        }
        let want = rest.trim();
        if want.is_empty() {
            self.open_session_mode();
            return true;
        }
        let Some(s) = self.current_mut() else {
            return true;
        };
        let found = s
            .modes
            .available
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(want) || m.name.eq_ignore_ascii_case(want))
            .map(|m| m.id.clone());
        let msg = if s.modes.available.is_empty() {
            if s.status == Status::Dormant && s.wake() {
                "starting agent…".into()
            } else if s.status == Status::Starting {
                "agent is still starting".into()
            } else {
                format!("{} does not offer session modes", s.spec.name)
            }
        } else if !s.can_prompt() {
            "change the mode between turns".into()
        } else if let Some(id) = found {
            s.set_session_mode(id);
            return true;
        } else {
            let names: Vec<_> = s.modes.available.iter().map(|m| m.name.as_str()).collect();
            format!("unknown mode `{want}`; try: {}", names.join(", "))
        };
        self.set_message(msg);
        true
    }

    fn open_session_mode(&mut self) {
        let Some(s) = self.current_mut() else { return };
        if s.modes.available.is_empty() {
            let msg = if s.status == Status::Dormant && s.wake() {
                "starting agent…".into()
            } else if s.status == Status::Starting {
                "agent is still starting".into()
            } else {
                format!("{} does not offer session modes", s.spec.name)
            };
            self.set_message(msg);
        } else if !s.can_prompt() {
            self.set_message("change the mode between turns");
        } else {
            self.session_mode_cursor = s
                .session_mode()
                .and_then(|cur| s.modes.available.iter().position(|m| m.id == cur))
                .unwrap_or(0);
            self.mode = Mode::SessionModes;
        }
    }

    fn cycle_session_mode(&mut self) {
        let Some(s) = self.current_mut() else { return };
        if s.modes.available.is_empty() {
            let msg = if s.status == Status::Dormant && s.wake() {
                "starting agent…".into()
            } else if s.status == Status::Starting {
                "agent is still starting".into()
            } else {
                format!("{} does not offer session modes", s.spec.name)
            };
            self.set_message(msg);
            return;
        }
        if !s.can_prompt() {
            self.set_message("change the mode between turns");
            return;
        }
        let len = s.modes.available.len();
        if len == 1 {
            let name = s.modes.available[0].name.clone();
            self.set_message(format!("only one mode available: {name}"));
            return;
        }
        let cur = s
            .session_mode()
            .and_then(|id| s.modes.available.iter().position(|m| m.id == id));
        let next_idx = cur.map_or(0, |i| (i + 1) % len);
        let next = s.modes.available[next_idx].clone();
        s.set_session_mode(next.id);
        self.set_message(format!("mode: {}", next.name));
    }

    fn handle_session_mode(&mut self, key: KeyEvent) {
        let n = self.current().map_or(0, |s| s.modes.available.len());
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Normal,
            KeyCode::Char('j') | KeyCode::Down if n > 0 => {
                self.session_mode_cursor = (self.session_mode_cursor + 1) % n
            }
            KeyCode::Char('k') | KeyCode::Up if n > 0 => {
                self.session_mode_cursor = (self.session_mode_cursor + n - 1) % n
            }
            KeyCode::Enter => self.choose_session_mode(self.session_mode_cursor),
            KeyCode::Char(c) => {
                if let Some(i) = c.to_digit(10).and_then(|d| (d as usize).checked_sub(1)) {
                    self.choose_session_mode(i);
                }
            }
            _ => {}
        }
    }

    fn choose_session_mode(&mut self, i: usize) {
        if let Some(s) = self.current_mut() {
            if let Some(id) = s.modes.available.get(i).map(|m| m.id.clone()) {
                s.set_session_mode(id);
                self.mode = Mode::Normal;
            }
        }
    }

    /// Visual order of session indices in the switcher: grouped by task name
    /// (in order of first appearance, followed by ungrouped sessions). When no
    /// session has a task, this is simply `0..self.sessions.len()`.
    pub fn switcher_order(&self) -> Vec<usize> {
        let has_tasks = self.sessions.iter().any(|s| s.task.is_some());
        if !has_tasks {
            return (0..self.sessions.len()).collect();
        }
        let mut task_names: Vec<&str> = Vec::new();
        for s in &self.sessions {
            if let Some(t) = s.task.as_deref() {
                if !task_names.contains(&t) {
                    task_names.push(t);
                }
            }
        }
        let mut order = Vec::with_capacity(self.sessions.len());
        for task in task_names {
            for (i, s) in self.sessions.iter().enumerate() {
                if s.task.as_deref() == Some(task) {
                    order.push(i);
                }
            }
        }
        for (i, s) in self.sessions.iter().enumerate() {
            if s.task.is_none() {
                order.push(i);
            }
        }
        order
    }

    fn open_switcher(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        for s in &mut self.sessions {
            if s.worktree.is_some() {
                s.refresh_worktree_state();
            }
        }
        let order = self.switcher_order();
        self.switcher_cursor = order.iter().position(|&i| i == self.selected).unwrap_or(0);
        self.mode = Mode::Switcher;
    }

    fn handle_switcher(&mut self, key: KeyEvent) {
        let order = self.switcher_order();
        let n = order.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('s') | KeyCode::Tab => {
                self.mode = Mode::Normal
            }
            KeyCode::Char('j') | KeyCode::Down if n > 0 => {
                self.switcher_cursor = (self.switcher_cursor + 1) % n
            }
            KeyCode::Char('k') | KeyCode::Up if n > 0 => {
                self.switcher_cursor = (self.switcher_cursor + n - 1) % n
            }
            KeyCode::Char('r') if n > 0 => {
                if let Some(&target) = order.get(self.switcher_cursor) {
                    self.open_rename(target, Mode::Switcher);
                }
            }
            KeyCode::Char('t') if n > 0 => {
                if let Some(&target) = order.get(self.switcher_cursor) {
                    self.open_task(target, Mode::Switcher);
                }
            }
            KeyCode::Char('h') => self.open_history(),
            KeyCode::Enter => {
                if let Some(&target) = order.get(self.switcher_cursor) {
                    self.switch_to(target);
                }
            }
            KeyCode::Char(c) => {
                if let Some(i) = c.to_digit(10).and_then(|d| (d as usize).checked_sub(1)) {
                    if let Some(&target) = order.get(i) {
                        self.switch_to(target);
                    }
                }
            }
            _ => {}
        }
    }

    fn switch_to(&mut self, i: usize) {
        if i < self.sessions.len() {
            if i != self.selected {
                self.selected = i;
                self.scroll = 0;
                self.clear_search();
                self.clear_completions();
                self.sync_question_draft();
            }
            self.sessions[i].attention = false;
            if self.sessions[i].worktree.is_some() {
                self.sessions[i].refresh_worktree_state();
            }
            self.mode = Mode::Normal;
        }
    }

    fn handle_help(&mut self, key: KeyEvent) {
        if matches!(
            key.code,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?')
        ) {
            self.mode = Mode::Normal;
        }
    }

    fn open_usage(&mut self) {
        self.open_usage_with_refresh(false);
    }

    fn open_usage_with_refresh(&mut self, force: bool) {
        let Some(agent_id) = self.current().map(|s| s.spec.id) else {
            return;
        };
        self.usage_scroll.set(0);
        self.mode = Mode::Usage;
        self.request_quota(agent_id, force);
    }

    /// Start the background CLI quota fetcher (live TUI only).
    pub fn start_quota_fetcher(&mut self) {
        if self.quota_fetcher.is_none() {
            self.quota_fetcher = Some(QuotaFetcher::spawn());
        }
    }

    /// Cached quota state for `agent_id`, if any.
    pub fn quota_for(&self, agent_id: &str) -> Option<&QuotaCacheEntry> {
        self.quotas.get(agent_id)
    }

    fn request_quota(&mut self, agent_id: &str, force: bool) {
        if !quota::supports_quota(agent_id) {
            return;
        }
        let Some(fetcher) = &self.quota_fetcher else {
            return;
        };
        let entry = self.quotas.entry(agent_id.to_string()).or_default();
        if entry.loading_since.is_some() {
            return;
        }
        if !force
            && entry
                .fetched_at
                .is_some_and(|t| t.elapsed() < QUOTA_CACHE_TTL)
        {
            return;
        }
        entry.loading_since = Some(Instant::now());
        entry.error = None;
        fetcher.request(agent_id);
    }

    fn usage_scroll_up(&self, n: u16) {
        self.usage_scroll
            .set(self.usage_scroll.get().saturating_sub(n));
    }

    fn usage_scroll_down(&self, n: u16) {
        let next = self
            .usage_scroll
            .get()
            .saturating_add(n)
            .min(self.usage_max_scroll.get());
        self.usage_scroll.set(next);
    }

    fn handle_usage(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                self.mode = Mode::Normal;
            }
            KeyCode::Char('q') if !ctrl => {
                self.mode = Mode::Normal;
            }
            KeyCode::Char('u') if !ctrl => {
                self.mode = Mode::Normal;
            }
            KeyCode::Char('u') if ctrl => {
                let step = (self.usage_page.get() / 2).max(1);
                self.usage_scroll_up(step);
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl => self.usage_scroll_down(1),
            KeyCode::Up | KeyCode::Char('k') if !ctrl => self.usage_scroll_up(1),
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.usage_scroll_down(self.usage_page.get().max(1));
            }
            KeyCode::PageUp => {
                self.usage_scroll_up(self.usage_page.get().max(1));
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.usage_scroll.set(0);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.usage_scroll.set(self.usage_max_scroll.get());
            }
            KeyCode::Char('r') if !ctrl => {
                if let Some(agent_id) = self.current().map(|s| s.spec.id) {
                    if quota::supports_quota(agent_id) {
                        self.request_quota(agent_id, true);
                    }
                }
            }
            _ => {}
        }
    }

    /// Handle `/usage [refresh]` locally: opens the usage & quota modal without
    /// sending a turn to the agent.
    fn slash_usage(&mut self, text: &str) -> bool {
        let Some(rest) = text.strip_prefix("/usage") else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return false;
        }
        let arg = rest.trim().to_ascii_lowercase();
        match arg.as_str() {
            "" => self.open_usage(),
            "refresh" | "sync" => self.open_usage_with_refresh(true),
            _ => self.set_message("usage: /usage [refresh]"),
        }
        true
    }

    fn open_rename(&mut self, target: usize, return_mode: Mode) {
        let Some(s) = self.sessions.get(target) else {
            return;
        };
        self.rename_target = target;
        self.rename_buf = s.label.clone().unwrap_or_default();
        self.rename_return = return_mode;
        self.mode = Mode::Rename;
    }

    fn handle_rename(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.mode = self.rename_return,
            KeyCode::Enter => self.apply_rename(),
            KeyCode::Backspace => {
                self.rename_buf.pop();
            }
            KeyCode::Char('u') if ctrl => self.rename_buf.clear(),
            KeyCode::Char(c) if !ctrl && !c.is_control() => self.rename_buf.push(c),
            _ => {}
        }
    }

    fn apply_rename(&mut self) {
        let trimmed = self.rename_buf.trim();
        let label = (!trimmed.is_empty()).then(|| trimmed.to_string());
        let mut persist_id = None;
        let mut remove_key = None;
        if let Some(s) = self.sessions.get_mut(self.rename_target) {
            s.label = label;
            if s.has_content() {
                persist_id = Some(s.id);
            } else {
                remove_key = Some(s.key.clone());
            }
        }
        if let Some(id) = persist_id {
            self.persist(id);
        }
        if let Some(key) = remove_key {
            self.store.remove(&key);
        }
        self.mode = self.rename_return;
    }

    /// Handle `/task` and `/task <name>` locally; returns whether `text` was
    /// that command. Passing `-` or `clear` clears the session's task.
    fn slash_task(&mut self, text: &str) -> bool {
        let Some(rest) = text.strip_prefix("/task") else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return false;
        }
        let want = rest.trim();
        if want.is_empty() {
            self.open_task(self.selected, Mode::Normal);
            return true;
        }
        let task = (!want.eq_ignore_ascii_case("clear") && want != "-").then(|| want.to_string());
        self.set_session_task(self.selected, task.clone());
        match task {
            Some(name) => self.set_message(format!("task: {name}")),
            None => self.set_message("task cleared"),
        }
        true
    }

    /// Handle `/history` (and alias `/resume`) locally.
    fn slash_history(&mut self, text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed == "/history" || trimmed == "/resume" {
            self.open_history();
            return true;
        }
        false
    }

    /// Handle `/sidebar [show|hide|focus|repo|all|refresh]` locally.
    fn slash_sidebar(&mut self, text: &str) -> bool {
        let Some(rest) = text.strip_prefix("/sidebar") else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return false;
        }
        let arg = rest.trim().to_ascii_lowercase();
        match arg.as_str() {
            "" | "toggle" => self.toggle_sidebar(),
            "show" | "on" => {
                if !self.sidebar_visible {
                    self.toggle_sidebar();
                } else {
                    self.set_message("sidebar already visible");
                }
            }
            "hide" | "off" => {
                if self.sidebar_visible {
                    self.toggle_sidebar();
                } else {
                    self.set_message("sidebar already hidden");
                }
            }
            "focus" => self.focus_sidebar(),
            "all" => {
                if !self.sidebar_all_repos {
                    self.toggle_sidebar_scope();
                } else {
                    self.set_message("sidebar: all repos");
                }
            }
            "repo" | "local" => {
                if self.sidebar_all_repos {
                    self.toggle_sidebar_scope();
                } else {
                    self.set_message("sidebar: current repo");
                }
            }
            "refresh" | "sync" => {
                self.refresh_sidebar_recent();
                self.request_status_poll(true);
                self.set_message("refreshing git & PR status…");
            }
            _ => {
                self.set_message("usage: /sidebar [show|hide|focus|repo|all|refresh]");
            }
        }
        true
    }

    /// Handle `/clear` locally: archive the current conversation to history
    /// (when it has turns), clear transcript/usage/queue, and start a fresh
    /// ACP session in place while keeping the agent, worktree, label, task,
    /// and model/effort/mode settings.
    fn slash_clear(&mut self, text: &str) -> bool {
        let Some(rest) = text.strip_prefix("/clear") else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return false; // e.g. `/clearing`
        }
        if !rest.trim().is_empty() {
            self.set_message("usage: /clear");
            return true;
        }
        self.clear_current_session();
        true
    }

    fn clear_current_session(&mut self) {
        let Some(status) = self.current().map(|s| s.status) else {
            return;
        };
        if status == Status::Starting {
            self.set_message("agent is still starting");
            return;
        }
        if matches!(
            status,
            Status::Running | Status::AwaitingPermission | Status::AwaitingQuestion
        ) {
            self.set_message("clear the session between turns");
            return;
        }
        let Some(s) = self.sessions.get_mut(self.selected) else {
            return;
        };
        let archived = if s.has_conversation() {
            let old_key = s.key.clone();
            let _ = self.store.save(&old_key, &s.record_closed(&self.cwd));
            s.key = crate::store::next_key(s.spec.id, &old_key);
            true
        } else {
            false
        };
        let key_before_reset = s.key.clone();
        if !s.reset() {
            return;
        }
        let sid = s.id;
        let persist_new = s.has_content();
        if !archived && !persist_new {
            self.store.remove(&key_before_reset);
        }
        if persist_new {
            self.persist(sid);
        }
        self.trace_overrides.retain(|(id, _)| *id != sid);
        self.trace_toggles.borrow_mut().clear();
        self.scroll = 0;
        self.selection = None;
        self.question_draft = None;
        self.clear_search();
        self.refresh_sidebar_recent();
        self.request_status_poll(false);
        self.set_message(if archived {
            "conversation cleared (previous saved to history)"
        } else {
            "conversation cleared"
        });
    }

    /// Spawn the background git & `gh` PR poller (called by the live TUI).
    pub fn start_status_poller(&mut self) {
        if self.status_poller.is_none() {
            self.status_poller = Some(StatusPoller::spawn());
        }
        self.refresh_sidebar_recent();
        self.request_status_poll(false);
    }

    /// Ask the background poller to refresh git and GitHub PR status for open
    /// and recent sessions. No-op when the poller has not been started.
    pub fn request_status_poll(&mut self, force_gh: bool) {
        let Some(poller) = &self.status_poller else {
            return;
        };
        let mut targets = Vec::new();
        for s in &self.sessions {
            let cwd = s
                .origin_cwd()
                .map_or_else(|| self.cwd.clone(), Path::to_path_buf);
            let repo_root = s
                .worktree
                .as_ref()
                .map(|w| w.repo().to_path_buf())
                .or_else(|| Some(self.cached_repo_root(&cwd)));
            targets.push(BranchTarget {
                session_key: s.key.clone(),
                cwd,
                repo_root,
                worktree_path: s.worktree.as_ref().map(|w| w.path.clone()),
                branch: s.worktree.as_ref().map(|w| w.branch.clone()),
                base: s.worktree.as_ref().map(|w| w.base().to_string()),
                cached_pr: s
                    .pr
                    .clone()
                    .or_else(|| self.branch_statuses.get(&s.key).and_then(|b| b.pr.clone())),
            });
        }
        for idx in self.sidebar_recent_indices() {
            if let Some(item) = self.sidebar_recent.get(idx) {
                let rec = &item.record;
                let repo_root = rec
                    .worktree
                    .as_ref()
                    .map(|w| w.repo().to_path_buf())
                    .or_else(|| Some(self.cached_repo_root(&rec.cwd)));
                targets.push(BranchTarget {
                    session_key: item.key.clone(),
                    cwd: rec.cwd.clone(),
                    repo_root,
                    worktree_path: rec.worktree.as_ref().map(|w| w.path.clone()),
                    branch: rec.worktree.as_ref().map(|w| w.branch.clone()),
                    base: rec.worktree.as_ref().map(|w| w.base().to_string()),
                    cached_pr: rec.pr.clone().or_else(|| {
                        self.branch_statuses
                            .get(&item.key)
                            .and_then(|b| b.pr.clone())
                    }),
                });
            }
        }
        poller.request(targets, force_gh);
        self.next_status_poll = Some(Instant::now() + GH_POLL_INTERVAL);
    }

    /// Merge refreshed git/PR statuses into `App` and persist newly discovered
    /// PR metadata onto session records so history entries keep PR badges even
    /// after worktree cleanup.
    pub fn apply_branch_statuses(&mut self, statuses: HashMap<String, BranchStatus>) {
        for (key, st) in statuses {
            if let Some(pr) = &st.pr {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.key == key) {
                    if s.pr.as_ref() != Some(pr) {
                        s.pr = Some(pr.clone());
                        if s.has_content() {
                            self.store.update_pr(&key, pr);
                        }
                    }
                } else {
                    if let Some(item) = self.sidebar_recent.iter_mut().find(|i| i.key == key) {
                        if item.record.pr.as_ref() != Some(pr) {
                            item.record.pr = Some(pr.clone());
                            self.store.update_pr(&key, pr);
                        }
                    }
                }
            }
            self.branch_statuses.insert(key, st);
        }
    }

    /// Effective GitHub PR metadata for a session key (live polled data takes
    /// precedence over persisted fallback).
    pub fn session_pr<'a>(&'a self, key: &str, fallback: Option<&'a PrInfo>) -> Option<&'a PrInfo> {
        self.branch_statuses
            .get(key)
            .and_then(|b| b.pr.as_ref())
            .or(fallback)
    }

    fn cached_repo_root(&self, dir: &Path) -> PathBuf {
        if let Some(cached) = self.repo_root_cache.borrow().get(dir) {
            return cached.clone();
        }
        let root = crate::store::project_root(dir);
        self.repo_root_cache
            .borrow_mut()
            .insert(dir.to_path_buf(), root.clone());
        root
    }

    /// Whether a session with directory `cwd` / optional `worktree` belongs to
    /// the same repository/project as the current working directory.
    pub fn is_in_current_repo(&self, cwd: &Path, worktree: Option<&Worktree>) -> bool {
        if cwd == self.cwd {
            return true;
        }
        if let Some(wt) = worktree {
            let wt_repo = self.cached_repo_root(wt.repo());
            if wt_repo == self.project {
                return true;
            }
        }
        self.cached_repo_root(cwd) == self.project
    }

    fn save_ui_prefs(&self) {
        let prefs = UiPrefs {
            sidebar_visible: self.sidebar_visible,
            sidebar_all_repos: self.sidebar_all_repos,
        };
        let _ = self.store.save_ui_prefs(&prefs);
    }

    /// Reload recent (non-open) saved sessions for the left sidebar.
    pub fn refresh_sidebar_recent(&mut self) {
        let open_keys: HashSet<&str> = self.sessions.iter().map(|s| s.key.as_str()).collect();
        self.sidebar_recent = self
            .store
            .load_all()
            .into_iter()
            .filter(|(key, _)| !open_keys.contains(key.as_str()))
            .map(|(key, record)| {
                let preview = record_preview(&record.entries);
                HistoryEntry {
                    key,
                    record,
                    is_open: false,
                    preview,
                }
            })
            .collect();
        self.clamp_sidebar_cursor();
    }

    /// Active sessions to display in the sidebar (grouped by task like the
    /// switcher, filtered by repo scope while always keeping the selected session).
    pub fn sidebar_active_order(&self) -> Vec<usize> {
        self.switcher_order()
            .into_iter()
            .filter(|&si| {
                if self.sidebar_all_repos || si == self.selected {
                    return true;
                }
                let s = &self.sessions[si];
                let cwd = s.origin_cwd().unwrap_or(&self.cwd);
                self.is_in_current_repo(cwd, s.worktree.as_ref())
            })
            .collect()
    }

    /// Recent (archived/closed) saved session indices to display in the sidebar.
    pub fn sidebar_recent_indices(&self) -> Vec<usize> {
        const SIDEBAR_RECENT_LIMIT: usize = 25;
        self.sidebar_recent
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                self.sidebar_all_repos
                    || self.is_in_current_repo(&item.record.cwd, item.record.worktree.as_ref())
            })
            .take(SIDEBAR_RECENT_LIMIT)
            .map(|(i, _)| i)
            .collect()
    }

    /// Ordered selectable items in the left sidebar (active sessions, then recent).
    pub fn sidebar_items(&self) -> Vec<SidebarItem> {
        let mut out: Vec<SidebarItem> = self
            .sidebar_active_order()
            .into_iter()
            .map(SidebarItem::Active)
            .collect();
        out.extend(
            self.sidebar_recent_indices()
                .into_iter()
                .map(SidebarItem::Recent),
        );
        out
    }

    fn clamp_sidebar_cursor(&mut self) {
        let n = self.sidebar_items().len();
        if n == 0 {
            self.sidebar_cursor = 0;
        } else {
            self.sidebar_cursor = self.sidebar_cursor.min(n - 1);
        }
    }

    /// Toggle visibility of the left sidebar and persist the user's preference.
    pub fn toggle_sidebar(&mut self) {
        self.sidebar_visible = !self.sidebar_visible;
        if !self.sidebar_visible && self.mode == Mode::Sidebar {
            self.mode = Mode::Normal;
        }
        self.save_ui_prefs();
        if self.sidebar_visible {
            self.refresh_sidebar_recent();
            self.request_status_poll(false);
            self.set_message("sidebar shown");
        } else {
            self.set_message("sidebar hidden");
        }
    }

    /// Toggle sidebar scope between current repo and all repos and persist it.
    pub fn toggle_sidebar_scope(&mut self) {
        self.sidebar_all_repos = !self.sidebar_all_repos;
        self.save_ui_prefs();
        self.sidebar_scroll.set(0);
        self.clamp_sidebar_cursor();
        self.request_status_poll(false);
        self.set_message(if self.sidebar_all_repos {
            "sidebar: all repos"
        } else {
            "sidebar: current repo"
        });
    }

    /// Focus the left sidebar for keyboard navigation (showing it if hidden).
    pub fn focus_sidebar(&mut self) {
        if !self.sidebar_visible {
            self.sidebar_visible = true;
            self.save_ui_prefs();
        }
        self.refresh_sidebar_recent();
        let items = self.sidebar_items();
        self.sidebar_cursor = items
            .iter()
            .position(|it| matches!(it, SidebarItem::Active(si) if *si == self.selected))
            .unwrap_or(0);
        self.mode = Mode::Sidebar;
    }

    fn handle_sidebar(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let items = self.sidebar_items();
        let n = items.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if !ctrl => {
                self.mode = Mode::Normal;
            }
            KeyCode::Char('b') if !ctrl => self.toggle_sidebar(),
            KeyCode::Tab => self.toggle_sidebar_scope(),
            KeyCode::Char('r' | 'R') if !ctrl => {
                self.refresh_sidebar_recent();
                self.request_status_poll(true);
                self.set_message("refreshing git & PR status…");
            }
            KeyCode::Char('n') if !ctrl => self.open_picker(true),
            KeyCode::Char('N') if !ctrl => self.open_picker(false),
            KeyCode::Char('?') if !ctrl => self.mode = Mode::Help,
            KeyCode::Down | KeyCode::Char('j') if !ctrl && n > 0 => {
                self.sidebar_cursor = (self.sidebar_cursor + 1) % n;
            }
            KeyCode::Up | KeyCode::Char('k') if !ctrl && n > 0 => {
                self.sidebar_cursor = (self.sidebar_cursor + n - 1) % n;
            }
            KeyCode::Char('n') if ctrl && n > 0 => {
                self.sidebar_cursor = (self.sidebar_cursor + 1) % n;
            }
            KeyCode::Char('p') if ctrl && n > 0 => {
                self.sidebar_cursor = (self.sidebar_cursor + n - 1) % n;
            }
            KeyCode::Char('g') | KeyCode::Home if !ctrl && n > 0 => {
                self.sidebar_cursor = 0;
            }
            KeyCode::Char('G') | KeyCode::End if !ctrl && n > 0 => {
                self.sidebar_cursor = n - 1;
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if !ctrl => {
                match items.get(self.sidebar_cursor) {
                    Some(SidebarItem::Active(si)) => {
                        self.switch_to(*si);
                    }
                    Some(SidebarItem::Recent(ri)) => {
                        if let Some(key) = self.sidebar_recent.get(*ri).map(|e| e.key.clone()) {
                            self.reopen_session_by_key(&key);
                        }
                    }
                    None => {
                        self.mode = Mode::Normal;
                    }
                }
            }
            KeyCode::Char('d' | 'x') | KeyCode::Delete if !ctrl => {
                match items.get(self.sidebar_cursor) {
                    Some(SidebarItem::Active(si)) => {
                        self.switch_to(*si);
                        self.request_close();
                    }
                    Some(SidebarItem::Recent(ri)) => {
                        if let Some(key) = self.sidebar_recent.get(*ri).map(|e| e.key.clone()) {
                            self.store.remove(&key);
                            self.branch_statuses.remove(&key);
                            self.refresh_sidebar_recent();
                            self.set_message("deleted saved session");
                        }
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    /// Distinct existing task names across open sessions, in order of first appearance.
    pub fn existing_tasks(&self) -> Vec<String> {
        let mut out = Vec::new();
        for s in &self.sessions {
            if let Some(t) = &s.task {
                if !out.contains(t) {
                    out.push(t.clone());
                }
            }
        }
        out
    }

    fn open_task(&mut self, target: usize, return_mode: Mode) {
        let Some(s) = self.sessions.get(target) else {
            return;
        };
        self.task_target = target;
        self.task_buf = s.task.clone().unwrap_or_default();
        self.task_return = return_mode;
        self.mode = Mode::Task;
    }

    fn handle_task(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.mode = self.task_return,
            KeyCode::Enter => self.apply_task(),
            KeyCode::Tab => {
                let tasks = self.existing_tasks();
                if !tasks.is_empty() {
                    let next = tasks
                        .iter()
                        .position(|t| t == self.task_buf.trim())
                        .map_or(0, |i| (i + 1) % tasks.len());
                    self.task_buf = tasks[next].clone();
                }
            }
            KeyCode::Backspace => {
                self.task_buf.pop();
            }
            KeyCode::Char('u') if ctrl => self.task_buf.clear(),
            KeyCode::Char(c) if !ctrl && !c.is_control() => self.task_buf.push(c),
            _ => {}
        }
    }

    fn apply_task(&mut self) {
        let trimmed = self.task_buf.trim();
        let task = (!trimmed.is_empty()).then(|| trimmed.to_string());
        let target = self.task_target;
        self.set_session_task(target, task);
        if self.task_return == Mode::Switcher {
            let order = self.switcher_order();
            self.switcher_cursor = order.iter().position(|&i| i == target).unwrap_or(0);
        }
        self.mode = self.task_return;
    }

    fn set_session_task(&mut self, target: usize, task: Option<String>) {
        let mut persist_id = None;
        let mut remove_key = None;
        if let Some(s) = self.sessions.get_mut(target) {
            s.task = task;
            if s.has_content() {
                persist_id = Some(s.id);
            } else {
                remove_key = Some(s.key.clone());
            }
        }
        if let Some(id) = persist_id {
            self.persist(id);
        }
        if let Some(key) = remove_key {
            self.store.remove(&key);
        }
    }

    fn open_history(&mut self) {
        // Flush any unsaved open sessions with content so history reflects live state.
        let ids: Vec<usize> = self.sessions.iter().map(|s| s.id).collect();
        for id in ids {
            self.persist(id);
        }
        self.reload_history(true);
        self.mode = Mode::History;
    }

    fn reload_history(&mut self, reset_scope: bool) {
        let open_keys: HashSet<&str> = self.sessions.iter().map(|s| s.key.as_str()).collect();
        self.history_items = self
            .store
            .load_all()
            .into_iter()
            .map(|(key, record)| {
                let is_open = open_keys.contains(key.as_str());
                let preview = record_preview(&record.entries);
                HistoryEntry {
                    key,
                    record,
                    is_open,
                    preview,
                }
            })
            .collect();
        if reset_scope {
            self.history_query.clear();
            self.history_searching = false;
            let has_local = self
                .history_items
                .iter()
                .any(|item| item.record.cwd == self.cwd);
            self.history_all_dirs = !has_local && !self.history_items.is_empty();
        }
        self.refilter_history();
    }

    /// Number of saved records in the current directory vs. across all directories.
    pub fn history_counts(&self) -> (usize, usize) {
        let local = self
            .history_items
            .iter()
            .filter(|item| item.record.cwd == self.cwd)
            .count();
        (local, self.history_items.len())
    }

    fn refilter_history(&mut self) {
        let tokens: Vec<String> = self
            .history_query
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .collect();
        self.history_filtered = self
            .history_items
            .iter()
            .enumerate()
            .filter(|(_, item)| self.history_all_dirs || item.record.cwd == self.cwd)
            .filter(|(_, item)| history_matches(item, &tokens))
            .map(|(i, _)| i)
            .collect();
        if self.history_filtered.is_empty() {
            self.history_cursor = 0;
        } else {
            self.history_cursor = self.history_cursor.min(self.history_filtered.len() - 1);
        }
    }

    fn handle_history(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.history_filtered.len();
        if self.history_searching {
            match key.code {
                KeyCode::Esc => self.history_searching = false,
                KeyCode::Enter => self.reopen_history_selected(),
                KeyCode::Tab => {
                    self.history_all_dirs = !self.history_all_dirs;
                    self.refilter_history();
                }
                KeyCode::Down if n > 0 => {
                    self.history_cursor = (self.history_cursor + 1) % n;
                }
                KeyCode::Up if n > 0 => {
                    self.history_cursor = (self.history_cursor + n - 1) % n;
                }
                KeyCode::Char('j' | 'n') if ctrl && n > 0 => {
                    self.history_cursor = (self.history_cursor + 1) % n;
                }
                KeyCode::Char('k' | 'p') if ctrl && n > 0 => {
                    self.history_cursor = (self.history_cursor + n - 1) % n;
                }
                KeyCode::Delete => self.delete_history_selected(),
                KeyCode::Char('x') if ctrl => self.delete_history_selected(),
                KeyCode::Backspace => {
                    self.history_query.pop();
                    self.history_cursor = 0;
                    self.refilter_history();
                }
                KeyCode::Char('u') if ctrl => {
                    self.history_query.clear();
                    self.history_cursor = 0;
                    self.refilter_history();
                }
                KeyCode::Char(c) if !ctrl && !c.is_control() => {
                    self.history_query.push(c);
                    self.history_cursor = 0;
                    self.refilter_history();
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                if !self.history_query.is_empty() {
                    self.history_query.clear();
                    self.history_cursor = 0;
                    self.refilter_history();
                } else {
                    self.mode = Mode::Normal;
                }
            }
            KeyCode::Char('q') if !ctrl => self.mode = Mode::Normal,
            KeyCode::Char('/') if !ctrl => self.history_searching = true,
            KeyCode::Enter => self.reopen_history_selected(),
            KeyCode::Tab => {
                self.history_all_dirs = !self.history_all_dirs;
                self.refilter_history();
            }
            KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                self.history_cursor = (self.history_cursor + 1) % n;
            }
            KeyCode::Up | KeyCode::Char('k') if n > 0 => {
                self.history_cursor = (self.history_cursor + n - 1) % n;
            }
            KeyCode::Char('n') if ctrl && n > 0 => {
                self.history_cursor = (self.history_cursor + 1) % n;
            }
            KeyCode::Char('p') if ctrl && n > 0 => {
                self.history_cursor = (self.history_cursor + n - 1) % n;
            }
            KeyCode::Char('g') | KeyCode::Home if !ctrl && n > 0 => {
                self.history_cursor = 0;
            }
            KeyCode::Char('G') | KeyCode::End if !ctrl && n > 0 => {
                self.history_cursor = n - 1;
            }
            KeyCode::PageDown if n > 0 => {
                self.history_cursor = (self.history_cursor + 5).min(n - 1);
            }
            KeyCode::PageUp if n > 0 => {
                self.history_cursor = self.history_cursor.saturating_sub(5);
            }
            KeyCode::Char('u') if ctrl && !self.history_query.is_empty() => {
                self.history_query.clear();
                self.history_cursor = 0;
                self.refilter_history();
            }
            KeyCode::Delete | KeyCode::Char('x') => self.delete_history_selected(),
            _ => {}
        }
    }

    fn delete_history_selected(&mut self) {
        let Some(&idx) = self.history_filtered.get(self.history_cursor) else {
            return;
        };
        let Some(item) = self.history_items.get(idx) else {
            return;
        };
        if item.is_open {
            self.set_message("close the open session before deleting it from history");
            return;
        }
        let key = item.key.clone();
        self.store.remove(&key);
        self.branch_statuses.remove(&key);
        self.reload_history(false);
        self.refresh_sidebar_recent();
        self.set_message("deleted saved session");
    }

    fn reopen_history_selected(&mut self) {
        let Some(&idx) = self.history_filtered.get(self.history_cursor) else {
            return;
        };
        let Some(item) = self.history_items.get(idx).cloned() else {
            return;
        };
        self.reopen_record(item.key, item.record);
    }

    fn reopen_session_by_key(&mut self, key: &str) {
        if let Some(pos) = self.sessions.iter().position(|s| s.key == key) {
            self.history_searching = false;
            self.switch_to(pos);
            self.set_message(format!(
                "switched to {}",
                self.sessions[pos].display_title()
            ));
            return;
        }
        let found = self
            .sidebar_recent
            .iter()
            .find(|e| e.key == key)
            .map(|e| (e.key.clone(), e.record.clone()))
            .or_else(|| self.store.load_all().into_iter().find(|(k, _)| k == key));
        let Some((k, rec)) = found else {
            self.refresh_sidebar_recent();
            self.set_message("saved session no longer exists");
            return;
        };
        self.reopen_record(k, rec);
    }

    fn reopen_record(&mut self, key: String, record: crate::store::Record) {
        if let Some(pos) = self.sessions.iter().position(|s| s.key == key) {
            self.history_searching = false;
            self.switch_to(pos);
            self.set_message(format!(
                "switched to {}",
                self.sessions[pos].display_title()
            ));
            return;
        }
        let Some(spec) = agent::find(&record.agent) else {
            self.set_message(format!("unknown agent `{}`", record.agent));
            return;
        };
        let mut notices = Vec::new();
        let origin_cwd = record.cwd.clone();
        let worktree = match record.worktree.clone() {
            Some(w) if w.path.is_dir() => Some(w),
            Some(w) => {
                let fallback_desc = if origin_cwd.is_dir() {
                    origin_cwd.display().to_string()
                } else {
                    "the current directory".to_string()
                };
                notices.push(format!(
                    "worktree {} is gone, running in {fallback_desc}",
                    w.path.display()
                ));
                None
            }
            None => None,
        };
        if worktree.is_none() && !origin_cwd.is_dir() && origin_cwd != self.cwd {
            notices.push(format!(
                "directory {} is gone, running in the current directory",
                origin_cwd.display()
            ));
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut s = Session::restored(
            id,
            key,
            spec,
            self.cwd.clone(),
            worktree,
            record,
            self.ui_tx.clone(),
        );
        for note in notices {
            s.entries.push(Entry::Notice(note));
        }
        let title = s.display_title();
        self.sessions.push(s);
        self.selected = self.sessions.len() - 1;
        self.scroll = 0;
        self.clear_search();
        self.clear_completions();
        self.sync_question_draft();
        self.persist(id);
        self.history_searching = false;
        self.mode = Mode::Normal;
        self.refresh_sidebar_recent();
        self.request_status_poll(false);
        self.set_message(format!("reopened {title}"));
    }
    fn open_picker(&mut self, isolated: bool) {
        let agents = agent::KNOWN
            .iter()
            .filter(|a| {
                !matches!(a.install, agent::Install::Manual(_))
                    || agent::install::locate(a).is_some()
            })
            .collect();
        self.open_picker_with(agents, isolated);
    }

    fn open_picker_with(&mut self, agents: Vec<&'static AgentSpec>, isolated: bool) {
        self.picker_isolated = isolated;
        self.picker = agents;
        self.picker_cursor = 0;
        if self.picker.len() == 1 {
            self.picker_status.clear();
            self.open_session(self.picker[0], isolated);
            return;
        }
        self.picker_status = self
            .picker
            .iter()
            .map(|a| agent::install::status(a))
            .collect();
        self.mode = Mode::Picker;
    }

    fn handle_picker(&mut self, key: KeyEvent) {
        let n = self.picker.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Normal,
            KeyCode::Char('j') | KeyCode::Down if n > 0 => {
                self.picker_cursor = (self.picker_cursor + 1) % n
            }
            KeyCode::Char('k') | KeyCode::Up if n > 0 => {
                self.picker_cursor = (self.picker_cursor + n - 1) % n
            }
            KeyCode::Enter => self.pick(self.picker_cursor),
            KeyCode::Char(c) => {
                if let Some(i) = c.to_digit(10).and_then(|d| (d as usize).checked_sub(1)) {
                    self.pick(i);
                }
            }
            _ => {}
        }
    }

    fn pick(&mut self, i: usize) {
        if let Some(spec) = self.picker.get(i).copied() {
            self.open_session(spec, self.picker_isolated);
        }
    }

    /// Close every session (used on quit). Returns how many `Closed`
    /// notices to expect on the message channel.
    pub fn close_all(&mut self) -> usize {
        let n = self.sessions.len();
        // Save everything first: records are what `restore` reopens.
        for i in 0..n {
            self.persist(self.sessions[i].id);
        }
        for s in self.sessions.drain(..) {
            s.close(self.ui_tx.clone());
        }
        n
    }

    fn close_selected(&mut self) {
        if self.selected >= self.sessions.len() {
            return;
        }
        let s = self.sessions.remove(self.selected);
        self.trace_overrides.retain(|(sid, _)| *sid != s.id);
        self.trace_toggles.borrow_mut().clear();
        if s.has_content() {
            let _ = self.store.save(&s.key, &s.record_closed(&self.cwd));
        } else {
            self.store.remove(&s.key);
        }
        self.selected = self
            .selected
            .saturating_sub(1)
            .min(self.sessions.len().saturating_sub(1));
        if let Some(cur) = self.sessions.get_mut(self.selected) {
            cur.attention = false;
        }
        self.scroll = 0;
        self.clear_search();
        self.clear_completions();
        self.sync_question_draft();
        if self.sessions.is_empty() {
            self.mode = Mode::Normal;
        }
        self.refresh_sidebar_recent();
        self.request_status_poll(false);
        self.set_message(format!("closing {}…", s.display_title()));
        s.close(self.ui_tx.clone());
    }

    fn select(&mut self, delta: isize) {
        let n = self.sessions.len();
        if n == 0 {
            return;
        }
        let next = (self.selected as isize + delta).rem_euclid(n as isize) as usize;
        let changed = next != self.selected;
        self.selected = next;
        self.sessions[self.selected].attention = false;
        if self.sessions[self.selected].worktree.is_some() {
            self.sessions[self.selected].refresh_worktree_state();
        }
        if changed {
            self.clear_search();
            self.clear_completions();
            self.sync_question_draft();
        }
        self.scroll = 0;
    }
}

/// Extract a concise single-line preview from a saved session's transcript:
/// the first non-empty user prompt, falling back to the first agent reply.
fn record_preview(entries: &[Entry]) -> String {
    let first = entries
        .iter()
        .find_map(|e| match e {
            Entry::User(t) if !t.trim().is_empty() => Some(t.as_str()),
            _ => None,
        })
        .or_else(|| {
            entries.iter().find_map(|e| match e {
                Entry::Agent(t) if !t.trim().is_empty() => Some(t.as_str()),
                _ => None,
            })
        })
        .unwrap_or("");
    first.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn history_matches(item: &HistoryEntry, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let rec = &item.record;
    let agent_name = agent::find(&rec.agent).map_or(rec.agent.as_str(), |a| a.name);
    let cwd = rec.cwd.to_string_lossy();
    let branch = rec.worktree.as_ref().map_or("", |w| w.branch.as_str());
    tokens.iter().all(|tok| {
        rec.task
            .as_deref()
            .is_some_and(|t| t.to_lowercase().contains(tok))
            || rec
                .label
                .as_deref()
                .is_some_and(|l| l.to_lowercase().contains(tok))
            || rec.agent.to_lowercase().contains(tok)
            || agent_name.to_lowercase().contains(tok)
            || cwd.to_lowercase().contains(tok)
            || branch.to_lowercase().contains(tok)
            || item.preview.to_lowercase().contains(tok)
            || rec.entries.iter().any(|e| match e {
                Entry::User(t) | Entry::Agent(t) => t.to_lowercase().contains(tok),
                Entry::Subagent {
                    title, description, ..
                } => {
                    title.to_lowercase().contains(tok)
                        || description
                            .as_deref()
                            .is_some_and(|d| d.to_lowercase().contains(tok))
                }
                _ => false,
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::acp::{PermissionOption, PermissionRequest};
    use crate::session::UiMsg;
    use std::sync::mpsc;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn app_with_session() -> (App, std::sync::mpsc::Receiver<Option<String>>) {
        let (tx, _rx) = mpsc::channel();
        let store = Store::new(tempfile::tempdir().unwrap().keep());
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."), store, tx);
        let (s, perm_rx) = Session::detached(0, agent::find("claude").unwrap());
        app.sessions.push(s);
        app.sessions[0].status = Status::Idle;
        (app, perm_rx)
    }

    #[test]
    fn shift_enter_inserts_newline() {
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char('i')));
        app.handle_key(key(KeyCode::Char('a')));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(app.input.text(), "a\nb");
        assert_eq!(app.sessions[0].status, Status::Idle);
    }

    #[test]
    fn small_paste_is_inserted_verbatim() {
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char('i')));
        app.handle_paste("a\r\nb\tc");
        assert_eq!(app.input.text(), "a\nb    c");
        assert_eq!(app.sessions[0].status, Status::Idle);
    }

    #[test]
    fn large_paste_collapses_and_expands_on_send() {
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char('i')));
        app.handle_key(key(KeyCode::Char('x')));
        let big = "1\n2\n3\n4\n5";
        app.handle_paste(big);
        assert_eq!(app.input.text(), "x[Pasted text #1 +5 lines]");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.input.is_empty());
        assert_eq!(app.sessions[0].status, Status::Running);
        let sent = format!("x{big}");
        assert!(app.sessions[0]
            .entries
            .iter()
            .any(|e| matches!(e, Entry::User(t) if *t == sent)));
    }

    #[test]
    fn paste_ignored_outside_insert_mode() {
        let (mut app, _) = app_with_session();
        app.handle_paste("hello");
        assert!(app.input.is_empty());
    }

    #[test]
    fn typing_and_sending_a_prompt() {
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(app.mode, Mode::Insert);
        for c in "hi".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.input.is_empty());
        assert_eq!(app.sessions[0].status, Status::Running);
    }

    #[test]
    fn permission_takes_over_keyboard() {
        let (mut app, perm_rx) = app_with_session();
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Permission(PermissionRequest {
                tool_call_id: "c".into(),
                title: Some("rm -rf".into()),
                options: vec![
                    PermissionOption {
                        id: "ok".into(),
                        name: "Allow".into(),
                        kind: "allow_once".into(),
                    },
                    PermissionOption {
                        id: "no".into(),
                        name: "Reject".into(),
                        kind: "reject_once".into(),
                    },
                ],
                ..Default::default()
            }),
        });
        // 'q' must not quit while a permission is pending.
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.should_quit);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(perm_rx.try_recv().unwrap(), Some("no".into()));
    }

    #[test]
    fn permission_shortcuts_a_r_digits_and_cancel() {
        let (mut app, perm_rx) = app_with_session();
        let req_all = || PermissionRequest {
            tool_call_id: "c".into(),
            title: Some("Edit file".into()),
            options: vec![
                PermissionOption {
                    id: "always".into(),
                    name: "Always allow".into(),
                    kind: "allow_always".into(),
                },
                PermissionOption {
                    id: "once".into(),
                    name: "Allow once".into(),
                    kind: "allow_once".into(),
                },
                PermissionOption {
                    id: "rej_always".into(),
                    name: "Always reject".into(),
                    kind: "reject_always".into(),
                },
                PermissionOption {
                    id: "rej_once".into(),
                    name: "Reject once".into(),
                    kind: "reject_once".into(),
                },
            ],
            ..Default::default()
        };

        // `a` prefers allow_once over allow_always.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Permission(req_all()),
        });
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(perm_rx.try_recv().unwrap(), Some("once".into()));

        // `r` prefers reject_once over reject_always.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Permission(req_all()),
        });
        app.handle_key(key(KeyCode::Char('r')));
        assert_eq!(perm_rx.try_recv().unwrap(), Some("rej_once".into()));

        // `1-9` still chooses by index.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Permission(req_all()),
        });
        app.handle_key(key(KeyCode::Char('1')));
        assert_eq!(perm_rx.try_recv().unwrap(), Some("always".into()));

        // `a` falls back to allow_always when allow_once is absent.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Permission(PermissionRequest {
                tool_call_id: "c2".into(),
                options: vec![PermissionOption {
                    id: "always".into(),
                    name: "Always allow".into(),
                    kind: "allow_always".into(),
                }],
                ..Default::default()
            }),
        });
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(perm_rx.try_recv().unwrap(), Some("always".into()));

        // `r` cancels the turn (None) when no reject option is offered.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Permission(PermissionRequest {
                tool_call_id: "c3".into(),
                options: vec![PermissionOption {
                    id: "once".into(),
                    name: "Allow once".into(),
                    kind: "allow_once".into(),
                }],
                ..Default::default()
            }),
        });
        app.handle_key(key(KeyCode::Char('r')));
        assert_eq!(perm_rx.try_recv().unwrap(), None);
    }

    #[test]
    fn closed_notice_sets_status_message() {
        let (mut app, _) = app_with_session();
        app.handle_msg(Msg {
            session: 7,
            body: UiMsg::Closed(crate::session::ClosedSession {
                name: "Claude Code".into(),
                key: String::new(),
                message: "done".into(),
                kept_worktree: None,
                worktree_removed: false,
            }),
        });
        assert_eq!(app.message(), Some("done"));
    }

    #[test]
    fn q_quits_from_normal_mode() {
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn q_asks_before_quitting_a_running_turn() {
        let (mut app, _) = app_with_session();
        app.sessions[0].status = Status::Running;
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.confirm, Some(Confirm::Quit));
        app.handle_key(key(KeyCode::Char('n')));
        assert!(!app.should_quit && app.confirm.is_none());
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.should_quit);
    }

    #[test]
    fn d_confirms_when_session_has_history() {
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.sessions.len(), 0);

        let (mut app, _) = app_with_session();
        app.sessions[0]
            .entries
            .push(crate::session::Entry::Agent("x".into()));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.confirm, Some(Confirm::CloseSession));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.sessions.len(), 0);
    }

    #[test]
    fn transcripts_persist_and_closing_forgets_them() {
        let (mut app, _) = app_with_session();
        app.sessions[0].key = "k".into();
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Event(crate::agent::acp::Event::AgentText("hi".into())),
        });
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::TurnDone(crate::agent::acp::StopReason::EndTurn),
        });
        let saved = app.store.load(app.cwd());
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].1.entries, vec![Entry::Agent("hi".into())]);

        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('y')));
        let after_close = app.store.load(app.cwd());
        assert_eq!(after_close.len(), 1);
        assert!(after_close[0].1.closed);
    }

    fn click(col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn dragging_over_the_transcript_selects_and_queues_a_copy() {
        let (mut app, _) = app_with_session();
        *app.transcript_text.borrow_mut() = vec!["hello world".into(), "second".into()];
        app.max_scroll.set(0);
        let area = Rect::new(0, 0, 80, 30);
        let mouse = |kind, col, row| MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        };
        // The transcript starts below the 1-row header.
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 1), area);
        app.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 2, 2), area);
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 2, 2), area);
        assert_eq!(app.pending_copy.as_deref(), Some("world\nsec"));
        app.handle_key(key(KeyCode::Char('x')));
        assert!(app.selection.is_none());
    }

    #[test]
    fn switcher_picks_a_session_and_mouse_scrolls() {
        let area = Rect::new(0, 0, 100, 30);
        let (mut app, _) = app_with_session();
        let (s, _) = Session::detached(1, agent::find("antigravity").unwrap());
        app.sessions.push(s);
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.mode, Mode::Switcher);
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!((app.mode, app.selected), (Mode::Normal, 1));
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!((app.mode, app.selected), (Mode::Normal, 1));
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('1')));
        assert_eq!(app.selected, 0);

        let wheel = |kind| MouseEvent {
            kind,
            column: 50,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(wheel(MouseEventKind::ScrollUp), area);
        assert_eq!(app.scroll, 3);
        app.handle_mouse(wheel(MouseEventKind::ScrollDown), area);
        assert_eq!(app.scroll, 0);

        app.handle_mouse(click(50, 28), area); // prompt box
        assert_eq!(app.mode, Mode::Insert);
    }

    #[test]
    fn model_picker_selects_between_turns() {
        use crate::agent::acp::{ModelInfo, ModelState};
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('M')));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.message().is_some());

        app.sessions[0].models = ModelState {
            current: Some("b".into()),
            available: vec![
                ModelInfo {
                    id: "a".into(),
                    name: "A".into(),
                },
                ModelInfo {
                    id: "b".into(),
                    name: "B".into(),
                },
            ],
            ..Default::default()
        };
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('M')));
        assert_eq!(app.mode, Mode::Model);
        assert_eq!(app.model_cursor, 1, "starts on the current model");
        app.handle_key(key(KeyCode::Char('k')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn model_picker_groups_orchestrator_filters_and_cycles_fields() {
        use crate::agent::acp::{
            EffortInfo, EffortState, ExtraConfigOption, ModelInfo, ModelState, SelectOptionInfo,
        };
        let (mut app, _) = app_with_session();
        app.sessions[0].models = ModelState {
            current: Some("gemini-pro-orchestrator".into()),
            available: vec![
                ModelInfo {
                    id: "gemini-4-neon".into(),
                    name: "Gemini Neon".into(),
                },
                ModelInfo {
                    id: "gemini-pro-orchestrator-neon".into(),
                    name: "Orchestrator (Neon)".into(),
                },
                ModelInfo {
                    id: "gemini-pro-orchestrator".into(),
                    name: "Orchestrator (Carbon)".into(),
                },
                ModelInfo {
                    id: "claude-opus-5-5".into(),
                    name: "Claude Opus 5.5".into(),
                },
            ],
            ..Default::default()
        };
        app.sessions[0].effort = EffortState {
            current: Some("medium".into()),
            available: vec![
                EffortInfo {
                    id: "low".into(),
                    name: "Low".into(),
                    description: None,
                },
                EffortInfo {
                    id: "medium".into(),
                    name: "Medium".into(),
                    description: None,
                },
                EffortInfo {
                    id: "high".into(),
                    name: "High".into(),
                    description: None,
                },
            ],
            config_id: Some("thought_level".into()),
        };
        app.sessions[0].extra_config = vec![ExtraConfigOption {
            id: "executor".into(),
            name: "Executor".into(),
            category: None,
            current: Some("helium".into()),
            available: vec![
                SelectOptionInfo {
                    id: "helium".into(),
                    name: "Gemini Helium".into(),
                    description: None,
                },
                SelectOptionInfo {
                    id: "hydrogen".into(),
                    name: "Gemini Hydrogen".into(),
                    description: None,
                },
            ],
        }];

        app.open_models();
        assert_eq!(app.mode, Mode::Model);
        let rows = app.model_rows();
        assert_eq!(rows.len(), 3, "two Orchestrator variants collapse into one");
        assert_eq!(rows[1].label, "Orchestrator");
        assert!(rows[1].is_orchestrator);
        assert_eq!(rows[1].variants.len(), 2);
        assert_eq!(app.model_cursor, 1, "starts on grouped Orchestrator row");
        assert_eq!(
            app.model_variant_cursor, 1,
            "starts on current variant (Carbon)"
        );

        // Orchestrator row exposes List, Variant, ExtraConfig("executor"), and Effort.
        assert_eq!(
            app.model_fields(),
            vec![
                ModelField::List,
                ModelField::Variant,
                ModelField::ExtraConfig("executor".into()),
                ModelField::Effort,
            ]
        );

        // Tab to Variant and cycle Left to Neon.
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.model_focus, ModelField::Variant);
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.model_variant_cursor, 0);

        // Tab to ExtraConfig("executor") and cycle Right to Hydrogen.
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.model_focus, ModelField::ExtraConfig("executor".into()));
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.model_extra_cursors.get("executor").copied(), Some(1));

        // Tab to Effort slider and step Right to High (clamped at end).
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.model_focus, ModelField::Effort);
        app.handle_key(key(KeyCode::Right));
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.model_effort_cursor, Some(2));

        // `/` activates search and filters by variant name.
        app.handle_key(key(KeyCode::Char('/')));
        assert!(app.model_search_active);
        for c in "carbon".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let filtered = app.model_rows();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].label, "Orchestrator");

        // Esc clears search and exits search mode.
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.model_search_active);
        assert!(app.model_search.is_empty());
        assert_eq!(app.model_rows().len(), 3);
    }

    #[test]
    fn model_picker_left_right_defaults_to_effort_over_variant() {
        use crate::agent::acp::{EffortInfo, EffortState, ModelInfo, ModelState};
        let (mut app, _) = app_with_session();
        app.sessions[0].models = ModelState {
            current: Some("gemini-pro-orchestrator".into()),
            available: vec![
                ModelInfo {
                    id: "claude-opus".into(),
                    name: "Claude Opus".into(),
                },
                ModelInfo {
                    id: "gemini-pro-orchestrator-neon".into(),
                    name: "Orchestrator (Neon)".into(),
                },
                ModelInfo {
                    id: "gemini-pro-orchestrator".into(),
                    name: "Orchestrator (Carbon)".into(),
                },
            ],
            ..Default::default()
        };
        app.sessions[0].effort = EffortState {
            current: Some("medium".into()),
            available: vec![
                EffortInfo {
                    id: "low".into(),
                    name: "Low".into(),
                    description: None,
                },
                EffortInfo {
                    id: "medium".into(),
                    name: "Medium".into(),
                    description: None,
                },
                EffortInfo {
                    id: "high".into(),
                    name: "High".into(),
                    description: None,
                },
            ],
            config_id: Some("thought_level".into()),
        };

        app.open_models();
        assert_eq!(app.model_focus, ModelField::List);
        assert_eq!(app.model_cursor, 1, "starts on grouped Orchestrator row");
        assert_eq!(app.model_variant_cursor, 1);
        assert_eq!(app.model_effort_cursor, Some(1));

        // On Orchestrator with effort available, Left/Right adjusts Effort by default, not Variant.
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.model_effort_cursor, Some(2));
        assert_eq!(
            app.model_variant_cursor, 1,
            "orchestrator variant unchanged"
        );
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.model_effort_cursor, Some(1));

        // On a plain (non-Orchestrator) model row, Left/Right and h/l also adjust Effort directly.
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.model_cursor, 0);
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.model_effort_cursor, Some(0));
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.model_effort_cursor, Some(1));

        // In search mode, arrow Left/Right still adjust Effort while `h`/`l` type into search.
        app.handle_key(key(KeyCode::Char('/')));
        assert!(app.model_search_active);
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.model_effort_cursor, Some(2));
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.model_search, "l");
        app.handle_key(key(KeyCode::Esc));

        // When no effort options exist, Left/Right on an Orchestrator row falls back to Variant.
        app.sessions[0].effort = EffortState::default();
        app.open_models();
        assert_eq!(app.model_focus, ModelField::List);
        assert_eq!(app.model_cursor, 1);
        assert_eq!(app.model_variant_cursor, 1);
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.model_variant_cursor, 0);
    }

    #[test]
    fn slash_model_is_handled_locally() {
        use crate::agent::acp::{ModelInfo, ModelState};
        let (mut app, _) = app_with_session();
        app.sessions[0].models = ModelState {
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
        let say = |app: &mut App, t: &str| {
            app.mode = Mode::Insert;
            app.input.set_text(t);
            app.handle_key(key(KeyCode::Enter));
        };
        say(&mut app, "/model");
        assert_eq!(app.mode, Mode::Model);
        assert!(app.input.is_empty());
        assert!(app.sessions[0].entries.is_empty(), "not sent as a prompt");

        say(&mut app, "/model nope");
        assert!(app.message().unwrap().contains("Alpha, Beta"));
        assert_eq!(app.sessions[0].status, Status::Idle);

        say(&mut app, "/model beta");
        assert!(app.sessions[0].entries.is_empty());

        // Not the command: goes to the agent as a normal prompt.
        say(&mut app, "/models please");
        assert_eq!(app.sessions[0].status, Status::Running);
    }

    #[test]
    fn effort_picker_selects_between_turns() {
        use crate::agent::acp::{EffortInfo, EffortState};
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app
            .message()
            .unwrap()
            .contains("does not offer effort selection"));

        app.sessions[0].effort = EffortState {
            current: Some("high".into()),
            available: vec![
                EffortInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: None,
                },
                EffortInfo {
                    id: "medium".into(),
                    name: "Medium".into(),
                    description: None,
                },
                EffortInfo {
                    id: "high".into(),
                    name: "High".into(),
                    description: Some("Deeper reasoning".into()),
                },
            ],
            config_id: Some("effort".into()),
        };
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.mode, Mode::Effort);
        assert_eq!(app.effort_cursor, 2, "starts on the current effort level");
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.effort_cursor, 1);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);

        // Mid-turn effort change is refused with a notice.
        app.sessions[0].status = Status::Running;
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.message(), Some("change the effort level between turns"));
    }

    #[test]
    fn slash_effort_is_handled_locally() {
        use crate::agent::acp::{EffortInfo, EffortState};
        let (mut app, _) = app_with_session();
        app.sessions[0].effort = EffortState {
            current: Some("default".into()),
            available: vec![
                EffortInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: None,
                },
                EffortInfo {
                    id: "low".into(),
                    name: "Low".into(),
                    description: None,
                },
                EffortInfo {
                    id: "high".into(),
                    name: "High".into(),
                    description: None,
                },
            ],
            config_id: Some("effort".into()),
        };
        let say = |app: &mut App, t: &str| {
            app.mode = Mode::Insert;
            app.input.set_text(t);
            app.handle_key(key(KeyCode::Enter));
        };
        say(&mut app, "/effort");
        assert_eq!(app.mode, Mode::Effort);
        assert!(app.input.is_empty());
        assert!(app.sessions[0].entries.is_empty(), "not sent as a prompt");

        say(&mut app, "/effort nope");
        assert!(app.message().unwrap().contains("Default, Low, High"));
        assert_eq!(app.sessions[0].status, Status::Idle);

        say(&mut app, "/effort HIGH");
        assert!(app.sessions[0].entries.is_empty());

        // Not the command: goes to the agent as a normal prompt.
        say(&mut app, "/efforts please");
        assert_eq!(app.sessions[0].status, Status::Running);
    }

    #[test]
    fn session_mode_picker_and_shift_tab_cycle_between_turns() {
        use crate::agent::acp::{SessionModeInfo, SessionModeState};
        let (mut app, _) = app_with_session();
        // No modes advertised yet -> informative notice.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app
            .message()
            .unwrap()
            .contains("does not offer session modes"));

        app.sessions[0].modes = SessionModeState {
            current: Some("plan".into()),
            available: vec![
                SessionModeInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: Some("Ask before edits".into()),
                },
                SessionModeInfo {
                    id: "plan".into(),
                    name: "Plan Mode".into(),
                    description: Some("Read-only planning".into()),
                },
                SessionModeInfo {
                    id: "bypassPermissions".into(),
                    name: "Auto".into(),
                    description: None,
                },
            ],
            config_id: Some("mode".into()),
        };

        // Leader + o opens the mode picker positioned on the current mode.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(app.mode, Mode::SessionModes);
        assert_eq!(app.session_mode_cursor, 1, "starts on the current mode");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.session_mode_cursor, 2);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);

        // Shift+Tab (BackTab) cycles to the next mode in Normal and Insert modes.
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.message(), Some("mode: Auto"));
        app.mode = Mode::Insert;
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.message(), Some("mode: Auto"));

        // Mid-turn mode change is refused with a notice.
        app.sessions[0].status = Status::Running;
        app.mode = Mode::Normal;
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.message(), Some("change the mode between turns"));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.message(), Some("change the mode between turns"));
    }

    #[test]
    fn slash_mode_is_handled_locally() {
        use crate::agent::acp::{SessionModeInfo, SessionModeState};
        let (mut app, _) = app_with_session();
        app.sessions[0].modes = SessionModeState {
            current: Some("default".into()),
            available: vec![
                SessionModeInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: None,
                },
                SessionModeInfo {
                    id: "plan".into(),
                    name: "Plan Mode".into(),
                    description: None,
                },
                SessionModeInfo {
                    id: "bypassPermissions".into(),
                    name: "Auto".into(),
                    description: None,
                },
            ],
            config_id: Some("mode".into()),
        };
        let say = |app: &mut App, t: &str| {
            app.mode = Mode::Insert;
            app.input.set_text(t);
            app.handle_key(key(KeyCode::Enter));
        };
        say(&mut app, "/mode");
        assert_eq!(app.mode, Mode::SessionModes);
        assert!(app.input.is_empty());
        assert!(app.sessions[0].entries.is_empty(), "not sent as a prompt");

        say(&mut app, "/mode nope");
        assert!(app.message().unwrap().contains("Default, Plan Mode, Auto"));
        assert_eq!(app.sessions[0].status, Status::Idle);

        say(&mut app, "/mode AUTO");
        assert!(app.sessions[0].entries.is_empty());

        // Not the command: goes to the agent as a normal prompt.
        say(&mut app, "/modes please");
        assert_eq!(app.sessions[0].status, Status::Running);
    }

    #[test]
    fn m_toggles_mouse_capture() {
        let (mut app, _) = app_with_session();
        assert!(app.mouse);
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('m')));
        assert!(!app.mouse);
    }

    #[test]
    fn ctrl_o_and_leader_t_toggle_trace_and_clear_overrides() {
        let (mut app, _) = app_with_session();
        // Compact by default.
        assert!(!app.show_trace);
        assert!(!app.is_trace_expanded(0, 1));

        // Per-block override flips just that block.
        app.trace_overrides.insert((0, 1));
        assert!(app.is_trace_expanded(0, 1));
        assert!(!app.is_trace_expanded(0, 5));

        // leader + t expands globally and clears per-block overrides.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('t')));
        assert!(app.show_trace);
        assert!(app.trace_overrides.is_empty());
        assert!(app.is_trace_expanded(0, 1));
        assert!(app.is_trace_expanded(0, 5));
        assert_eq!(app.message(), Some("showing full thoughts & tool details"));

        // Ctrl-o toggles directly from Insert mode too.
        app.mode = Mode::Insert;
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(!app.show_trace);
        assert_eq!(
            app.message(),
            Some("compact view: thoughts & tools collapsed")
        );
        assert_eq!(app.mode, Mode::Insert);

        // Ctrl-a + t also works from Insert mode.
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('t')));
        assert!(app.show_trace);
        assert_eq!(app.mode, Mode::Insert);

        // Ctrl-o is ignored while a modal is open.
        app.mode = Mode::Help;
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(app.show_trace);
    }

    #[test]
    fn clicking_trace_toggle_row_flips_only_that_block() {
        let (mut app, _) = app_with_session();
        let area = Rect::new(0, 0, 80, 20);
        // Simulate a rendered transcript with a toggleable trace block on line 2 (entry 1).
        app.max_scroll.set(0);
        *app.transcript_text.borrow_mut() = vec![
            "  ▎ fix it".into(),
            "".into(),
            "  ▸ ✓ thought · 2 tools (read, edit)".into(),
            "".into(),
            "    Done.".into(),
        ];
        *app.trace_toggles.borrow_mut() = vec![(2, 1)];

        // Transcript starts at row 1 (header is 1 row), so content line 2 is terminal row 3.
        let click = |kind| MouseEvent {
            kind,
            column: 6,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), area);
        app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), area);
        assert!(app.is_trace_expanded(0, 1));
        assert!(!app.is_trace_expanded(0, 5));
        assert!(app.pending_copy.is_none());

        // Clicking the same row again collapses it back.
        app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), area);
        app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), area);
        assert!(!app.is_trace_expanded(0, 1));

        // Dragging across the row still selects & copies instead of toggling.
        app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), area);
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 18,
                row: 3,
                modifiers: KeyModifiers::NONE,
            },
            area,
        );
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 18,
                row: 3,
                modifiers: KeyModifiers::NONE,
            },
            area,
        );
        assert!(!app.is_trace_expanded(0, 1));
        assert!(app.pending_copy.is_some());
    }

    #[test]
    fn esc_in_normal_mode_does_not_cancel_the_turn() {
        let (mut app, _) = app_with_session();
        app.sessions[0].status = Status::Running;
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.sessions[0].status, Status::Running);
    }

    fn type_keys(app: &mut App, ks: &str) {
        for c in ks.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn vim_keys_edit_the_prompt_instead_of_closing_the_session() {
        let (mut app, _) = app_with_session();
        app.input.set_text("one\ntwo");
        app.sessions[0]
            .entries
            .push(crate::session::Entry::Agent("x".into()));
        type_keys(&mut app, "ddq");
        assert_eq!(app.input.text(), "one");
        assert!(app.confirm.is_none() && !app.should_quit);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn leader_runs_app_commands_from_both_modes() {
        let (mut app, _) = app_with_session();
        app.sessions[0]
            .entries
            .push(crate::session::Entry::Agent("x".into()));
        type_keys(&mut app, " d");
        assert_eq!(app.confirm, Some(Confirm::CloseSession));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.sessions.len(), 1);

        // From insert mode via Ctrl-A; the mode survives a command that
        // does not change it, and the next key types normally again.
        type_keys(&mut app, "i");
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.leader);
        type_keys(&mut app, "m");
        assert!(!app.mouse && !app.leader);
        assert_eq!(app.mode, Mode::Insert);
        type_keys(&mut app, "d");
        assert_eq!(app.input.text(), "d");
    }

    #[test]
    fn leader_hint_delays_until_tick_and_clears_on_command_or_cancel() {
        let (mut app, _) = app_with_session();

        // Entering leader mode does not flash the popup immediately.
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(app.leader);
        assert!(!app.leader_hint);
        app.tick();
        assert!(!app.leader_hint);

        // Once the delay elapses, tick reveals the which-key popup.
        app.leader_due = Instant::now().checked_sub(Duration::from_millis(1));
        app.tick();
        assert!(app.leader);
        assert!(app.leader_hint);

        // Pressing a command key runs the command and dismisses the popup.
        app.handle_key(key(KeyCode::Char('m')));
        assert!(!app.leader);
        assert!(!app.leader_hint);
        assert!(!app.mouse);

        // Esc cancels leader + popup cleanly.
        app.handle_key(key(KeyCode::Char(' ')));
        app.leader_due = Instant::now().checked_sub(Duration::from_millis(1));
        app.tick();
        assert!(app.leader_hint);
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.leader && !app.leader_hint);
    }

    #[test]
    fn normal_mode_edits_then_returns_to_insert() {
        let (mut app, _) = app_with_session();
        type_keys(&mut app, "ihello world");
        app.handle_key(key(KeyCode::Esc));
        type_keys(&mut app, "bcwthere");
        assert_eq!(app.mode, Mode::Insert);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.input.text(), "hello there");
        type_keys(&mut app, "u");
        assert_eq!(app.input.text(), "hello world");
    }

    #[test]
    fn app_keys_are_direct_without_sessions() {
        let (tx, _rx) = mpsc::channel();
        let store = Store::new(tempfile::tempdir().unwrap().keep());
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."), store, tx);
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_d_quits_from_any_mode() {
        let (mut app, _) = app_with_session();
        app.mode = Mode::Insert;
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_u_and_ctrl_d_scroll_half_page_in_normal_mode() {
        let (mut app, _) = app_with_session();
        app.max_scroll.set(30);
        // Default transcript_height is 20 -> half-page step is 10.
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        app.handle_key(ctrl('u'));
        assert_eq!(app.scroll, 10);
        assert!(!app.should_quit);
        app.handle_key(ctrl('u'));
        assert_eq!(app.scroll, 20);
        app.handle_key(ctrl('d'));
        assert_eq!(app.scroll, 10);
        assert!(!app.should_quit);
        app.handle_key(ctrl('d'));
        assert_eq!(app.scroll, 0);
        assert!(!app.should_quit);

        // Custom viewport height scales the step and floors at 1.
        app.transcript_height.set(12);
        app.handle_key(ctrl('u'));
        assert_eq!(app.scroll, 6);
        app.transcript_height.set(1);
        app.handle_key(ctrl('u'));
        assert_eq!(app.scroll, 7);

        // Leader + Ctrl-u / Ctrl-d also scroll half-page from Insert mode.
        app.transcript_height.set(10);
        app.mode = Mode::Insert;
        app.handle_key(ctrl('a'));
        app.handle_key(ctrl('u'));
        assert_eq!(app.scroll, 12);
        assert_eq!(app.mode, Mode::Insert);
        app.handle_key(ctrl('a'));
        app.handle_key(ctrl('d'));
        assert_eq!(app.scroll, 7);
        assert!(!app.should_quit);
    }

    #[test]
    fn ctrl_d_quits_when_not_scrolling_transcript() {
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);

        // No sessions open.
        let (tx, _rx) = mpsc::channel();
        let store = Store::new(tempfile::tempdir().unwrap().keep());
        let mut empty = App::new(PathBuf::from("."), PathBuf::from("."), store, tx);
        empty.handle_key(ctrl_d);
        assert!(empty.should_quit);

        // Confirm modal open.
        let (mut app, _) = app_with_session();
        app.confirm = Some(Confirm::Quit);
        app.handle_key(ctrl_d);
        assert!(app.should_quit);

        // Permission modal open.
        let (mut app, _) = app_with_session();
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Permission(PermissionRequest {
                tool_call_id: "c".into(),
                title: Some("run".into()),
                options: vec![],
                ..Default::default()
            }),
        });
        app.handle_key(ctrl_d);
        assert!(app.should_quit);

        // Search mode.
        let (mut app, _) = app_with_session();
        app.mode = Mode::Search;
        app.handle_key(ctrl_d);
        assert!(app.should_quit);
    }

    #[test]
    fn search_finds_case_insensitive_matches_cycles_and_clears() {
        let (mut app, _) = app_with_session();
        let mut lines: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        lines[2] = "  ▎ Fix the BUG".into();
        lines[14] = "    bug again".into();
        lines[27] = "    another Bug".into();
        *app.transcript_text.borrow_mut() = lines;
        app.transcript_height.set(10);
        app.max_scroll.set(20);

        // `/` enters search mode and searches live.
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, Mode::Search);
        type_keys(&mut app, "bug");
        assert_eq!(app.search_query, "bug");
        assert_eq!(app.search_matches, vec![2, 14, 27]);
        assert_eq!(app.search_current, Some(0));
        // Line 2 is visible: from_top = 20 - scroll <= 2 < from_top + 10.
        let from_top = 20 - app.scroll as usize;
        assert!((from_top..from_top + 10).contains(&2));

        // Backspace & Ctrl-u edit the query live.
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.search_query, "bu");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(app.search_query.is_empty());
        assert!(app.search_matches.is_empty());
        assert_eq!(app.search_current, None);

        // Enter confirms and returns to Normal while keeping highlights active.
        type_keys(&mut app, "BUG");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.search_query, "BUG");
        assert_eq!(app.search_current, Some(0));

        // n / N step forward and backward with wrap-around and scroll into view.
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.search_current, Some(1));
        let from_top = 20 - app.scroll as usize;
        assert!((from_top..from_top + 10).contains(&14));

        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.search_current, Some(2));
        let from_top = 20 - app.scroll as usize;
        assert!((from_top..from_top + 10).contains(&27));

        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.search_current, Some(0));

        app.handle_key(key(KeyCode::Char('N')));
        assert_eq!(app.search_current, Some(2));

        // Pending operator + Esc cancels the operator without clearing search.
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.input.pending(), "d");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.input.pending().is_empty());
        assert_eq!(app.search_query, "BUG");

        // Esc with no pending operator clears the active search.
        app.handle_key(key(KeyCode::Esc));
        assert!(app.search_query.is_empty());
        assert!(app.search_matches.is_empty());
        assert_eq!(app.search_current, None);
    }

    #[test]
    fn search_esc_clears_leader_opens_and_session_switch_clears() {
        let (mut app, _) = app_with_session();
        let (s1, _) = Session::detached(1, agent::find("antigravity").unwrap());
        app.sessions.push(s1);
        *app.transcript_text.borrow_mut() = vec!["alpha".into(), "beta".into()];

        // Leader + / opens search from Insert mode as well.
        app.mode = Mode::Insert;
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, Mode::Search);
        type_keys(&mut app, "alpha");
        assert_eq!(app.search_matches, vec![0]);

        // Esc inside Search mode clears and returns to Normal.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.search_query.is_empty());
        assert!(app.search_matches.is_empty());

        // Switching sessions clears an active search.
        app.handle_key(key(KeyCode::Char('/')));
        type_keys(&mut app, "beta");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.search_query, "beta");
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected, 1);
        assert!(app.search_query.is_empty());
        assert!(app.search_matches.is_empty());
        assert_eq!(app.search_current, None);
    }

    #[test]
    fn default_agent_uses_previous_convo_and_survives_close() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/repo-a"),
            PathBuf::from("."),
            store.clone(),
            tx,
        );

        // No prior conversation: falls back to agent::default_agent().
        assert_eq!(
            app.default_agent().map(|s| s.id),
            agent::default_agent().map(|s| s.id)
        );

        // Sending a prompt in an Antigravity session records it as the default.
        let (mut s0, _) = Session::detached(0, agent::find("claude").unwrap());
        s0.status = Status::Idle;
        let (mut s1, _) = Session::detached(1, agent::find("antigravity").unwrap());
        s1.status = Status::Idle;
        app.sessions.push(s0);
        app.sessions.push(s1);
        app.selected = 1;
        app.mode = Mode::Insert;
        app.input.set_text("hello");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.default_agent().map(|s| s.id), Some("antigravity"));

        // Closing the session deletes its transcript, but keeps the last agent.
        app.mode = Mode::Normal;
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.default_agent().map(|s| s.id), Some("antigravity"));

        // A fresh App in another directory still defaults to Antigravity.
        let (tx2, _rx2) = mpsc::channel();
        let app2 = App::new(
            PathBuf::from("/repo-b"),
            PathBuf::from("."),
            store.clone(),
            tx2,
        );
        assert_eq!(app2.default_agent().map(|s| s.id), Some("antigravity"));

        // Unknown / removed agent ids fall back to agent::default_agent().
        store.save_last_agent("removed-agent").unwrap();
        assert_eq!(
            app2.default_agent().map(|s| s.id),
            agent::default_agent().map(|s| s.id)
        );
    }

    #[test]
    fn default_agent_picks_up_existing_session_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        store
            .save(
                "100-codex",
                &crate::store::Record {
                    agent: "codex".into(),
                    cwd: PathBuf::from("/earlier"),
                    worktree: None,
                    entries: vec![Entry::User("hi".into())],
                    model: None,
                    effort: None,
                    mode: None,
                    label: None,
                    session_id: None,
                    task: None,
                    closed: false,
                    updated_at: None,
                    pr: None,
                },
            )
            .unwrap();
        let (tx, _rx) = mpsc::channel();
        let app = App::new(PathBuf::from("/now"), PathBuf::from("."), store, tx);
        assert_eq!(app.default_agent().map(|s| s.id), Some("codex"));
    }

    #[test]
    fn i_and_enter_open_picker_when_no_sessions() {
        for k in [KeyCode::Char('i'), KeyCode::Enter] {
            let (tx, _rx) = mpsc::channel();
            let store = Store::new(tempfile::tempdir().unwrap().keep());
            let mut app = App::new(PathBuf::from("."), PathBuf::from("."), store, tx);
            app.handle_key(key(k));
            assert_eq!(app.mode, Mode::Picker, "key {k:?} should open picker");
            assert!(!app.picker_isolated);
            assert!(!app.picker.is_empty());
        }
    }

    #[test]
    fn single_agent_picker_spawns_directly_without_modal() {
        static ONLY: agent::AgentSpec = agent::AgentSpec {
            id: "fake",
            name: "Fake",
            bin: "nonexistent-mijote-test-agent",
            args: &[],
            install: agent::Install::None,
            note: "test only",
        };
        static OTHER: agent::AgentSpec = agent::AgentSpec {
            id: "fake2",
            name: "Fake 2",
            bin: "nonexistent-mijote-test-agent-2",
            args: &[],
            install: agent::Install::None,
            note: "test only",
        };
        let (tx, _rx) = mpsc::channel();
        let store = Store::new(tempfile::tempdir().unwrap().keep());
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."), store, tx);
        app.open_picker_with(vec![&ONLY], false);
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].spec.id, "fake");
        assert!(app.sessions[0].worktree.is_none());

        let (tx2, _rx2) = mpsc::channel();
        let store2 = Store::new(tempfile::tempdir().unwrap().keep());
        let mut app2 = App::new(PathBuf::from("."), PathBuf::from("."), store2, tx2);
        app2.open_picker_with(vec![&ONLY, &OTHER], true);
        assert_eq!(app2.mode, Mode::Picker);
        assert!(app2.picker_isolated);
        assert!(app2.sessions.is_empty());
        assert_eq!(app2.picker_status.len(), 2);
    }

    #[test]
    fn closing_last_session_from_insert_allows_reopening_picker() {
        let (mut app, _) = app_with_session();
        app.mode = Mode::Insert;
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('d')));
        assert!(app.sessions.is_empty());
        assert_eq!(app.mode, Mode::Normal);
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(app.mode, Mode::Picker);
    }

    #[test]
    fn notices_persist_across_keys_until_ttl_expires() {
        let (mut app, _) = app_with_session();
        app.set_message("mouse off");
        assert_eq!(app.message(), Some("mouse off"));

        // Subsequent key presses and pastes must not clear an active notice.
        app.handle_key(key(KeyCode::Char('i')));
        app.handle_key(key(KeyCode::Char('a')));
        app.handle_paste("bc");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.message(), Some("mouse off"));

        // A newer notice replaces the current one.
        app.set_message("copied selection");
        assert_eq!(app.message(), Some("copied selection"));

        // Once expired, message() returns None and tick() clears storage.
        app.notice.as_mut().unwrap().expires_at = Instant::now();
        assert_eq!(app.message(), None);
        app.tick();
        assert!(app.notice.is_none());
    }

    #[test]
    fn help_overlay_opens_and_closes() {
        // Empty sessions: `?` directly opens help.
        let (tx, _rx) = mpsc::channel();
        let store = Store::new(tempfile::tempdir().unwrap().keep());
        let mut empty = App::new(PathBuf::from("."), PathBuf::from("."), store, tx);
        empty.handle_key(key(KeyCode::Char('?')));
        assert_eq!(empty.mode, Mode::Help);
        empty.handle_key(key(KeyCode::Esc));
        assert_eq!(empty.mode, Mode::Normal);

        // With an open session: `?` in normal mode opens help, `q` closes it.
        let (mut app, _) = app_with_session();
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.mode, Mode::Help);
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.mode, Mode::Normal);

        // Leader + `?` from normal mode opens help, `?` closes it.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.mode, Mode::Help);
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.mode, Mode::Normal);

        // Leader (Ctrl-A) + `?` from insert mode opens help.
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(app.mode, Mode::Insert);
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.mode, Mode::Help);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);

        // Pending vim replace (`r?`) still edits the prompt instead of opening help.
        app.input.set_text("a");
        app.input.normal('0');
        app.handle_key(key(KeyCode::Char('r')));
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.input.text(), "?");
    }

    #[test]
    fn leader_r_renames_session_persists_and_clears_when_empty() {
        let (mut app, _) = app_with_session();
        app.sessions[0].key = "k-rename".into();
        app.sessions[0].entries.push(Entry::User("hi".into()));

        // Open rename via leader + r, type a label, fix a typo, save.
        type_keys(&mut app, " r");
        assert_eq!(app.mode, Mode::Rename);
        assert_eq!(app.rename_target, 0);
        type_keys(&mut app, "fix-retryx");
        app.handle_key(key(KeyCode::Backspace));
        app.handle_key(key(KeyCode::Enter));

        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.sessions[0].label.as_deref(), Some("fix-retry"));
        let saved = app.store.load(app.cwd());
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].1.label.as_deref(), Some("fix-retry"));

        // Opening again pre-fills the existing label; Esc cancels changes.
        type_keys(&mut app, " r");
        assert_eq!(app.rename_buf, "fix-retry");
        type_keys(&mut app, "-extra");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.sessions[0].label.as_deref(), Some("fix-retry"));

        // Ctrl-u clears the buffer; Enter with empty string clears the label.
        type_keys(&mut app, " r");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(app.rename_buf.is_empty());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.sessions[0].label, None);
        let saved = app.store.load(app.cwd());
        assert_eq!(saved[0].1.label, None);
    }

    #[test]
    fn switcher_r_renames_highlighted_background_session() {
        let (mut app, _) = app_with_session();
        let (s1, _) = Session::detached(1, agent::find("claude").unwrap());
        app.sessions.push(s1);
        assert_eq!(app.selected, 0);

        // Open switcher, highlight session 1, press r, rename it.
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, Mode::Switcher);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.switcher_cursor, 1);
        app.handle_key(key(KeyCode::Char('r')));
        assert_eq!(app.mode, Mode::Rename);
        assert_eq!(app.rename_target, 1);
        type_keys(&mut app, "  bg-task  ");
        app.handle_key(key(KeyCode::Enter));

        assert_eq!(app.mode, Mode::Switcher);
        assert_eq!(app.selected, 0);
        assert_eq!(app.sessions[0].label, None);
        assert_eq!(app.sessions[1].label.as_deref(), Some("bg-task"));
    }

    #[test]
    fn background_turn_done_and_permission_set_attention_and_bell() {
        let (mut app, _) = app_with_session();
        let (mut s1, _) = Session::detached(1, agent::find("claude").unwrap());
        s1.status = Status::Running;
        app.sessions.push(s1);
        app.selected = 0;

        // Foreground TurnDone does not set attention or ring the bell.
        app.sessions[0].status = Status::Running;
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::TurnDone(crate::agent::acp::StopReason::EndTurn),
        });
        assert!(!app.sessions[0].attention);
        assert!(!app.pending_bell);

        // Background TurnDone sets attention on session 1 and pending_bell.
        app.handle_msg(Msg {
            session: 1,
            body: UiMsg::TurnDone(crate::agent::acp::StopReason::EndTurn),
        });
        assert!(app.sessions[1].attention);
        assert!(app.pending_bell);
        app.pending_bell = false;

        // Switching to session 1 via switcher clears its attention.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(app.selected, 1);
        assert!(!app.sessions[1].attention);

        // Background Permission on session 0 sets AwaitingPermission and rings bell.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Permission(PermissionRequest {
                tool_call_id: "c1".into(),
                title: Some("run tests".into()),
                options: vec![PermissionOption {
                    id: "ok".into(),
                    name: "Allow".into(),
                    kind: "allow_once".into(),
                }],
                ..Default::default()
            }),
        });
        assert_eq!(app.sessions[0].status, Status::AwaitingPermission);
        assert!(app.pending_bell);

        // Background TurnDone on session 0 cleared when switching via leader+j.
        app.pending_bell = false;
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::TurnDone(crate::agent::acp::StopReason::EndTurn),
        });
        assert!(app.sessions[0].attention);
        assert!(app.pending_bell);
        type_keys(&mut app, " j");
        assert_eq!(app.selected, 0);
        assert!(!app.sessions[0].attention);
    }

    #[test]
    fn opening_picker_caches_status_for_every_agent() {
        let (tx, _rx) = mpsc::channel();
        let store = Store::new(tempfile::tempdir().unwrap().keep());
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."), store, tx);
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.mode, Mode::Picker);
        assert!(!app.picker.is_empty());
        assert_eq!(app.picker_status.len(), app.picker.len());
    }

    #[test]
    fn at_mention_popup_filters_selects_accepts_and_dismisses() {
        let work = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(work.path().join("src")).unwrap();
        std::fs::write(work.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(work.path().join("src/app.rs"), "").unwrap();
        std::fs::write(work.path().join("Cargo.toml"), "").unwrap();

        let (tx, _rx) = mpsc::channel();
        let store = Store::new(tempfile::tempdir().unwrap().keep());
        let mut app = App::new(
            work.path().to_path_buf(),
            work.path().to_path_buf(),
            store,
            tx,
        );
        let (mut s, _) = Session::detached(0, agent::find("claude").unwrap());
        s.status = Status::Idle;
        app.sessions.push(s);
        app.mode = Mode::Insert;

        type_keys(&mut app, "check @ma");
        let popup = app.mention.as_ref().expect("mention popup should be open");
        assert_eq!(popup.query, "ma");
        assert_eq!(popup.matches[0].path, "src/main.rs");

        // Tab accepts the selected match and inserts a trailing space.
        app.handle_key(key(KeyCode::Tab));
        assert!(app.mention.is_none());
        assert_eq!(app.input.text(), "check @src/main.rs ");

        // Typing `@` again opens the popup; Down moves selection; Esc closes popup
        // while staying in Insert mode, and a second Esc returns to Normal mode.
        type_keys(&mut app, "@");
        let popup = app.mention.as_ref().unwrap();
        assert!(popup.matches.len() >= 2);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.mention.as_ref().unwrap().cursor, 1);

        app.handle_key(key(KeyCode::Esc));
        assert!(app.mention.is_none());
        assert_eq!(app.mode, Mode::Insert);

        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn question_modal_handles_select_multi_custom_validation_decline_and_cancel() {
        use crate::agent::acp::{QuestionField, QuestionOption};

        let (tx, _rx) = mpsc::channel();
        let store = Store::new(tempfile::tempdir().unwrap().keep());
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."), store, tx);
        let (s, _, q_rx) = Session::detached_with_questions(0, agent::find("claude").unwrap());
        app.sessions.push(s);

        let req = ElicitationRequest {
            session_id: None,
            message: "Configure backend".into(),
            fields: vec![
                QuestionField {
                    key: "question_0".into(),
                    title: Some("Database".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::SingleSelect {
                        options: vec![
                            QuestionOption {
                                value: "SQLite".into(),
                                label: "SQLite".into(),
                                description: Some("Local".into()),
                            },
                            QuestionOption {
                                value: "Postgres".into(),
                                label: "Postgres".into(),
                                description: Some("Server".into()),
                            },
                        ],
                        default: None,
                    },
                },
                QuestionField {
                    key: "question_0_custom".into(),
                    title: Some("Other".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::Text { default: None },
                },
                QuestionField {
                    key: "question_1".into(),
                    title: Some("Features".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::MultiSelect {
                        options: vec![
                            QuestionOption {
                                value: "TLS".into(),
                                label: "TLS".into(),
                                description: None,
                            },
                            QuestionOption {
                                value: "Metrics".into(),
                                label: "Metrics".into(),
                                description: None,
                            },
                        ],
                        default: vec![],
                    },
                },
                QuestionField {
                    key: "question_1_custom".into(),
                    title: Some("Other".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::Text { default: None },
                },
            ],
        };

        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(req.clone()),
        });
        assert_eq!(app.sessions[0].status, Status::AwaitingQuestion);
        assert_eq!(app.question_draft.as_ref().unwrap().items.len(), 2);

        // Pick Postgres (`2`), Tab jumps directly to Features (skipping folded Other),
        // toggle both presets, jump to inline Other (`3`) and add a custom feature, Enter submits.
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('3')));
        type_keys(&mut app, "dark mode jkd");
        app.handle_key(key(KeyCode::Enter));

        match q_rx.try_recv().unwrap() {
            ElicitationResponse::Accept(map) => {
                assert_eq!(map.get("question_0"), Some(&serde_json::json!("Postgres")));
                assert!(!map.contains_key("question_0_custom"));
                assert_eq!(
                    map.get("question_1"),
                    Some(&serde_json::json!(["TLS", "Metrics"]))
                );
                assert_eq!(
                    map.get("question_1_custom"),
                    Some(&serde_json::json!("dark mode jkd"))
                );
            }
            other => panic!("expected Accept, got {other:?}"),
        }
        assert_eq!(app.sessions[0].status, Status::Running);

        // Selecting inline Other on SingleSelect clears any preset pick and sends only `*_custom`.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(req.clone()),
        });
        app.handle_key(key(KeyCode::Char('1'))); // SQLite
        app.handle_key(key(KeyCode::Char('3'))); // jump to inline Other
        type_keys(&mut app, "DuckDB 1.2");
        app.handle_key(key(KeyCode::Enter)); // advance to Features
        app.handle_key(key(KeyCode::Enter)); // submit
        match q_rx.try_recv().unwrap() {
            ElicitationResponse::Accept(map) => {
                assert!(!map.contains_key("question_0"));
                assert_eq!(
                    map.get("question_0_custom"),
                    Some(&serde_json::json!("DuckDB 1.2"))
                );
            }
            other => panic!("expected Accept, got {other:?}"),
        }

        // Typing into Other, then arrowing up to pick a preset sends only the preset.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(req.clone()),
        });
        app.handle_key(key(KeyCode::Char('3')));
        app.handle_paste("ClickHouse\nv24");
        app.handle_key(key(KeyCode::Up)); // Postgres
        app.handle_key(key(KeyCode::Char(' '))); // select Postgres
        app.handle_key(key(KeyCode::Enter)); // advance to Features
        app.handle_key(key(KeyCode::Enter)); // submit
        match q_rx.try_recv().unwrap() {
            ElicitationResponse::Accept(map) => {
                assert_eq!(map.get("question_0"), Some(&serde_json::json!("Postgres")));
                assert!(!map.contains_key("question_0_custom"));
            }
            other => panic!("expected Accept, got {other:?}"),
        }

        // Required MultiSelect accepts a custom inline Other answer without preset checks.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(ElicitationRequest {
                session_id: None,
                message: "Pick tags".into(),
                fields: vec![
                    QuestionField {
                        key: "tags".into(),
                        title: Some("Tags".into()),
                        description: None,
                        required: true,
                        kind: FieldKind::MultiSelect {
                            options: vec![QuestionOption {
                                value: "a".into(),
                                label: "A".into(),
                                description: None,
                            }],
                            default: vec![],
                        },
                    },
                    QuestionField {
                        key: "tags_custom".into(),
                        title: Some("Other".into()),
                        description: None,
                        required: false,
                        kind: FieldKind::Text { default: None },
                    },
                ],
            }),
        });
        app.handle_key(key(KeyCode::Down)); // Other
        app.handle_key(key(KeyCode::Enter)); // empty -> rejected
        assert!(app.question_draft.as_ref().unwrap().error.is_some());
        assert!(q_rx.try_recv().is_err());
        type_keys(&mut app, "custom tag");
        app.handle_key(key(KeyCode::Enter));
        match q_rx.try_recv().unwrap() {
            ElicitationResponse::Accept(map) => {
                assert!(!map.contains_key("tags"));
                assert_eq!(
                    map.get("tags_custom"),
                    Some(&serde_json::json!("custom tag"))
                );
            }
            other => panic!("expected Accept, got {other:?}"),
        }

        // Unpaired `*_custom` and required `*_custom` stay standalone fields.
        let standalone_req = ElicitationRequest {
            session_id: None,
            message: "Custom fields".into(),
            fields: vec![
                QuestionField {
                    key: "orphan_custom".into(),
                    title: Some("Orphan".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::Text { default: None },
                },
                QuestionField {
                    key: "q".into(),
                    title: Some("Pick".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::SingleSelect {
                        options: vec![QuestionOption {
                            value: "x".into(),
                            label: "X".into(),
                            description: None,
                        }],
                        default: None,
                    },
                },
                QuestionField {
                    key: "q_custom".into(),
                    title: Some("Required note".into()),
                    description: None,
                    required: true,
                    kind: FieldKind::Text { default: None },
                },
            ],
        };
        assert_eq!(pair_question_fields(&standalone_req.fields).len(), 3);

        // Required integer field rejects invalid input and stays open until valid.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(ElicitationRequest {
                session_id: None,
                message: "Port".into(),
                fields: vec![QuestionField {
                    key: "port".into(),
                    title: Some("Port".into()),
                    description: None,
                    required: true,
                    kind: FieldKind::Number {
                        integer: true,
                        default: None,
                    },
                }],
            }),
        });
        type_keys(&mut app, "abc");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.sessions[0].pending_question.is_some());
        assert!(app.question_draft.as_ref().unwrap().error.is_some());
        assert!(q_rx.try_recv().is_err());

        // Clear with Ctrl-u, enter valid integer, submit.
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        type_keys(&mut app, "8080");
        app.handle_key(key(KeyCode::Enter));
        match q_rx.try_recv().unwrap() {
            ElicitationResponse::Accept(map) => {
                assert_eq!(map.get("port"), Some(&serde_json::json!(8080)));
            }
            other => panic!("expected Accept, got {other:?}"),
        }

        // Esc cancels and `d` declines.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(req.clone()),
        });
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(q_rx.try_recv().unwrap(), ElicitationResponse::Decline);

        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(req),
        });
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(q_rx.try_recv().unwrap(), ElicitationResponse::Cancel);
    }

    #[test]
    fn active_slash_command_detects_leading_token_only() {
        let check = |s: &str, cursor: usize| {
            let chars: Vec<char> = s.chars().collect();
            active_slash_command(&chars, cursor)
        };
        assert_eq!(check("", 0), None);
        assert_eq!(check("/", 1), Some((0, String::new())));
        assert_eq!(check("/mo", 3), Some((0, "mo".into())));
        assert_eq!(check("  /rev", 6), Some((2, "rev".into())));
        assert_eq!(check("/model ", 7), None);
        assert_eq!(check("hello /model", 12), None);
        assert_eq!(check("/foo\n/bar", 9), None);
        assert_eq!(check("/review @src/main.rs", 20), None);
    }

    #[test]
    fn slash_command_popup_lists_filters_completes_runs_and_refreshes_live() {
        use crate::agent::acp::{AvailableCommand, ModelInfo, ModelState};

        let (mut app, _) = app_with_session();
        app.sessions[0].models = ModelState {
            current: Some("opus".into()),
            available: vec![ModelInfo {
                id: "opus".into(),
                name: "Opus".into(),
            }],
            ..Default::default()
        };
        app.mode = Mode::Insert;

        // Typing `/` opens popup with local commands even before agent advertises any.
        app.handle_key(key(KeyCode::Char('/')));
        let popup = app.slash.as_ref().expect("slash popup should open");
        assert_eq!(
            popup
                .matches
                .iter()
                .map(|m| m.command.name.as_str())
                .collect::<Vec<_>>(),
            vec!["model", "effort", "mode", "task", "history", "sidebar", "usage", "clear",]
        );

        // Live `available_commands_update` refreshes the open popup and deduplicates `/model`, `/usage`, and `/clear`.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Event(Event::AvailableCommands(vec![
                AvailableCommand {
                    name: "model".into(),
                    description: "Agent model".into(),
                    input_hint: None,
                },
                AvailableCommand {
                    name: "usage".into(),
                    description: "Agent usage".into(),
                    input_hint: None,
                },
                AvailableCommand {
                    name: "clear".into(),
                    description: "Agent clear".into(),
                    input_hint: None,
                },
                AvailableCommand {
                    name: "review".into(),
                    description: "Review recent changes".into(),
                    input_hint: None,
                },
                AvailableCommand {
                    name: "web".into(),
                    description: "Search the web".into(),
                    input_hint: Some("query".into()),
                },
            ])),
        });
        let popup = app.slash.as_ref().unwrap();
        assert_eq!(
            popup
                .matches
                .iter()
                .map(|m| (m.command.name.as_str(), m.command.local))
                .collect::<Vec<_>>(),
            vec![
                ("model", true),
                ("effort", true),
                ("mode", true),
                ("task", true),
                ("history", true),
                ("sidebar", true),
                ("usage", true),
                ("clear", true),
                ("review", false),
                ("web", false),
            ]
        );

        // Esc dismisses popup while staying in Insert mode.
        app.handle_key(key(KeyCode::Esc));
        assert!(app.slash.is_none());
        assert_eq!(app.mode, Mode::Insert);

        // Filtering by description substring finds `/web` when typing `search`.
        type_keys(&mut app, "search");
        let popup = app.slash.as_ref().unwrap();
        assert_eq!(popup.matches.len(), 1);
        assert_eq!(popup.matches[0].command.name, "web");

        // Enter on a prefix match for a command with `input_hint` inserts `/web ` for args.
        app.handle_key(key(KeyCode::Enter));
        assert!(app.slash.is_none());
        assert_eq!(app.input.text(), "/web ");
        assert_eq!(app.sessions[0].status, Status::Idle);

        // Clear and test `Tab` completion on `/ml` -> `/model `.
        app.input.clear();
        type_keys(&mut app, "/ml");
        assert_eq!(app.slash.as_ref().unwrap().matches[0].command.name, "model");
        app.handle_key(key(KeyCode::Tab));
        assert!(app.slash.is_none());
        assert_eq!(app.input.text(), "/model ");

        // Clear and test `Enter` on `/ml` -> opens local model picker immediately.
        app.input.clear();
        type_keys(&mut app, "/ml");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.slash.is_none());
        assert_eq!(app.mode, Mode::Model);
        assert!(app.input.is_empty());

        // Return to insert, test `Enter` on `/rev` (no input_hint) -> completes & submits `/review`.
        app.mode = Mode::Insert;
        type_keys(&mut app, "/rev");
        assert_eq!(
            app.slash.as_ref().unwrap().matches[0].command.name,
            "review"
        );
        app.handle_key(key(KeyCode::Enter));
        assert!(app.slash.is_none());
        assert!(app.input.is_empty());
        assert_eq!(app.sessions[0].status, Status::Running);
        assert_eq!(app.sessions[0].entries, vec![Entry::User("/review".into())]);

        // Exact match on a command WITH `input_hint` (`/web`) + Enter submits directly.
        app.sessions[0].status = Status::Idle;
        app.sessions[0].entries.clear();
        type_keys(&mut app, "/web");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.slash.is_none());
        assert_eq!(app.sessions[0].entries, vec![Entry::User("/web".into())]);

        // Typing `/review @` closes slash popup and opens `@` file-mention popup.
        app.sessions[0].status = Status::Idle;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();
        app.cwd = dir.path().to_path_buf();
        type_keys(&mut app, "/review @");
        assert!(app.slash.is_none());
        assert!(app.mention.is_some());
    }

    fn send_prompt(app: &mut App, text: &str) {
        app.sessions[app.selected].status = Status::Idle;
        app.mode = Mode::Insert;
        for c in text.chars() {
            if c == '\n' {
                app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
            } else {
                app.handle_key(key(KeyCode::Char(c)));
            }
        }
        app.handle_key(key(KeyCode::Enter));
        app.sessions[app.selected].status = Status::Idle;
    }

    #[test]
    fn prompt_history_up_down_in_insert_mode_and_draft_restoration() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("sessions");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("."),
            PathBuf::from("."),
            Store::new(store_dir.clone()),
            tx,
        );
        let (mut s, _) = Session::detached(0, agent::find("claude").unwrap());
        s.status = Status::Idle;
        app.sessions.push(s);

        // Sending prompts records history and skips consecutive duplicates.
        send_prompt(&mut app, "first prompt");
        send_prompt(&mut app, "second prompt");
        send_prompt(&mut app, "second prompt");

        // Type an unsent draft with a collapsed large paste.
        app.mode = Mode::Insert;
        for c in "wip ".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let big_paste = "a\nb\nc\nd\ne";
        app.handle_paste(big_paste);
        let draft_text = app.input.text();
        let draft_cursor = app.input.cursor_index();
        assert!(draft_text.starts_with("wip [Pasted text #1"));

        // Up steps backward through history; stops cleanly at the oldest entry.
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "second prompt");
        assert_eq!(app.input.cursor_pos(), (0, "second prompt".len()));

        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "first prompt");

        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "first prompt");

        // Down steps forward and restores the exact draft (including collapsed paste).
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "second prompt");

        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), draft_text);
        assert_eq!(app.input.cursor_index(), draft_cursor);

        // Submitting the restored draft still expands its collapsed paste.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.sessions[0].entries.last(),
            Some(&Entry::User(format!("wip {big_paste}")))
        );

        // History persists on disk for a fresh App in the same project,
        // including subdirectories of the same git repo, while another project
        // sharing the same Store starts with an empty history.
        let (tx2, _rx2) = mpsc::channel();
        let mut app2 = App::new(
            PathBuf::from("src"),
            PathBuf::from("."),
            Store::new(store_dir.clone()),
            tx2,
        );
        let (mut s2, _) = Session::detached(0, agent::find("claude").unwrap());
        s2.status = Status::Idle;
        app2.sessions.push(s2);
        app2.mode = Mode::Insert;
        app2.handle_key(key(KeyCode::Up));
        assert_eq!(app2.input.text(), format!("wip {big_paste}"));
        app2.handle_key(key(KeyCode::Up));
        assert_eq!(app2.input.text(), "second prompt");
        app2.handle_key(key(KeyCode::Up));
        assert_eq!(app2.input.text(), "first prompt");

        let other_dir = dir.path().join("other-project");
        std::fs::create_dir_all(&other_dir).unwrap();
        let (tx3, _rx3) = mpsc::channel();
        let mut app3 = App::new(other_dir, PathBuf::from("."), Store::new(store_dir), tx3);
        let (mut s3, _) = Session::detached(0, agent::find("claude").unwrap());
        s3.status = Status::Idle;
        app3.sessions.push(s3);
        app3.mode = Mode::Insert;
        app3.handle_key(key(KeyCode::Up));
        assert_eq!(app3.input.text(), "");
    }

    #[test]
    fn prompt_history_j_k_and_arrows_in_normal_mode_respect_vim_operators() {
        let (mut app, _) = app_with_session();
        let (mut s2, _) = Session::detached(1, agent::find("antigravity").unwrap());
        s2.status = Status::Idle;
        app.sessions.push(s2);

        send_prompt(&mut app, "alpha");
        send_prompt(&mut app, "beta");

        app.mode = Mode::Normal;
        app.input.set_text_at("draft", 2, true);

        // k / j navigate history in Normal mode and clamp the cursor onto a char.
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.input.text(), "beta");
        assert_eq!(app.input.cursor_pos(), (0, 3));

        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "alpha");
        assert_eq!(app.input.cursor_pos(), (0, 4));

        // Horizontal cursor motion does not detach history browsing.
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.input.cursor_pos(), (0, 0));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.input.text(), "beta");

        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "draft");
        assert_eq!(app.input.cursor_pos(), (0, 2));

        // Vim replace `rk` / `rj` and linewise operators `dk` / `dj` still work.
        app.input.set_text_at("ab\ncd", 0, true);
        app.handle_key(key(KeyCode::Char('r')));
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.input.text(), "kb\ncd");

        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.input.text(), "");

        // Leader + j/k still switches sessions rather than browsing prompt history.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected, 1);
        assert_eq!(app.input.text(), "");
    }

    #[test]
    fn prompt_history_multiline_prompts_and_edits_preserve_user_text() {
        let (mut app, _) = app_with_session();
        send_prompt(&mut app, "oldest");
        send_prompt(&mut app, "line1\nline2\nline3");
        send_prompt(&mut app, "newest");

        // Multi-line draft: Up moves within the buffer first, then recalls history at row 0.
        app.mode = Mode::Insert;
        app.input.set_text("d1\nd2");
        assert_eq!(app.input.cursor_pos(), (1, 2));
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "d1\nd2");
        assert_eq!(app.input.cursor_pos(), (0, 2));

        // At row 0, repeated Up steps cleanly through multi-line history entries in 1 press each.
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "newest");
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "line1\nline2\nline3");
        assert_eq!(app.input.cursor_pos().0, 0);
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "oldest");

        // Repeated Down steps cleanly forward through multi-line entries in 1 press each.
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "line1\nline2\nline3");
        assert_eq!(app.input.cursor_pos().0, 2);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "newest");
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "d1\nd2");

        // Reversing direction inside a multi-line recalled entry lets you move across its lines.
        app.handle_key(key(KeyCode::Up)); // newest
        app.handle_key(key(KeyCode::Up)); // line1\nline2\nline3 (row 0)
        app.handle_key(key(KeyCode::Down)); // row 1 inside multi-line prompt
        assert_eq!(app.input.text(), "line1\nline2\nline3");
        assert_eq!(app.input.cursor_pos().0, 1);

        // Editing a recalled prompt detaches history so Down never clobbers the edit.
        app.handle_key(key(KeyCode::Char('!')));
        assert_eq!(app.input.text(), "line1\nline2!\nline3");
        app.handle_key(key(KeyCode::Down)); // row 2
        app.handle_key(key(KeyCode::Down)); // bottom line: must NOT clobber edit
        assert_eq!(app.input.text(), "line1\nline2!\nline3");

        // Pressing Esc + u undoes the insert-mode edit back to the recalled prompt.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.input.text(), "line1\nline2\nline3");
    }

    #[test]
    fn prompt_history_does_not_conflict_with_popups_and_seeds_on_restore() {
        let (mut app, _) = app_with_session();
        send_prompt(&mut app, "plain prompt");
        send_prompt(&mut app, "/review");

        // Recalling a slash command must NOT open the slash popup and hijack the next Up.
        app.mode = Mode::Insert;
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "/review");
        assert!(app.slash.is_none());
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "plain prompt");

        // When the slash popup IS open, Up/Down still navigate the popup rather than history.
        app.input.clear();
        app.handle_key(key(KeyCode::Char('/')));
        assert!(app.slash.is_some());
        assert_eq!(app.slash.as_ref().unwrap().cursor, 0);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "/");
        assert_eq!(app.slash.as_ref().unwrap().cursor, 1);

        // Restoring saved sessions seeds history when no prompt-history file exists yet.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let cwd = PathBuf::from("/proj");
        store
            .save(
                "1-claude",
                &crate::store::Record {
                    agent: "claude".into(),
                    cwd: cwd.clone(),
                    worktree: None,
                    entries: vec![
                        Entry::User("restored one".into()),
                        Entry::Agent("reply".into()),
                        Entry::User("restored two".into()),
                    ],
                    model: None,
                    effort: None,
                    mode: None,
                    label: None,
                    session_id: None,
                    task: None,
                    closed: false,
                    updated_at: None,
                    pr: None,
                },
            )
            .unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut restored = App::new(cwd, dir.path().join("wt"), store, tx);
        restored.restore();
        restored.mode = Mode::Normal;
        restored.handle_key(key(KeyCode::Char('k')));
        assert_eq!(restored.input.text(), "restored two");
        restored.handle_key(key(KeyCode::Char('k')));
        assert_eq!(restored.input.text(), "restored one");
        let _ = restored.close_all();
    }

    #[test]
    fn leader_u_opens_and_closes_usage_modal_without_breaking_ctrl_u_scroll() {
        let (mut app, _) = app_with_session();
        app.max_scroll.set(20);
        app.transcript_height.set(10);

        // `leader + u` opens Mode::Usage.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.mode, Mode::Usage);

        // `u` (or `Esc`/`q`/`Enter`) closes back to Normal.
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.mode, Mode::Normal);

        // `C-a u` from Insert mode also opens Mode::Usage.
        app.mode = Mode::Insert;
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.mode, Mode::Usage);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);

        // `leader + Ctrl-u` still scrolls half a page up (does not open Usage).
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.scroll, 5);

        // `Ctrl-d` quits cleanly when Usage modal is open.
        app.mode = Mode::Usage;
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn slash_usage_opens_modal_locally_and_usage_modal_scrolls() {
        let (mut app, _) = app_with_session();
        app.sessions[0].status = Status::Running;
        app.mode = Mode::Insert;

        // `/usage` opens Mode::Usage locally even while a turn is running (never queued).
        type_keys(&mut app, "/usage");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Usage);
        assert!(app.sessions[0].queue.is_empty());
        assert!(app.input.is_empty());

        // Scroll controls clamp to `usage_max_scroll` and respect `usage_page`.
        app.usage_max_scroll.set(14);
        app.usage_page.set(6);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.usage_scroll.get(), 1);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.usage_scroll.get(), 2);
        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.usage_scroll.get(), 8);
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.usage_scroll.get(), 14);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.usage_scroll.get(), 14);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.usage_scroll.get(), 11);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.usage_scroll.get(), 10);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.usage_scroll.get(), 4);
        app.handle_key(key(KeyCode::Home));
        assert_eq!(app.usage_scroll.get(), 0);
        app.handle_key(key(KeyCode::End));
        assert_eq!(app.usage_scroll.get(), 14);

        // Mouse wheel scrolls inside Usage modal.
        let area = Rect::new(0, 0, 80, 24);
        let wheel = |kind| MouseEvent {
            kind,
            column: 40,
            row: 12,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(wheel(MouseEventKind::ScrollUp), area);
        assert_eq!(app.usage_scroll.get(), 11);
        app.handle_mouse(wheel(MouseEventKind::ScrollDown), area);
        assert_eq!(app.usage_scroll.get(), 14);

        // Extra invalid arg shows usage hint without changing mode.
        app.mode = Mode::Insert;
        type_keys(&mut app, "/usage bogus");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.message(), Some("usage: /usage [refresh]"));

        // `/usage refresh` opens Usage modal and resets scroll to top.
        app.usage_scroll.set(9);
        type_keys(&mut app, "/usage refresh");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Usage);
        assert_eq!(app.usage_scroll.get(), 0);
    }

    #[test]
    fn enter_queues_while_running_and_drains_without_premature_background_bell() {
        let (mut app, _) = app_with_session();
        let (mut bg, _) = Session::detached(1, agent::find("codex").unwrap());
        bg.status = Status::Idle;
        app.sessions.push(bg);
        app.mode = Mode::Insert;

        // Send first prompt on session 0 -> now Running.
        for c in "first".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.sessions[0].status, Status::Running);
        assert!(app.input.is_empty());

        // While running, Enter queues follow-ups instead of doing nothing.
        for c in "second".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.input.is_empty());
        assert_eq!(app.sessions[0].queue.len(), 1);
        assert_eq!(app.sessions[0].queue[0], "second");

        // Switch away so session 0 is in the background.
        app.selected = 1;
        app.pending_bell = false;

        // First turn finishes -> auto-dispatches "second"; still busy so no attention/bell yet.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::TurnDone(crate::agent::acp::StopReason::EndTurn),
        });
        assert_eq!(app.sessions[0].status, Status::Running);
        assert!(app.sessions[0].queue.is_empty());
        assert!(!app.sessions[0].attention);
        assert!(!app.pending_bell);
        assert_eq!(
            app.sessions[0].entries,
            vec![Entry::User("first".into()), Entry::User("second".into())]
        );

        // Second turn finishes -> now truly Idle -> background attention + bell fire.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::TurnDone(crate::agent::acp::StopReason::EndTurn),
        });
        assert_eq!(app.sessions[0].status, Status::Idle);
        assert!(app.sessions[0].attention);
        assert!(app.pending_bell);
    }

    #[test]
    fn ctrl_enter_and_ctrl_s_send_immediately_promote_and_resume_paused_queue() {
        let (mut app, _) = app_with_session();
        app.mode = Mode::Insert;
        app.sessions[0].send_prompt("running".into());

        // Queue one message with Enter, then send another immediately with Ctrl-Enter.
        for c in "later".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        for c in "urgent".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(app.input.is_empty());
        assert!(app.sessions[0].is_interrupting());
        assert_eq!(app.sessions[0].queue[0], "urgent");
        assert_eq!(app.sessions[0].queue[1], "later");

        // Turn cancels -> "urgent" runs immediately without `stopped: Cancelled`.
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::TurnDone(crate::agent::acp::StopReason::Cancelled),
        });
        assert_eq!(app.sessions[0].status, Status::Running);
        assert_eq!(
            app.sessions[0].entries,
            vec![Entry::User("running".into()), Entry::User("urgent".into())]
        );

        // Manual Ctrl-C cancels and pauses the remaining "later" item.
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::TurnDone(crate::agent::acp::StopReason::Cancelled),
        });
        assert_eq!(app.sessions[0].status, Status::Idle);
        assert_eq!(app.sessions[0].queue.len(), 1);
        assert_eq!(app.sessions[0].queue[0], "later");

        // Pressing Enter on empty input resumes the paused queue.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.sessions[0].status, Status::Running);
        assert!(app.sessions[0].queue.is_empty());
        assert_eq!(
            app.sessions[0].entries.last(),
            Some(&Entry::User("later".into()))
        );

        // Queue another item and promote it immediately with Ctrl-s on empty input.
        for c in "promote me".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.sessions[0].is_interrupting());
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.sessions[0].is_interrupting());
        assert_eq!(app.sessions[0].queue[0], "promote me");
    }

    #[test]
    fn up_pops_queued_message_to_edit_and_ctrl_x_or_leader_x_clears_queue() {
        let (mut app, _) = app_with_session();
        app.mode = Mode::Insert;
        app.sessions[0].send_prompt("running".into());

        for msg in ["one", "two"] {
            for c in msg.chars() {
                app.handle_key(key(KeyCode::Char(c)));
            }
            app.handle_key(key(KeyCode::Enter));
        }
        assert_eq!(app.sessions[0].queue.len(), 2);

        // Up on empty input pops the most recently queued message into the editor.
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "two");
        assert_eq!(app.sessions[0].queue.len(), 1);
        assert_eq!(app.sessions[0].queue[0], "one");

        // Re-queue edited prompt, then clear with Ctrl-x.
        app.handle_key(key(KeyCode::Char('!')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.sessions[0].queue.len(), 2);
        assert_eq!(app.sessions[0].queue[1], "two!");

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(app.sessions[0].queue.is_empty());
        assert!(app.message().is_some_and(|m| m.contains("cleared 2")));

        // `leader + x` when empty reports "no queued messages".
        app.mode = Mode::Normal;
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.message(), Some("no queued messages"));
    }

    #[test]
    fn local_slash_commands_are_not_queued_while_running() {
        let (mut app, _) = app_with_session();
        app.mode = Mode::Insert;
        app.sessions[0]
            .models
            .available
            .push(crate::agent::acp::ModelInfo {
                id: "a".into(),
                name: "Alpha".into(),
            });
        app.sessions[0].send_prompt("running".into());

        for c in "/model a".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.sessions[0].queue.is_empty());
        assert_eq!(app.message(), Some("change the model between turns"));
    }

    #[test]
    fn image_paste_shortcuts_and_empty_bracketed_paste_request_clipboard_image() {
        let (mut app, _) = app_with_session();
        app.sessions[0].set_supports_image(true);

        // Normal-mode empty paste is ignored; Insert-mode empty paste triggers clipboard read.
        app.handle_paste("");
        assert!(!app.pending_image_paste);
        app.mode = Mode::Insert;
        app.handle_paste("");
        assert!(app.pending_image_paste);
        app.pending_image_paste = false;

        // Ctrl-v and Alt-v in Insert mode trigger clipboard read.
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        assert!(app.pending_image_paste);
        app.pending_image_paste = false;
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT));
        assert!(app.pending_image_paste);
        app.pending_image_paste = false;

        // Leader + v from Normal mode switches to Insert mode and triggers clipboard read.
        app.mode = Mode::Normal;
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!(app.mode, Mode::Insert);
        assert!(app.pending_image_paste);
    }

    #[test]
    fn clipboard_and_pasted_file_images_attach_filter_queue_and_preserve_draft() {
        let (mut app, _) = app_with_session();
        app.sessions[0].set_supports_image(true);
        app.mode = Mode::Insert;

        // Empty clipboard and errors show notices cleanly.
        app.handle_clipboard_image(Ok(None));
        assert_eq!(app.message(), Some("no image on clipboard"));
        app.handle_clipboard_image(Err("boom".into()));
        assert!(app.message().is_some_and(|m| m.contains("boom")));

        // Valid PNG clipboard bytes insert `[Image #1]` and count as active.
        let png = b"\x89PNG\r\n\x1a\n123456".to_vec();
        app.handle_clipboard_image(Ok(Some(ClipboardImage::Bytes {
            data: png.clone(),
            mime_type: "image/png".into(),
        })));
        assert_eq!(app.input.text(), "[Image #1]");
        assert_eq!(app.active_image_count(), 1);
        assert!(app
            .message()
            .is_some_and(|m| m.contains("attached Image #1 (PNG")));

        // Pasting an image file path from disk attaches `[Image #2]`.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("screen shot.png");
        std::fs::write(&file, &png).unwrap();
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_paste(&format!("'{}'", file.display()));
        assert_eq!(app.input.text(), "[Image #1] [Image #2]");
        assert_eq!(app.active_image_count(), 2);

        // Deleting `[Image #1]` drops it from active_image_count.
        app.input.set_text_at("only [Image #2]", usize::MAX, false);
        assert_eq!(app.active_image_count(), 1);

        // History navigation preserves unsent draft with its image attachment.
        app.history.push("older prompt".into());
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "older prompt");
        assert_eq!(app.active_image_count(), 0);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "only [Image #2]");
        assert_eq!(app.active_image_count(), 1);

        // Queue while running, pop back with Up restores the image attachment.
        app.sessions[0].send_prompt("busy".into());
        app.handle_key(key(KeyCode::Enter));
        assert!(app.input.is_empty());
        assert_eq!(app.active_image_count(), 0);
        assert_eq!(app.sessions[0].queue.len(), 1);
        assert_eq!(app.sessions[0].queue[0].images.len(), 1);
        assert_eq!(app.sessions[0].queue[0].images[0].0, "[Image #2]");

        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "only [Image #2]");
        assert_eq!(app.active_image_count(), 1);

        // Ready session without image capability rejects clipboard-only images but accepts file links.
        app.input.clear();
        app.images.clear();
        app.sessions[0].set_supports_image(false);
        app.handle_clipboard_image(Ok(Some(ClipboardImage::Bytes {
            data: png,
            mime_type: "image/png".into(),
        })));
        assert!(app.input.is_empty());
        assert!(app
            .message()
            .is_some_and(|m| m.contains("does not support image attachments")));

        app.handle_clipboard_image(Ok(Some(ClipboardImage::File(file))));
        assert_eq!(app.input.text(), "[Image #1]");
        assert!(app.message().is_some_and(|m| m.contains("as file link")));
    }

    #[test]
    fn restore_is_lazy_preserves_session_id_and_persists_on_ready() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let cwd = dir.path().to_path_buf();
        store
            .save(
                "10-claude",
                &crate::store::Record {
                    agent: "claude".into(),
                    cwd: cwd.clone(),
                    worktree: None,
                    entries: vec![Entry::User("hi".into()), Entry::Agent("yo".into())],
                    model: Some("sonnet".into()),
                    effort: None,
                    mode: None,
                    label: Some("feature".into()),
                    session_id: Some("acp-10".into()),
                    task: None,
                    closed: false,
                    updated_at: None,
                    pr: None,
                },
            )
            .unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd.clone(), dir.path().join("wt"), store.clone(), tx);
        app.restore();
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].status, Status::Dormant);
        assert_eq!(app.sessions[0].acp_session_id.as_deref(), Some("acp-10"));
        // Restoring lazily must not mutate entries with a stale "does not remember" notice.
        assert_eq!(app.sessions[0].entries.len(), 2);

        // Emulate Ready with a fallback session id and verify it persists to disk.
        let client = crate::agent::acp::AcpClient::spawn(
            "sh",
            &["-c", "sleep 5"],
            std::path::Path::new("."),
        )
        .unwrap();
        app.handle_msg(Msg {
            session: app.sessions[0].id,
            body: UiMsg::Ready(Box::new(crate::session::ReadyInfo {
                acp_session_id: "acp-new".into(),
                resume_outcome: crate::session::ResumeOutcome::Fallback("could not resume".into()),
                cancel: client.cancel_handle("acp-new"),
                steer: client.steer_handle("acp-new"),
                supports_steering: false,
                embedded_context: false,
                supports_image: false,
                models: Default::default(),
                effort: Default::default(),
                modes: Default::default(),
                extra_config: Vec::new(),
                commands: Vec::new(),
                usage: None,
            })),
        });
        drop(client);
        let reloaded = store.load(&cwd);
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].1.session_id.as_deref(), Some("acp-new"));
        assert!(reloaded[0]
            .1
            .entries
            .iter()
            .any(|e| matches!(e, Entry::Notice(n) if n == "could not resume")));
        let _ = app.close_all();
    }

    #[test]
    fn restore_reopens_only_latest_session_for_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let cwd = dir.path().join("repo");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let make = |agent: &str, dir: &PathBuf, closed: bool, updated_at: u64, label: &str| {
            crate::store::Record {
                agent: agent.into(),
                cwd: dir.clone(),
                worktree: None,
                entries: vec![Entry::User(format!("prompt-{label}"))],
                model: None,
                effort: None,
                mode: None,
                label: Some(label.into()),
                session_id: Some(format!("acp-{label}")),
                task: None,
                closed,
                updated_at: Some(updated_at),
                pr: None,
            }
        };

        // Older open sessions in this directory.
        store
            .save("100-claude", &make("claude", &cwd, false, 1_000, "older"))
            .unwrap();
        store
            .save("200-codex", &make("codex", &cwd, false, 2_000, "middle"))
            .unwrap();
        // Most recently updated valid session in this directory (even though closed).
        store
            .save("150-claude", &make("claude", &cwd, true, 3_000, "latest"))
            .unwrap();
        // Newer record for a removed/unknown agent in this directory must be skipped.
        store
            .save(
                "400-unknown",
                &make("removed-agent", &cwd, false, 4_000, "unknown"),
            )
            .unwrap();
        // Newer record in a different directory must be ignored.
        store
            .save("500-claude", &make("claude", &other, false, 5_000, "other"))
            .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd.clone(), dir.path().join("wt"), store.clone(), tx);
        app.restore();

        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.selected, 0);
        assert_eq!(app.sessions[0].key, "150-claude");
        assert_eq!(app.sessions[0].label.as_deref(), Some("latest"));
        assert_eq!(app.sessions[0].status, Status::Dormant);
        // Restoring a closed latest record clears `closed` on disk; older records remain in store.
        let reloaded = store.load(&cwd);
        let latest = reloaded.iter().find(|(k, _)| k == "150-claude").unwrap();
        assert!(!latest.1.closed);
        assert_eq!(reloaded.len(), 4);
        let _ = app.close_all();
    }

    #[test]
    fn task_assignment_groups_switcher_persists_and_supports_slash_command() {
        let (mut app, _) = app_with_session();
        let (mut s1, _) = Session::detached(1, crate::agent::find("codex").unwrap());
        s1.status = Status::Idle;
        let (mut s2, _) = Session::detached(2, crate::agent::find("claude").unwrap());
        s2.status = Status::Idle;
        app.sessions.push(s1);
        app.sessions.push(s2);

        // Assign task "auth" to session 2 via leader + T.
        app.selected = 2;
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('T')));
        assert_eq!(app.mode, Mode::Task);
        for c in "auth".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.sessions[2].task.as_deref(), Some("auth"));

        // Assign task "auth" to session 0 using Tab cycling in Mode::Task.
        app.selected = 0;
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('T')));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.task_buf, "auth");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.sessions[0].task.as_deref(), Some("auth"));

        // Switcher groups both "auth" sessions ahead of ungrouped session 1.
        assert_eq!(app.switcher_order(), vec![0, 2, 1]);

        // Opening switcher lands cursor on current session's visual index, and `2` picks session 2.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.mode, Mode::Switcher);
        assert_eq!(app.switcher_cursor, 0);
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.selected, 2);

        // `/task clear` clears the task via local slash command.
        app.mode = Mode::Insert;
        for c in "/task clear".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.sessions[2].task, None);
    }

    #[test]
    fn history_browser_searches_scopes_reopens_closed_and_cross_dir_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo-a");
        let other = dir.path().join("repo-b");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd.clone(), dir.path().join("wt"), store.clone(), tx);

        // Open a local session, add a turn, then close it -> archived (closed = true).
        let (mut s, _) = Session::detached(0, crate::agent::find("claude").unwrap());
        s.key = "100-claude".into();
        s.status = Status::Idle;
        s.label = Some("retry-fix".into());
        s.task = Some("reliability".into());
        s.acp_session_id = Some("acp-local".into());
        s.entries.push(Entry::User("fix retry jitter".into()));
        s.entries.push(Entry::Agent("done".into()));
        app.sessions.push(s);
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.sessions.is_empty());
        // Closing archives the record (`closed = true`) on disk instead of deleting it.
        let local = store.load(&cwd);
        assert_eq!(local.len(), 1);
        assert!(local[0].1.closed);
        assert_eq!(store.load_all().len(), 1);
        assert!(store.load_all()[0].1.closed);

        // Also seed a saved session from another directory.
        store
            .save(
                "200-codex",
                &crate::store::Record {
                    agent: "codex".into(),
                    cwd: other.clone(),
                    worktree: None,
                    entries: vec![Entry::User("migrate billing schema".into())],
                    model: None,
                    effort: None,
                    mode: None,
                    label: Some("billing-db".into()),
                    session_id: Some("acp-other".into()),
                    task: Some("billing".into()),
                    closed: true,
                    updated_at: Some(2_000),
                    pr: None,
                },
            )
            .unwrap();

        // With no open sessions, pressing `h` directly opens History filtered to this dir.
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.mode, Mode::History);
        assert!(!app.history_all_dirs);
        assert_eq!(app.history_filtered.len(), 1);
        assert_eq!(app.history_items[app.history_filtered[0]].key, "100-claude");

        // Tab switches to all dirs and shows both records.
        app.handle_key(key(KeyCode::Tab));
        assert!(app.history_all_dirs);
        assert_eq!(app.history_filtered.len(), 2);

        // Press `/` to focus search input and filter by task/prompt across directories.
        app.handle_key(key(KeyCode::Char('/')));
        assert!(app.history_searching);
        for c in "billing".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(app.history_filtered.len(), 1);
        assert_eq!(app.history_items[app.history_filtered[0]].key, "200-codex");

        // Enter reopens the cross-directory record lazily while preserving origin_cwd & session_id.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert!(!app.history_searching);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].key, "200-codex");
        assert_eq!(app.sessions[0].status, Status::Dormant);
        assert_eq!(app.sessions[0].origin_cwd(), Some(other.as_path()));
        assert_eq!(app.sessions[0].acp_session_id.as_deref(), Some("acp-other"));
        assert_eq!(app.sessions[0].task.as_deref(), Some("billing"));
        // Reopening clears `closed` on disk under its original directory.
        let reopened = store.load(&other);
        assert_eq!(reopened.len(), 1);
        assert!(!reopened[0].1.closed);

        // Opening History again and pressing Enter on the already-open record switches without duplicating.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Tab)); // all dirs
        let open_pos = app
            .history_filtered
            .iter()
            .position(|&i| app.history_items[i].key == "200-codex")
            .unwrap();
        app.history_cursor = open_pos;
        // Ctrl-x refuses to delete an open session.
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(app.message().is_some_and(|m| m.contains("close the open")));
        assert_eq!(store.load_all().len(), 2);

        // Selecting the closed local record and pressing Ctrl-x deletes it from disk.
        let closed_pos = app
            .history_filtered
            .iter()
            .position(|&i| app.history_items[i].key == "100-claude")
            .unwrap();
        app.history_cursor = closed_pos;
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(store.load_all().len(), 1);
        assert_eq!(store.load_all()[0].0, "200-codex");

        // Pressing Enter on the open record switches to it instead of duplicating.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.sessions.len(), 1);
    }

    #[test]
    fn history_browser_vim_navigation_and_optional_search() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(dir.path().join("sessions"));
        for (key_name, label, task, ts) in [
            ("100-claude", "alpha", "auth", 1_000),
            ("200-claude", "beta", "auth", 2_000),
            ("300-codex", "gamma", "billing", 3_000),
        ] {
            store
                .save(
                    key_name,
                    &crate::store::Record {
                        agent: if key_name.contains("codex") {
                            "codex".into()
                        } else {
                            "claude".into()
                        },
                        cwd: cwd.clone(),
                        worktree: None,
                        entries: vec![Entry::User(format!("work on {label}"))],
                        model: None,
                        effort: None,
                        mode: None,
                        label: Some(label.into()),
                        session_id: None,
                        task: Some(task.into()),
                        closed: true,
                        updated_at: Some(ts),
                        pr: None,
                    },
                )
                .unwrap();
        }
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd, dir.path().join("wt"), store.clone(), tx);

        // Opening history lands in browse mode (search input not focused).
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.mode, Mode::History);
        assert!(!app.history_searching);
        assert_eq!(app.history_filtered.len(), 3);
        assert_eq!(app.history_cursor, 0);

        // j / k move the selection with wrap-around without typing into search.
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.history_cursor, 1);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.history_cursor, 2);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.history_cursor, 0);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.history_cursor, 2);
        assert!(app.history_query.is_empty());

        // g / G jump to top and bottom.
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.history_cursor, 0);
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.history_cursor, 2);

        // `/` focuses search; typing filters live, and `Esc` returns to browse mode keeping the filter.
        app.handle_key(key(KeyCode::Char('/')));
        assert!(app.history_searching);
        for c in "auth".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(app.history_filtered.len(), 2);
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.history_searching);
        assert_eq!(app.history_query, "auth");
        assert_eq!(app.history_filtered.len(), 2);

        // Now `j` navigates within the filtered results.
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.history_cursor, 1);

        // `Esc` in browse mode clears an active filter first, then closes on the next `Esc`.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::History);
        assert!(app.history_query.is_empty());
        assert_eq!(app.history_filtered.len(), 3);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);

        // Reopen, delete selected item with `x` in browse mode, and close with `q`.
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(store.load_all().len(), 2);
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn sidebar_visibility_and_scope_default_and_persist_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd.clone(), dir.path().join("wt"), store.clone(), tx);

        // Visible by default, scoped to current repo.
        assert!(app.sidebar_visible);
        assert!(!app.sidebar_all_repos);

        let (mut s, _) = Session::detached(0, agent::find("claude").unwrap());
        s.status = Status::Idle;
        app.sessions.push(s);

        // `leader + b` hides the sidebar and persists the preference.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('b')));
        assert!(!app.sidebar_visible);

        // A fresh App instance restores the hidden preference.
        let (tx2, _rx2) = mpsc::channel();
        let mut app2 = App::new(cwd.clone(), dir.path().join("wt"), store.clone(), tx2);
        assert!(!app2.sidebar_visible);
        let (mut s2, _) = Session::detached(0, agent::find("claude").unwrap());
        s2.status = Status::Idle;
        app2.sessions.push(s2);

        // `/sidebar show` and `/sidebar all` update and persist both preferences.
        app2.mode = Mode::Insert;
        type_keys(&mut app2, "/sidebar show");
        app2.handle_key(key(KeyCode::Enter));
        assert!(app2.sidebar_visible);

        type_keys(&mut app2, "/sidebar all");
        app2.handle_key(key(KeyCode::Enter));
        assert!(app2.sidebar_all_repos);

        let (tx3, _rx3) = mpsc::channel();
        let app3 = App::new(cwd, dir.path().join("wt"), store, tx3);
        assert!(app3.sidebar_visible);
        assert!(app3.sidebar_all_repos);
    }

    #[test]
    fn sidebar_keyboard_navigation_scopes_reopens_deletes_and_applies_pr_status() {
        use crate::git_status::{ChecksState, PrState, ReviewState};

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo-a");
        let other = dir.path().join("repo-b");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let store = Store::new(dir.path().join("sessions"));

        store
            .save(
                "1000-claude",
                &crate::store::Record {
                    agent: "claude".into(),
                    cwd: cwd.clone(),
                    worktree: None,
                    entries: vec![Entry::User("fix retry loop".into())],
                    model: None,
                    effort: None,
                    mode: None,
                    label: Some("local-rec".into()),
                    session_id: Some("acp-1".into()),
                    task: None,
                    closed: true,
                    updated_at: Some(2_000),
                    pr: None,
                },
            )
            .unwrap();
        store
            .save(
                "2000-codex",
                &crate::store::Record {
                    agent: "codex".into(),
                    cwd: other.clone(),
                    worktree: None,
                    entries: vec![Entry::User("billing work".into())],
                    model: None,
                    effort: None,
                    mode: None,
                    label: Some("other-rec".into()),
                    session_id: Some("acp-2".into()),
                    task: None,
                    closed: true,
                    updated_at: Some(3_000),
                    pr: None,
                },
            )
            .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd.clone(), dir.path().join("wt"), store.clone(), tx);
        let (mut active, _) = Session::detached(0, agent::find("claude").unwrap());
        active.key = "3000-claude".into();
        active.label = Some("active-one".into());
        active.status = Status::Idle;
        app.sessions.push(active);
        app.next_id = 1;
        app.refresh_sidebar_recent();

        // In default `[repo]` scope, only active + local-rec appear (not other-rec).
        assert_eq!(app.sidebar_items().len(), 2);

        // `leader + B` focuses the sidebar on the current active session.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('B')));
        assert_eq!(app.mode, Mode::Sidebar);
        assert_eq!(app.sidebar_cursor, 0);

        // `Tab` switches to `[all]` scope, revealing `other-rec`.
        app.handle_key(key(KeyCode::Tab));
        assert!(app.sidebar_all_repos);
        assert_eq!(app.sidebar_items().len(), 3);

        // Navigate down to `other-rec` (index 1, newest recent) and reopen via Enter.
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.sidebar_cursor, 1);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(
            app.sessions[app.selected].label.as_deref(),
            Some("other-rec")
        );

        // Applying polled branch status attaches PR info to open & recent records and persists.
        let pr = PrInfo {
            number: 42,
            state: PrState::Merged,
            review: Some(ReviewState::Approved),
            checks: Some(ChecksState::Passing),
            url: Some("https://github.com/org/repo/pull/42".into()),
            title: Some("Fix retry".into()),
        };
        let mut statuses = HashMap::new();
        statuses.insert(
            "1000-claude".into(),
            BranchStatus {
                branch: Some("mijote/claude-1".into()),
                merged_locally: true,
                dirty: false,
                commits_ahead: 0,
                pr: Some(pr.clone()),
            },
        );
        app.apply_branch_statuses(statuses);
        assert_eq!(app.session_pr("1000-claude", None), Some(&pr));
        let persisted = store.load(&cwd);
        assert_eq!(persisted[0].1.pr.as_ref(), Some(&pr));

        // Focus sidebar, jump to `local-rec` with `G`, and delete it with `x`.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('B')));
        app.handle_key(key(KeyCode::Char('G')));
        app.handle_key(key(KeyCode::Char('x')));
        assert!(store.load(&cwd).is_empty());
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn slash_clear_archives_conversation_resets_session_and_handles_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd.clone(), dir.path().join("wt"), store.clone(), tx);

        let (mut s, _) = Session::detached(0, agent::find("claude").unwrap());
        s.status = Status::Idle;
        s.label = Some("oauth".into());
        s.task = Some("auth".into());
        s.acp_session_id = Some("acp-old".into());
        s.models.current = Some("opus".into());
        s.entries.push(Entry::User("explain auth".into()));
        s.entries
            .push(Entry::Agent("here is how auth works".into()));
        s.queue.push_back("paused follow-up".into());
        s.usage.apply_update(crate::agent::acp::UsageUpdate {
            used: 12_000,
            size: 200_000,
            cost: None,
        });
        let old_key = s.key.clone();
        app.sessions.push(s);
        app.scroll = 15;
        app.search_query = "auth".into();
        app.trace_overrides.insert((0, 1));
        app.mode = Mode::Insert;

        // Extra arguments print usage without clearing.
        type_keys(&mut app, "/clear now");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.message(), Some("usage: /clear"));
        assert_eq!(app.sessions[0].entries.len(), 2);

        // Running session refuses `/clear` and does not queue it.
        app.sessions[0].status = Status::Running;
        type_keys(&mut app, "/clear");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.message(), Some("clear the session between turns"));
        assert_eq!(app.sessions[0].queue.len(), 1);
        assert_eq!(app.sessions[0].entries.len(), 2);

        // Starting session also refuses `/clear`.
        app.sessions[0].status = Status::Starting;
        type_keys(&mut app, "/clear");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.message(), Some("agent is still starting"));
        assert_eq!(app.sessions[0].entries.len(), 2);

        // Idle session clears transcript, usage, queue, scroll, search, trace overrides,
        // archives previous conversation under old_key, and rotates session key.
        app.sessions[0].status = Status::Idle;
        type_keys(&mut app, "/clear");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.message(),
            Some("conversation cleared (previous saved to history)")
        );
        let cur = &app.sessions[0];
        assert!(cur.entries.is_empty());
        assert!(cur.queue.is_empty());
        assert!(!cur.usage.has_data());
        assert_eq!(cur.acp_session_id, None);
        assert_ne!(cur.key, old_key);
        assert_eq!(cur.label.as_deref(), Some("oauth"));
        assert_eq!(cur.task.as_deref(), Some("auth"));
        assert_eq!(cur.models.current.as_deref(), Some("opus"));
        assert_eq!(app.scroll, 0);
        assert!(app.search_query.is_empty());
        assert!(app.trace_overrides.is_empty());
        assert!(app.input.text().is_empty());

        // Previous conversation is archived on disk and visible in sidebar recent list.
        let records = store.load(&cwd);
        let archived = records
            .iter()
            .find(|(k, _)| k == &old_key)
            .expect("archived");
        assert!(archived.1.closed);
        assert_eq!(archived.1.entries.len(), 2);
        assert_eq!(archived.1.session_id.as_deref(), Some("acp-old"));
        assert!(app.sidebar_recent.iter().any(|e| e.key == old_key));

        // Clearing an already-empty (or notice-only) session does not archive another record.
        let key_after_first_clear = app.sessions[0].key.clone();
        app.sessions[0]
            .entries
            .push(Entry::Notice("model: Opus".into()));
        let count_before = store.load(&cwd).len();
        type_keys(&mut app, "/clear");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.message(), Some("conversation cleared"));
        assert!(app.sessions[0].entries.is_empty());
        assert_eq!(app.sessions[0].key, key_after_first_clear);
        assert_eq!(store.load(&cwd).len(), count_before);

        // Clearing a Failed session recovers it cleanly back to Dormant.
        app.sessions[0].status = Status::Failed;
        app.sessions[0]
            .entries
            .push(Entry::Notice("error: crashed".into()));
        type_keys(&mut app, "/clear");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.sessions[0].status, Status::Dormant);
        assert!(app.sessions[0].entries.is_empty());

        // Prefix collisions like `/clearing` are NOT intercepted as `/clear`.
        app.sessions[0].status = Status::Idle;
        type_keys(&mut app, "/clearing the cache");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.sessions[0].entries,
            vec![Entry::User("/clearing the cache".into())]
        );
    }
}
