//! ratatui rendering. Reads `App`, never mutates it.

use std::io::{self, Write};
use std::path::Path;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::queue;
use crossterm::style::{
    Attribute, Color as CColor, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph,
};
use ratatui::Frame;

mod graphics;
mod markdown;

#[cfg(test)]
pub use graphics::GraphicsMode;
pub use graphics::{KittyGraphics, ScreenThumb, DEFAULT_THUMB_COLS, THUMB_ROWS, THUMB_STRIP_ROWS};

use crate::agent::acp::{
    CostInfo, ElicitationRequest, FieldKind, SubagentState, TokenUsage, ToolContent,
};
use crate::agent::install::AgentStatus;
use crate::app::{
    is_effort_extra_option, App, Confirm, FieldDraft, MentionPopup, Mode, ModelField,
    QuestionDraft, SidebarHit, SidebarHitAction, SidebarItem, SlashPopup,
};
use crate::git_status::{ChecksState, PrInfo, PrState, ReviewState};
use crate::session::{CacheStatus, Entry, Session, SessionUsage, Status};

/// A clickable markdown hyperlink on the current screen, in terminal cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenLink {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub url: String,
}

// Palette: ANSI names plus one 256-colour grey, so it follows the user's
// terminal theme and still works on 256-colour terminals.
const ACCENT: Color = Color::Cyan;
const OK: Color = Color::Green;
const WARN: Color = Color::Yellow;
const ERR: Color = Color::Red;
const ASK: Color = Color::Magenta;
const SELECTED_BG: Color = Color::Indexed(236);
const CODE_FG: Color = Color::Indexed(250);

const DIM: Style = Style::new().fg(Color::DarkGray);
const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);

const MAX_INPUT_ROWS: u16 = 6;
const MAX_QUEUE_VISIBLE: usize = 3;
const MAX_TOOL_DIFF_LINES: usize = 16;
const MAX_TOOL_TEXT_LINES: usize = 10;
const SIDEBAR_MIN_TERMINAL_WIDTH: u16 = 96;

/// Width of the left session sidebar for a terminal of `area` (0 when hidden
/// or when the terminal is too narrow to keep the transcript comfortable).
pub fn sidebar_width(area: Rect, visible: bool) -> u16 {
    if !visible || area.width < SIDEBAR_MIN_TERMINAL_WIDTH || area.height < 6 {
        return 0;
    }
    if area.width >= 150 {
        34
    } else if area.width >= 120 {
        30
    } else {
        26
    }
}

/// Number of vertical rows reserved for the queued-messages tray above the
/// prompt box (`0` when the session has no queued prompts).
pub fn queue_height(s: &Session) -> u16 {
    if s.queue.is_empty() {
        return 0;
    }
    (1 + s.queue.len().min(MAX_QUEUE_VISIBLE)) as u16
}

/// Number of vertical rows reserved inside the prompt box for inline image
/// thumbnails (`0` when Kitty graphics are unavailable or no images are active).
pub fn thumb_height(app: &App) -> u16 {
    if app.image_previews && app.active_image_count() > 0 {
        THUMB_STRIP_ROWS
    } else {
        0
    }
}

struct ScreenLayout {
    sidebar: Option<Rect>,
    header: Rect,
    transcript: Rect,
    queue: Rect,
    input: Rect,
    status: Rect,
}

/// Screen areas: optional left sidebar, main column (header, transcript,
/// queued tray, prompt box), and full-width bottom status bar. Shared by
/// rendering and mouse hit-testing so they cannot drift apart.
fn layout(
    area: Rect,
    sidebar_visible: bool,
    input_lines: usize,
    queue_rows: u16,
    thumb_rows: u16,
) -> ScreenLayout {
    let [body, status] = Layout::vertical([Constraint::Min(5), Constraint::Length(1)]).areas(area);
    let sw = sidebar_width(area, sidebar_visible);
    let (sidebar, main) = if sw > 0 {
        let [side, rest] =
            Layout::horizontal([Constraint::Length(sw), Constraint::Min(1)]).areas(body);
        (Some(side), rest)
    } else {
        (None, body)
    };
    // The prompt box grows with the number of lines typed, up to a cap.
    let rows = (input_lines as u16).min(MAX_INPUT_ROWS);
    let thumbs = if thumb_rows > 0 && area.height >= rows + thumb_rows + 8 {
        thumb_rows
    } else {
        0
    };
    let input_h = rows + thumbs + 2;
    let max_queue = main.height.saturating_sub(input_h + 1 + 3);
    let q = queue_rows.min(max_queue);
    let [header, transcript, queue, input] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(q),
        Constraint::Length(input_h),
    ])
    .areas(main);
    ScreenLayout {
        sidebar,
        header,
        transcript,
        queue,
        input,
        status,
    }
}

/// What is under a mouse position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Sidebar,
    Transcript,
    Input,
    Other,
}

/// The transcript's screen rectangle.
pub fn transcript_area(
    area: Rect,
    sidebar_visible: bool,
    input_lines: usize,
    queue_rows: u16,
    thumb_rows: u16,
) -> Rect {
    layout(area, sidebar_visible, input_lines, queue_rows, thumb_rows).transcript
}

/// Map a terminal cell to the region it falls in, for a terminal of `area`.
pub fn locate(
    area: Rect,
    sidebar_visible: bool,
    input_lines: usize,
    queue_rows: u16,
    thumb_rows: u16,
    col: u16,
    row: u16,
) -> Region {
    let l = layout(area, sidebar_visible, input_lines, queue_rows, thumb_rows);
    let at = |r: Rect| r.contains((col, row).into());
    if l.sidebar.is_some_and(at) {
        Region::Sidebar
    } else if at(l.transcript) {
        Region::Transcript
    } else if at(l.input) {
        Region::Input
    } else {
        Region::Other
    }
}

pub fn render(f: &mut Frame, app: &App) {
    app.cursor_pos.set(None);
    app.visible_links.borrow_mut().clear();
    app.visible_thumbs.borrow_mut().clear();
    app.sidebar_hits.borrow_mut().clear();
    let queue_rows = app.current().map_or(0, queue_height);
    let thumb_rows = thumb_height(app);
    let l = layout(
        f.area(),
        app.sidebar_visible,
        app.input.line_count(),
        queue_rows,
        thumb_rows,
    );
    if let Some(side) = l.sidebar {
        render_sidebar(f, app, side);
    }
    render_header(f, app, l.header);
    render_transcript(f, app, l.transcript);
    if l.queue.height > 0 {
        render_queue(f, app, l.queue);
    }
    render_input(f, app, l.input);
    render_status(f, app, l.status);
    let input = l.input;
    let status = l.status;

    let mut modal_open = false;
    if app.mode == Mode::Picker {
        render_picker(f, app);
        modal_open = true;
    }
    if app.mode == Mode::Model {
        render_models(f, app);
        modal_open = true;
    }
    if app.mode == Mode::Effort {
        render_effort(f, app);
        modal_open = true;
    }
    if app.mode == Mode::SessionModes {
        render_session_mode(f, app);
        modal_open = true;
    }
    if app.mode == Mode::Switcher {
        render_switcher(f, app);
        modal_open = true;
    }
    if app.mode == Mode::Help {
        render_help(f);
        modal_open = true;
    }
    if app.mode == Mode::Rename {
        render_rename(f, app);
        modal_open = true;
    }
    if app.mode == Mode::Task {
        render_task(f, app);
        modal_open = true;
    }
    if app.mode == Mode::History {
        render_history(f, app);
        modal_open = true;
    }
    if app.mode == Mode::Usage {
        render_usage(f, app);
        modal_open = true;
    }
    if let Some(s) = app.current() {
        if s.pending.is_some() {
            render_permission(f, s);
            modal_open = true;
        } else if let Some(req) = &s.pending_question {
            render_question(f, app, s, req);
            modal_open = true;
        }
    }
    if let Some(c) = app.confirm {
        render_confirm(f, c);
        modal_open = true;
    }
    let mut modal_covers_input = modal_open;
    if !modal_open {
        if app.leader && app.leader_hint {
            render_leader_popup(f, app, status);
            modal_open = true;
            modal_covers_input = true;
        } else if let Some(popup) = &app.slash {
            render_slash_popup(f, popup, input);
            modal_open = true;
        } else if let Some(popup) = &app.mention {
            render_mention_popup(f, popup, input);
            modal_open = true;
        }
    }
    if modal_open {
        app.visible_links.borrow_mut().clear();
    }
    if modal_covers_input {
        app.visible_thumbs.borrow_mut().clear();
    }
}

/// Overlay OSC 8 terminal hyperlinks onto the already-drawn cells for `links`,
/// replaying exact cell styles from `buf` and restoring cursor position.
pub fn write_osc8_links<W: Write>(
    out: &mut W,
    links: &[ScreenLink],
    buf: &Buffer,
    cursor: Option<(u16, u16)>,
) -> io::Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    queue!(out, Hide)?;
    for link in links {
        let url = sanitize_osc8_url(&link.url);
        if url.is_empty() || link.width == 0 || link.y >= buf.area.bottom() {
            continue;
        }
        let end_x = link.x.saturating_add(link.width).min(buf.area.right());
        if link.x >= end_x {
            continue;
        }
        queue!(out, MoveTo(link.x, link.y))?;
        write!(out, "\x1b]8;;{url}\x1b\\")?;
        let mut x = link.x;
        while x < end_x {
            let cell = &buf[(x, link.y)];
            let sym = cell.symbol();
            let step = unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
            apply_cell_style(out, cell.fg, cell.bg, cell.modifier)?;
            out.write_all(sym.as_bytes())?;
            x = x.saturating_add(step);
        }
        write!(out, "\x1b]8;;\x1b\\")?;
        queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
    }
    if let Some((cx, cy)) = cursor {
        queue!(out, MoveTo(cx, cy), Show)?;
    }
    out.flush()
}

fn sanitize_osc8_url(url: &str) -> String {
    url.chars().filter(|&c| !c.is_control()).collect()
}

fn to_crossterm_color(c: Color) -> CColor {
    match c {
        Color::Reset => CColor::Reset,
        Color::Black => CColor::Black,
        Color::Red => CColor::DarkRed,
        Color::Green => CColor::DarkGreen,
        Color::Yellow => CColor::DarkYellow,
        Color::Blue => CColor::DarkBlue,
        Color::Magenta => CColor::DarkMagenta,
        Color::Cyan => CColor::DarkCyan,
        Color::Gray => CColor::Grey,
        Color::DarkGray => CColor::DarkGrey,
        Color::LightRed => CColor::Red,
        Color::LightGreen => CColor::Green,
        Color::LightYellow => CColor::Yellow,
        Color::LightBlue => CColor::Blue,
        Color::LightMagenta => CColor::Magenta,
        Color::LightCyan => CColor::Cyan,
        Color::White => CColor::White,
        Color::Indexed(i) => CColor::AnsiValue(i),
        Color::Rgb(r, g, b) => CColor::Rgb { r, g, b },
    }
}

fn apply_cell_style<W: Write>(
    out: &mut W,
    fg: Color,
    bg: Color,
    modifier: Modifier,
) -> io::Result<()> {
    queue!(
        out,
        SetAttribute(Attribute::Reset),
        SetForegroundColor(to_crossterm_color(fg)),
        SetBackgroundColor(to_crossterm_color(bg))
    )?;
    if modifier.contains(Modifier::BOLD) {
        queue!(out, SetAttribute(Attribute::Bold))?;
    }
    if modifier.contains(Modifier::DIM) {
        queue!(out, SetAttribute(Attribute::Dim))?;
    }
    if modifier.contains(Modifier::ITALIC) {
        queue!(out, SetAttribute(Attribute::Italic))?;
    }
    if modifier.contains(Modifier::UNDERLINED) {
        queue!(out, SetAttribute(Attribute::Underlined))?;
    }
    if modifier.contains(Modifier::REVERSED) {
        queue!(out, SetAttribute(Attribute::Reverse))?;
    }
    if modifier.contains(Modifier::CROSSED_OUT) {
        queue!(out, SetAttribute(Attribute::CrossedOut))?;
    }
    Ok(())
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Animated frame for a running turn, advancing every 100ms.
fn spinner(s: &Session) -> &'static str {
    let ms = s.turn_started.map_or(0, |t| t.elapsed().as_millis());
    SPINNER[(ms / 100) as usize % SPINNER.len()]
}

fn spinner_since(started: std::time::Instant) -> &'static str {
    let ms = started.elapsed().as_millis();
    SPINNER[(ms / 100) as usize % SPINNER.len()]
}

fn format_elapsed_age(since: std::time::Instant) -> String {
    let secs = since.elapsed().as_secs();
    if secs < 5 {
        "just now".to_string()
    } else if secs < 60 {
        format!("{secs}s ago")
    } else {
        format!("{}m ago", secs / 60)
    }
}

fn elapsed(s: &Session) -> String {
    let secs = s.turn_started.map_or(0, |t| t.elapsed().as_secs());
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn status_glyph(s: Status) -> (&'static str, Color) {
    match s {
        Status::Dormant => ("○", Color::DarkGray),
        Status::Starting => ("◌", WARN),
        Status::Idle => ("●", OK),
        Status::Running => ("●", ACCENT),
        Status::AwaitingPermission | Status::AwaitingQuestion => ("◆", ASK),
        Status::Failed => ("✗", ERR),
    }
}

fn status_label(s: &Session) -> (String, Color) {
    match s.status {
        Status::Dormant => ("standby".into(), Color::DarkGray),
        Status::Starting => ("starting…".into(), WARN),
        Status::Idle => ("idle".into(), OK),
        Status::Running => (format!("working {}", elapsed(s)), ACCENT),
        Status::AwaitingPermission => ("needs permission".into(), ASK),
        Status::AwaitingQuestion => ("needs answer".into(), ASK),
        Status::Failed => ("failed".into(), ERR),
    }
}

/// Truncate to `width` chars, ending in `…` when cut.
fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn char_width(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
}

fn str_width(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

/// Word-wrap prose to `width` display columns. Words longer than a line are split.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.lines() {
        if raw.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut n = 0;
        for word in raw.split(' ') {
            let wl = str_width(word);
            if n > 0 && n + 1 + wl <= width {
                cur.push(' ');
                cur.push_str(word);
                n += 1 + wl;
                continue;
            }
            if n > 0 {
                out.push(std::mem::take(&mut cur));
                n = 0;
            }
            if wl <= width {
                cur.push_str(word);
                n = wl;
            } else {
                for ch in word.chars() {
                    let cw = char_width(ch);
                    if n > 0 && n + cw > width {
                        out.push(std::mem::take(&mut cur));
                        n = 0;
                    }
                    cur.push(ch);
                    n += cw;
                }
            }
        }
        out.push(cur);
    }
    out
}

/// Wrap editable single-line text to `width` display columns while preserving all
/// spaces so a cursor at the end maps cleanly to the last wrapped row.
fn wrap_input(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0;
    let mut last_space_byte: Option<usize> = None;

    for ch in text.chars() {
        let cw = char_width(ch);
        if cur_w > 0 && cur_w + cw > width {
            if let Some(split_at) = last_space_byte.take() {
                let tail = cur[split_at..].to_string();
                cur.truncate(split_at);
                out.push(cur);
                cur = tail;
                cur_w = str_width(&cur);
            } else {
                out.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            if cur_w > 0 && cur_w + cw > width {
                out.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
        }
        cur.push(ch);
        cur_w += cw;
        if ch == ' ' {
            last_space_byte = Some(cur.len());
        }
    }
    out.push(cur);
    out
}

/// Hard-wrap preformatted text (code) at `width` chars, keeping spaces.
fn wrap_code(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(width)
        .map(|c| c.iter().collect::<String>())
        .collect()
}

fn worktree_state_spans(s: &Session) -> Vec<Span<'static>> {
    let Some(st) = s.worktree_state else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    if st.dirty {
        spans.push(Span::styled(
            " *",
            Style::new().fg(WARN).add_modifier(Modifier::BOLD),
        ));
    }
    if st.commits > 0 {
        spans.push(Span::styled(
            format!(" +{}", st.commits),
            Style::new().fg(OK).add_modifier(Modifier::BOLD),
        ));
    }
    spans
}

/// Format a token count compactly (`450`, `1.2k`, `45k`, `200k`, `1.2M`).
pub fn format_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 9_950 {
        let tenths = (n + 50) / 100;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 {
            format!("{whole}k")
        } else {
            format!("{whole}.{frac}k")
        }
    } else if n < 999_500 {
        format!("{}k", (n + 500) / 1_000)
    } else {
        let tenths = (n + 50_000) / 100_000;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 {
            format!("{whole}M")
        } else {
            format!("{whole}.{frac}M")
        }
    }
}

fn format_tokens_exact(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Format context window utilization as a compact percentage (`0%`, `<1%`, `42%`).
pub fn format_pct(used: u64, size: u64) -> String {
    if size == 0 || used == 0 {
        return "0%".to_string();
    }
    let pct = (used as f64 / size as f64) * 100.0;
    if pct < 0.5 {
        "<1%".to_string()
    } else {
        format!("{:.0}%", pct.round())
    }
}

/// Format a session cost (`$0.14`, `$0.004`, `0.14 EUR`).
pub fn format_cost(cost: &CostInfo) -> String {
    if cost.currency.eq_ignore_ascii_case("USD") {
        if cost.amount > 0.0 && cost.amount < 0.01 {
            format!("${:.3}", cost.amount)
        } else {
            format!("${:.2}", cost.amount)
        }
    } else {
        format!("{:.2} {}", cost.amount, cost.currency)
    }
}

/// One-line usage summary suitable for CLI stderr output.
pub fn format_usage_summary(usage: &SessionUsage) -> Option<String> {
    if let (Some(used), Some(size)) = (usage.context_used, usage.context_size.filter(|&s| s > 0)) {
        let mut s = format!(
            "{} ({}/{})",
            format_pct(used, size),
            format_tokens(used),
            format_tokens(size)
        );
        if let Some(cost) = &usage.cost {
            s.push_str(&format!(" · {}", format_cost(cost)));
        }
        return Some(s);
    }
    let mut parts = Vec::new();
    if let Some(tok) = &usage.tokens {
        parts.push(format!("{} tok", format_tokens(tok.total_tokens)));
    }
    if let Some(cost) = &usage.cost {
        parts.push(format_cost(cost));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn context_color(pct: f64) -> Color {
    if pct >= 80.0 {
        ERR
    } else if pct >= 60.0 {
        WARN
    } else {
        OK
    }
}

fn quota_color(remaining_pct: f64) -> Color {
    if remaining_pct <= 15.0 {
        ERR
    } else if remaining_pct <= 35.0 {
        WARN
    } else {
        OK
    }
}

fn context_bar_spans(pct: f64, width: usize) -> Vec<Span<'static>> {
    let clamped = pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width - filled;
    let color = context_color(pct);
    let mut spans = Vec::with_capacity(2);
    if filled > 0 {
        spans.push(Span::styled("█".repeat(filled), Style::new().fg(color)));
    }
    if empty > 0 {
        spans.push(Span::styled("░".repeat(empty), DIM));
    }
    spans
}

fn bracketed_bar_spans(pct: f64, width: usize, color: Color) -> Vec<Span<'static>> {
    let clamped = pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width - filled;
    let mut spans = Vec::with_capacity(4);
    spans.push(Span::styled("[", DIM));
    if filled > 0 {
        spans.push(Span::styled("█".repeat(filled), Style::new().fg(color)));
    }
    if empty > 0 {
        spans.push(Span::styled("░".repeat(empty), DIM));
    }
    spans.push(Span::styled("]", DIM));
    spans
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.chars().count()).sum()
}

fn format_cache_remaining(rem: std::time::Duration) -> String {
    let secs = rem.as_secs().max(1);
    if secs >= 10 * 60 {
        format!("{}m", (secs + 30) / 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn cache_border_badge(status: CacheStatus) -> (String, Style) {
    match status {
        CacheStatus::Warm { remaining, .. } => {
            let style = if remaining.as_secs() < 60 {
                Style::new().fg(WARN)
            } else {
                DIM
            };
            (
                format!("cache {}", format_cache_remaining(remaining)),
                style,
            )
        }
        CacheStatus::Expired {
            by_model_switch: true,
            ..
        } => ("cache cold".to_string(), Style::new().fg(WARN)),
        CacheStatus::Expired {
            by_model_switch: false,
            ..
        } => ("cache expired".to_string(), Style::new().fg(WARN)),
    }
}

fn uncached_border_badge(tok: &TokenUsage) -> Option<(String, Style)> {
    let uncached = tok.uncached_input_tokens()?;
    let total_input = tok.total_input_tokens();
    let style = if uncached >= 10_000 && uncached.saturating_mul(2) >= total_input {
        Style::new().fg(WARN)
    } else {
        DIM
    };
    Some((format!("uncached {}", format_tokens(uncached)), style))
}

/// Right-aligned context/usage gauge for the prompt box border, degrading
/// gracefully as terminal width shrinks.
fn prompt_usage_title(usage: &SessionUsage, max_width: usize) -> Option<Line<'static>> {
    if max_width < 8 {
        return None;
    }
    let uncached_badge = usage.tokens.as_ref().and_then(uncached_border_badge);
    let cache_badge = usage.cache.status().map(cache_border_badge);
    if let (Some(used), Some(size)) = (usage.context_used, usage.context_size.filter(|&s| s > 0)) {
        let pct = (used as f64 / size as f64) * 100.0;
        let color = context_color(pct);
        let pct_style = if pct >= 80.0 {
            Style::new().fg(color).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(color)
        };
        let pct_str = format_pct(used, size);
        let tok_str = format!(" · {}/{}", format_tokens(used), format_tokens(size));
        let cost_str = usage
            .cost
            .as_ref()
            .map(|c| format!(" · {}", format_cost(c)));

        let build = |with_bar: bool,
                     with_tok: bool,
                     with_cost: bool,
                     with_uncached: bool,
                     with_cache: bool|
         -> Vec<Span<'static>> {
            let mut spans = vec![Span::styled(" ctx ", DIM)];
            if with_bar {
                spans.extend(context_bar_spans(pct, 8));
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(pct_str.clone(), pct_style));
            if with_tok {
                spans.push(Span::styled(tok_str.clone(), DIM));
            }
            if with_cost {
                if let Some(c) = &cost_str {
                    spans.push(Span::styled(c.clone(), DIM));
                }
            }
            if with_uncached {
                if let Some((text, style)) = &uncached_badge {
                    spans.push(Span::styled(" · ", DIM));
                    spans.push(Span::styled(text.clone(), *style));
                }
            }
            if with_cache {
                if let Some((text, style)) = &cache_badge {
                    spans.push(Span::styled(" · ", DIM));
                    spans.push(Span::styled(text.clone(), *style));
                }
            }
            spans.push(Span::raw(" "));
            spans
        };

        let has_cost = cost_str.is_some();
        let has_uncached = uncached_badge.is_some();
        let has_cache = cache_badge.is_some();
        let candidates = [
            (true, true, has_cost, has_uncached, has_cache),
            (true, true, false, has_uncached, has_cache),
            (true, true, has_cost, has_uncached, false),
            (true, true, false, has_uncached, false),
            (true, true, has_cost, false, has_cache),
            (true, true, false, false, has_cache),
            (true, true, has_cost, false, false),
            (true, true, false, false, false),
            (true, false, false, has_uncached, has_cache),
            (true, false, false, false, has_cache),
            (true, false, false, has_uncached, false),
            (true, false, false, false, false),
            (false, false, false, false, false),
        ];
        for (bar, tok, cost, uncached, cache) in candidates {
            let spans = build(bar, tok, cost, uncached, cache);
            if spans_width(&spans) <= max_width {
                return Some(Line::from(spans));
            }
        }
        return None;
    }

    let tok_part = usage
        .tokens
        .as_ref()
        .map(|t| format!("tok {}", format_tokens(t.total_tokens)));
    let cost_part = usage.cost.as_ref().map(format_cost);
    let build_fallback = |with_tok: bool,
                          with_cost: bool,
                          with_uncached: bool,
                          with_cache: bool|
     -> Vec<Span<'static>> {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut push_part = |text: String, style: Style| {
            if spans.is_empty() {
                spans.push(Span::raw(" "));
            } else {
                spans.push(Span::styled(" · ", DIM));
            }
            spans.push(Span::styled(text, style));
        };
        if with_tok {
            if let Some(t) = &tok_part {
                push_part(t.clone(), DIM);
            }
        }
        if with_cost {
            if let Some(c) = &cost_part {
                push_part(c.clone(), DIM);
            }
        }
        if with_uncached {
            if let Some((text, style)) = &uncached_badge {
                push_part(text.clone(), *style);
            }
        }
        if with_cache {
            if let Some((text, style)) = &cache_badge {
                push_part(text.clone(), *style);
            }
        }
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans
    };
    let has_tok = tok_part.is_some();
    let has_cost = cost_part.is_some();
    let has_uncached = uncached_badge.is_some();
    let has_cache = cache_badge.is_some();
    let candidates = [
        (has_tok, has_cost, has_uncached, has_cache),
        (has_tok, false, has_uncached, has_cache),
        (has_tok, has_cost, has_uncached, false),
        (has_tok, false, has_uncached, false),
        (has_tok, has_cost, false, has_cache),
        (has_tok, false, false, has_cache),
        (has_tok, has_cost, false, false),
        (has_tok, false, false, false),
        (false, false, has_uncached, has_cache),
        (false, false, false, has_cache),
        (false, false, has_uncached, false),
        (false, has_cost, false, false),
    ];
    for (tok, cost, uncached, cache) in candidates {
        let spans = build_fallback(tok, cost, uncached, cache);
        if !spans.is_empty() && spans_width(&spans) <= max_width {
            return Some(Line::from(spans));
        }
    }
    None
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| str_width(s.content.as_ref())).sum()
}

/// Truncate a sequence of styled spans to `max_width` display columns,
/// appending `…` if any text had to be cut.
fn truncate_spans<'a>(spans: Vec<Span<'a>>, max_width: usize) -> Vec<Span<'a>> {
    if max_width == 0 {
        return Vec::new();
    }
    if spans_display_width(&spans) <= max_width {
        return spans;
    }
    let limit = max_width.saturating_sub(1);
    let mut out = Vec::new();
    let mut used = 0;
    for span in spans {
        let mut buf = String::new();
        for ch in span.content.chars() {
            let cw = char_width(ch);
            if used + cw > limit {
                if !buf.is_empty() {
                    out.push(Span::styled(buf, span.style));
                }
                out.push(Span::styled("…", DIM));
                return out;
            }
            buf.push(ch);
            used += cw;
        }
        if !buf.is_empty() {
            out.push(Span::styled(buf, span.style));
        }
    }
    out.push(Span::styled("…", DIM));
    out
}

fn pr_badge_span(pr: &PrInfo) -> Span<'static> {
    let (label, style) = match pr.state {
        PrState::Merged => (
            format!("#{} merged", pr.number),
            Style::new().fg(ASK).add_modifier(Modifier::BOLD),
        ),
        PrState::Closed => (format!("#{} closed", pr.number), Style::new().fg(ERR)),
        PrState::Draft => (format!("#{} draft", pr.number), Style::new().fg(WARN)),
        PrState::Open => {
            if pr.checks == Some(ChecksState::Failing)
                || pr.review == Some(ReviewState::ChangesRequested)
            {
                (
                    format!("#{} ✕", pr.number),
                    Style::new().fg(ERR).add_modifier(Modifier::BOLD),
                )
            } else if pr.review == Some(ReviewState::Approved) {
                (
                    format!("#{} ✓", pr.number),
                    Style::new().fg(OK).add_modifier(Modifier::BOLD),
                )
            } else if pr.checks == Some(ChecksState::Pending) {
                (format!("#{} …", pr.number), Style::new().fg(WARN))
            } else {
                (format!("#{} open", pr.number), Style::new().fg(OK))
            }
        }
    };
    Span::styled(label, style)
}

fn short_agent_id(id: &str) -> &str {
    match id {
        "antigravity" => "agy",
        other => other,
    }
}

fn dir_basename(path: &Path) -> Option<String> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

fn session_sidebar_title(s: &Session) -> String {
    if let Some(label) = &s.label {
        return label.clone();
    }
    if let Some(task) = &s.task {
        return format!("[{task}]");
    }
    for e in &s.entries {
        if let Entry::User(text) = e {
            let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !clean.is_empty() {
                return clean;
            }
        }
    }
    s.spec.name.to_string()
}

fn render_sidebar(f: &mut Frame, app: &App, area: Rect) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    let focused = app.mode == Mode::Sidebar;
    let border_style = if focused {
        Style::new().fg(ACCENT)
    } else {
        DIM
    };
    // Draw a slim 1-cell vertical divider on the right edge of the sidebar.
    let divider_x = area.right().saturating_sub(1);
    for y in area.y..area.bottom() {
        f.render_widget(
            Paragraph::new(Line::styled("│", border_style)),
            Rect {
                x: divider_x,
                y,
                width: 1,
                height: 1,
            },
        );
    }

    let content_w = area.width.saturating_sub(1);
    let inner_w = content_w as usize;

    // Row 0: title on left, clickable [repo]/[all] scope pill on right.
    let scope_text = if app.sidebar_all_repos {
        "[all]"
    } else {
        "[repo]"
    };
    let scope_w = str_width(scope_text);
    let scope_style = if app.sidebar_all_repos {
        Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        DIM
    };
    let title_style = if focused {
        Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        BOLD
    };
    let header_area = Rect {
        x: area.x,
        y: area.y,
        width: content_w,
        height: 1,
    };
    let title_text = " sessions";
    let pad = inner_w.saturating_sub(str_width(title_text) + scope_w + 1);
    let header_line = Line::from(vec![
        Span::styled(title_text, title_style),
        Span::raw(" ".repeat(pad)),
        Span::styled(scope_text, scope_style),
        Span::raw(" "),
    ]);
    f.render_widget(Paragraph::new(header_line), header_area);
    let pill_x = area
        .x
        .saturating_add(inner_w.saturating_sub(scope_w + 1) as u16);
    app.sidebar_hits.borrow_mut().push(SidebarHit {
        x_start: pill_x,
        x_end: pill_x.saturating_add(scope_w as u16),
        y_start: area.y,
        y_end: area.y.saturating_add(1),
        action: SidebarHitAction::ToggleScope,
    });

    // Bottom row: subtle keyboard hint.
    let footer_y = area.bottom().saturating_sub(1);
    let footer_text = if focused {
        " ⏎ open · Tab · R · Esc"
    } else {
        " ␣b hide · ␣B focus"
    };
    let footer_area = Rect {
        x: area.x,
        y: footer_y,
        width: content_w,
        height: 1,
    };
    f.render_widget(
        Paragraph::new(Line::styled(fit(footer_text, inner_w), DIM)),
        footer_area,
    );

    let list_area = Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: content_w,
        height: area.height.saturating_sub(2),
    };
    if list_area.height == 0 {
        return;
    }

    let active_order = app.sidebar_active_order();
    let recent_indices = app.sidebar_recent_indices();
    let items = app.sidebar_items();
    let focused_item = focused
        .then(|| items.get(app.sidebar_cursor).cloned())
        .flatten();

    struct Row {
        line: Line<'static>,
        hit: Option<SidebarHitAction>,
    }

    let mut rows: Vec<Row> = Vec::new();
    let mut focused_row_range: Option<(usize, usize)> = None;
    let now_ms = u128::from(crate::store::now_millis());

    let push_sep = |spans: &mut Vec<Span<'static>>| {
        if spans.len() > 1 {
            spans.push(Span::styled(" · ", DIM));
        }
    };

    if !active_order.is_empty() {
        rows.push(Row {
            line: Line::styled(
                format!(" ACTIVE ({})", active_order.len()),
                Style::new()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
            hit: None,
        });
        for &si in &active_order {
            let s = &app.sessions[si];
            let is_current = si == app.selected;
            let is_cursor = focused_item == Some(SidebarItem::Active(si));
            let row_bg = if is_cursor {
                Style::new().bg(SELECTED_BG)
            } else {
                Style::default()
            };
            let prefix = if is_cursor {
                Span::styled("▌", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))
            } else if is_current {
                Span::styled("▎", Style::new().fg(ACCENT))
            } else {
                Span::raw(" ")
            };
            let (base_glyph, base_color) = status_glyph(s.status);
            let (glyph, glyph_style) = if matches!(
                s.status,
                Status::AwaitingPermission | Status::AwaitingQuestion
            ) {
                ("◆ ", Style::new().fg(ASK).add_modifier(Modifier::BOLD))
            } else if s.attention {
                ("★ ", Style::new().fg(OK).add_modifier(Modifier::BOLD))
            } else if s.status == Status::Running {
                // Static spinner frame string owned per line below.
                (spinner(s), Style::new().fg(ACCENT))
            } else if s.status == Status::Idle && is_current {
                ("● ", Style::new().fg(ACCENT))
            } else {
                (base_glyph, Style::new().fg(base_color))
            };
            let glyph_text = if glyph.ends_with(' ') {
                glyph.to_string()
            } else {
                format!("{glyph} ")
            };
            let title_budget = inner_w.saturating_sub(4);
            let title = fit(&session_sidebar_title(s), title_budget);
            let title_style = if is_current || is_cursor {
                BOLD
            } else {
                Style::default()
            };
            let line1 = Line::from(vec![
                prefix,
                Span::styled(glyph_text, glyph_style),
                Span::styled(title, title_style),
            ])
            .style(row_bg);

            // Line 2: urgent live state, PR/merge badge, worktree state, agent, repo.
            let mut sub: Vec<Span<'static>> = vec![Span::raw("   ")];
            match s.status {
                Status::AwaitingPermission => {
                    push_sep(&mut sub);
                    sub.push(Span::styled(
                        "perm!",
                        Style::new().fg(ASK).add_modifier(Modifier::BOLD),
                    ));
                }
                Status::AwaitingQuestion => {
                    push_sep(&mut sub);
                    sub.push(Span::styled(
                        "input!",
                        Style::new().fg(ASK).add_modifier(Modifier::BOLD),
                    ));
                }
                Status::Running => {
                    push_sep(&mut sub);
                    sub.push(Span::styled(elapsed(s), Style::new().fg(ACCENT)));
                }
                Status::Failed => {
                    push_sep(&mut sub);
                    sub.push(Span::styled("failed", Style::new().fg(ERR)));
                }
                Status::Starting => {
                    push_sep(&mut sub);
                    sub.push(Span::styled("starting", Style::new().fg(WARN)));
                }
                Status::Dormant => {
                    push_sep(&mut sub);
                    sub.push(Span::styled("standby", DIM));
                }
                Status::Idle if s.attention => {
                    push_sep(&mut sub);
                    sub.push(Span::styled(
                        "done",
                        Style::new().fg(OK).add_modifier(Modifier::BOLD),
                    ));
                }
                Status::Idle => {}
            }

            let branch_st = app.branch_statuses.get(&s.key);
            if let Some(pr) = app.session_pr(&s.key, s.pr.as_ref()) {
                push_sep(&mut sub);
                sub.push(pr_badge_span(pr));
            } else if branch_st.is_some_and(|b| b.merged_locally) {
                push_sep(&mut sub);
                sub.push(Span::styled(
                    "merged",
                    Style::new().fg(ASK).add_modifier(Modifier::BOLD),
                ));
            }

            let dirty = s
                .worktree_state
                .map(|ws| ws.dirty)
                .or_else(|| branch_st.map(|b| b.dirty))
                .unwrap_or(false);
            let commits = s
                .worktree_state
                .map(|ws| ws.commits)
                .or_else(|| branch_st.map(|b| b.commits_ahead))
                .unwrap_or(0);
            if dirty || commits > 0 {
                push_sep(&mut sub);
                if dirty {
                    sub.push(Span::styled("*", Style::new().fg(WARN)));
                    if commits > 0 {
                        sub.push(Span::raw(" "));
                    }
                }
                if commits > 0 {
                    sub.push(Span::styled(format!("+{commits}"), Style::new().fg(ACCENT)));
                }
            }

            push_sep(&mut sub);
            sub.push(Span::styled(short_agent_id(s.spec.id).to_string(), DIM));

            if app.sidebar_all_repos {
                let origin = s.origin_cwd().unwrap_or_else(|| app.cwd());
                if !app.is_in_current_repo(origin, s.worktree.as_ref()) {
                    if let Some(name) = dir_basename(origin) {
                        push_sep(&mut sub);
                        sub.push(Span::styled(name, DIM));
                    }
                }
            }

            let line2 = Line::from(truncate_spans(sub, inner_w.saturating_sub(1))).style(row_bg);
            let start = rows.len();
            let action = Some(SidebarHitAction::Active(si));
            rows.push(Row {
                line: line1,
                hit: action.clone(),
            });
            rows.push(Row {
                line: line2,
                hit: action,
            });
            if is_cursor {
                focused_row_range = Some((start, rows.len()));
            }
        }
    }

    if !recent_indices.is_empty() {
        if !rows.is_empty() {
            rows.push(Row {
                line: Line::from(""),
                hit: None,
            });
        }
        rows.push(Row {
            line: Line::styled(
                format!(" RECENT ({})", recent_indices.len()),
                Style::new()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
            hit: None,
        });
        for &ri in &recent_indices {
            let Some(item) = app.sidebar_recent.get(ri) else {
                continue;
            };
            let rec = &item.record;
            let is_cursor = focused_item == Some(SidebarItem::Recent(ri));
            let row_bg = if is_cursor {
                Style::new().bg(SELECTED_BG)
            } else {
                Style::default()
            };
            let prefix = if is_cursor {
                Span::styled("▌", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))
            } else {
                Span::raw(" ")
            };
            let glyph = if rec.session_id.is_some() {
                Span::styled("○ ", DIM)
            } else {
                Span::styled("◌ ", DIM)
            };
            let raw_title = rec
                .label
                .as_deref()
                .filter(|l| !l.trim().is_empty())
                .map(ToString::to_string)
                .or_else(|| rec.task.as_ref().map(|t| format!("[{t}]")))
                .or_else(|| (!item.preview.is_empty()).then(|| item.preview.clone()))
                .unwrap_or_else(|| {
                    crate::agent::find(&rec.agent)
                        .map_or(rec.agent.as_str(), |s| s.name)
                        .to_string()
                });
            let title_budget = inner_w.saturating_sub(4);
            let title_style = if is_cursor { BOLD } else { Style::default() };
            let line1 = Line::from(vec![
                prefix,
                glyph,
                Span::styled(fit(&raw_title, title_budget), title_style),
            ])
            .style(row_bg);

            let mut sub: Vec<Span<'static>> = vec![Span::raw("   ")];
            let branch_st = app.branch_statuses.get(&item.key);
            if let Some(pr) = app.session_pr(&item.key, rec.pr.as_ref()) {
                push_sep(&mut sub);
                sub.push(pr_badge_span(pr));
            } else if branch_st.is_some_and(|b| b.merged_locally) {
                push_sep(&mut sub);
                sub.push(Span::styled(
                    "merged",
                    Style::new().fg(ASK).add_modifier(Modifier::BOLD),
                ));
            }
            push_sep(&mut sub);
            sub.push(Span::styled(short_agent_id(&rec.agent).to_string(), DIM));
            if app.sidebar_all_repos && !app.is_in_current_repo(&rec.cwd, rec.worktree.as_ref()) {
                if let Some(name) = dir_basename(&rec.cwd) {
                    push_sep(&mut sub);
                    sub.push(Span::styled(name, DIM));
                }
            }
            let age = format_age(rec.effective_updated_at(&item.key), now_ms);
            if !age.is_empty() {
                push_sep(&mut sub);
                sub.push(Span::styled(age, DIM));
            }

            let line2 = Line::from(truncate_spans(sub, inner_w.saturating_sub(1))).style(row_bg);
            let start = rows.len();
            let action = Some(SidebarHitAction::Recent(item.key.clone()));
            rows.push(Row {
                line: line1,
                hit: action.clone(),
            });
            rows.push(Row {
                line: line2,
                hit: action,
            });
            if is_cursor {
                focused_row_range = Some((start, rows.len()));
            }
        }
    }

    if rows.is_empty() {
        app.sidebar_max_scroll.set(0);
        app.sidebar_scroll.set(0);
        let mut empty = vec![Line::styled(" no sessions yet", DIM)];
        if !app.sidebar_all_repos && !app.sidebar_recent.is_empty() {
            empty.push(Line::styled(" Tab for all repos", DIM));
        }
        f.render_widget(Paragraph::new(empty), list_area);
        return;
    }

    let view_h = list_area.height as usize;
    let total_rows = rows.len();
    let max_scroll = total_rows.saturating_sub(view_h).min(u16::MAX as usize) as u16;
    app.sidebar_max_scroll.set(max_scroll);

    let mut scroll = app.sidebar_scroll.get().min(max_scroll) as usize;
    if let Some((start, end)) = focused_row_range {
        if start < scroll {
            scroll = start;
        } else if end > scroll + view_h {
            scroll = end.saturating_sub(view_h);
        }
    }
    let scroll_u16 = (scroll.min(max_scroll as usize)) as u16;
    app.sidebar_scroll.set(scroll_u16);

    let visible_end = (scroll + view_h).min(total_rows);
    let mut hits = app.sidebar_hits.borrow_mut();
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(visible_end - scroll);
    for (offset, row) in rows[scroll..visible_end].iter().enumerate() {
        let screen_y = list_area.y.saturating_add(offset as u16);
        if let Some(action) = &row.hit {
            hits.push(SidebarHit {
                x_start: list_area.x,
                x_end: list_area.right(),
                y_start: screen_y,
                y_end: screen_y.saturating_add(1),
                action: action.clone(),
            });
        }
        lines.push(row.line.clone());
    }
    f.render_widget(Paragraph::new(lines), list_area);
}

fn render_header(f: &mut Frame, app: &App, area: Rect) {
    let Some(s) = app.current() else { return };

    let waiting = app
        .sessions
        .iter()
        .enumerate()
        .filter(|(i, s)| {
            *i != app.selected
                && matches!(
                    s.status,
                    Status::AwaitingPermission | Status::AwaitingQuestion
                )
        })
        .count();
    let done = app
        .sessions
        .iter()
        .enumerate()
        .filter(|(i, s)| {
            *i != app.selected
                && s.attention
                && !matches!(
                    s.status,
                    Status::AwaitingPermission | Status::AwaitingQuestion
                )
        })
        .count();

    let mut right: Vec<Span<'static>> = Vec::new();
    let push_sep = |v: &mut Vec<Span<'static>>| {
        if !v.is_empty() {
            v.push(Span::raw("  "));
        }
    };
    if app.scroll > 0 {
        push_sep(&mut right);
        right.push(Span::styled("↓ scrolled", Style::new().fg(WARN)));
    }
    if waiting > 0 {
        push_sep(&mut right);
        right.push(Span::styled(
            format!(" ◆ {waiting} waiting "),
            Style::new()
                .fg(Color::Black)
                .bg(ASK)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if done > 0 {
        push_sep(&mut right);
        right.push(Span::styled(
            format!(" ★ {done} done "),
            Style::new()
                .fg(Color::Black)
                .bg(OK)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if s.status != Status::Idle {
        push_sep(&mut right);
        if s.status == Status::Running {
            right.push(Span::styled(
                format!("{} working {}", spinner(s), elapsed(s)),
                Style::new().fg(ACCENT),
            ));
        } else {
            let (label, color) = status_label(s);
            right.push(Span::styled(label, Style::new().fg(color)));
        }
    }
    if !right.is_empty() {
        right.push(Span::raw("  "));
    }

    let mut left: Vec<Span<'static>> = vec![Span::raw("  ")];
    if let Some(task) = &s.task {
        left.push(Span::styled(
            format!("[{task}] "),
            Style::new().fg(ASK).add_modifier(Modifier::BOLD),
        ));
    }
    match &s.label {
        Some(label) => {
            left.push(Span::styled(label.clone(), BOLD));
            left.push(Span::styled(format!(" · {}", s.spec.name), DIM));
        }
        None => {
            left.push(Span::styled(s.spec.name, BOLD));
        }
    }
    if let Some(w) = &s.worktree {
        left.push(Span::styled(format!("  ⎇ {}", w.branch), DIM));
        left.extend(worktree_state_spans(s));
    } else if let Some(origin) = s.origin_cwd().filter(|c| *c != app.cwd()) {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        left.push(Span::styled(
            format!("  {}", format_cwd(origin, home.as_deref())),
            DIM,
        ));
    }
    let mut pr_link: Option<(usize, usize, String)> = None;
    if let Some(pr) = app.session_pr(&s.key, s.pr.as_ref()) {
        left.push(Span::raw("  "));
        let start_col = spans_display_width(&left);
        let badge = pr_badge_span(pr);
        let badge_w = str_width(badge.content.as_ref());
        left.push(badge);
        if let Some(url) = &pr.url {
            pr_link = Some((start_col, badge_w, url.clone()));
        }
    } else if app
        .branch_statuses
        .get(&s.key)
        .is_some_and(|b| b.merged_locally)
    {
        left.push(Span::raw("  "));
        left.push(Span::styled(
            "merged",
            Style::new().fg(ASK).add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(m) = s.model_name() {
        left.push(Span::styled(format!(" · {m}"), DIM));
    }
    if let Some(e) = s.effort_name() {
        left.push(Span::styled(format!(" · {e}"), DIM));
    }
    if let (Some(mode_id), Some(mode_name)) = (s.session_mode(), s.session_mode_name()) {
        left.push(Span::styled(
            format!(" · {mode_name}"),
            session_mode_style(mode_id, &mode_name),
        ));
    }
    if app.show_trace {
        left.push(Span::styled(" · full trace", Style::new().fg(ACCENT)));
    }

    let right_w = spans_display_width(&right);
    let left_budget = if right_w == 0 {
        area.width as usize
    } else {
        (area.width as usize).saturating_sub(right_w + 1)
    };
    let left = truncate_spans(left, left_budget);
    if let Some((start_col, badge_w, url)) = pr_link {
        if badge_w > 0 && start_col + badge_w <= left_budget {
            app.visible_links.borrow_mut().push(ScreenLink {
                x: area.x.saturating_add(start_col as u16),
                y: area.y,
                width: badge_w as u16,
                url,
            });
        }
    }
    f.render_widget(Paragraph::new(Line::from(left)), area);
    if !right.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(right)).alignment(Alignment::Right),
            area,
        );
    }
}

fn tool_glyph(s: &Session, status: &str) -> (&'static str, Color) {
    match status {
        "completed" => ("✓", OK),
        "failed" => ("✗", ERR),
        _ if s.status == Status::Running => (spinner(s), WARN),
        _ => ("○", WARN),
    }
}

enum DiffLine<'a> {
    Context(&'a str),
    Removed(&'a str),
    Added(&'a str),
}

/// Compute a compact line diff between optional `old` and `new`, keeping up to
/// a couple of unchanged context lines around the changed span so large-file
/// edits always show the actual changes before hitting the display cap.
fn diff_lines<'a>(old: Option<&'a str>, new: &'a str) -> Vec<DiffLine<'a>> {
    const CONTEXT: usize = 2;
    const MAX_LCS_CELLS: usize = 20_000;

    let new_lines: Vec<&str> = new.lines().collect();
    let Some(old) = old.filter(|s| !s.is_empty()) else {
        return new_lines.into_iter().map(DiffLine::Added).collect();
    };
    let old_lines: Vec<&str> = old.lines().collect();

    let prefix = old_lines
        .iter()
        .zip(new_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let old_rem = &old_lines[prefix..];
    let new_rem = &new_lines[prefix..];
    let suffix = old_rem
        .iter()
        .rev()
        .zip(new_rem.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    let old_mid = &old_rem[..old_rem.len() - suffix];
    let new_mid = &new_rem[..new_rem.len() - suffix];

    if old_mid.is_empty() && new_mid.is_empty() {
        return old_lines.into_iter().map(DiffLine::Context).collect();
    }

    let mut out = Vec::new();
    let ctx_start = prefix.saturating_sub(CONTEXT);
    for &l in &old_lines[ctx_start..prefix] {
        out.push(DiffLine::Context(l));
    }

    let m = old_mid.len();
    let n = new_mid.len();
    if m.saturating_mul(n) <= MAX_LCS_CELLS {
        // Bottom-up LCS table so a forward walk emits removals before additions.
        let cols = n + 1;
        let mut dp = vec![0usize; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if old_mid[i] == new_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < m || j < n {
            if i < m && j < n && old_mid[i] == new_mid[j] {
                out.push(DiffLine::Context(old_mid[i]));
                i += 1;
                j += 1;
            } else if i < m && (j == n || dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)]) {
                out.push(DiffLine::Removed(old_mid[i]));
                i += 1;
            } else {
                out.push(DiffLine::Added(new_mid[j]));
                j += 1;
            }
        }
    } else {
        out.extend(old_mid.iter().copied().map(DiffLine::Removed));
        out.extend(new_mid.iter().copied().map(DiffLine::Added));
    }

    let suffix_start = old_lines.len() - suffix;
    let ctx_end = (suffix_start + CONTEXT).min(old_lines.len());
    for &l in &old_lines[suffix_start..ctx_end] {
        out.push(DiffLine::Context(l));
    }
    out
}

fn render_tool_detail(detail: &[ToolContent], width: usize, out: &mut Vec<Line<'static>>) {
    let body = width.saturating_sub(6).max(1);
    for item in detail {
        match item {
            ToolContent::Diff {
                path,
                old_text,
                new_text,
            } => {
                if !path.is_empty() {
                    out.push(Line::styled(format!("    ┄ {}", fit(path, body)), DIM));
                }
                let mut rendered: Vec<Line<'static>> = Vec::new();
                for dl in diff_lines(old_text.as_deref(), new_text) {
                    let (first_gutter, style, text) = match dl {
                        DiffLine::Removed(s) => ("    - ", Style::new().fg(ERR), s),
                        DiffLine::Added(s) => ("    + ", Style::new().fg(OK), s),
                        DiffLine::Context(s) => ("      ", DIM, s),
                    };
                    for (idx, chunk) in wrap_code(text, body).into_iter().enumerate() {
                        let gutter = if idx == 0 { first_gutter } else { "      " };
                        rendered.push(Line::styled(format!("{gutter}{chunk}"), style));
                    }
                }
                let total = rendered.len();
                out.extend(rendered.into_iter().take(MAX_TOOL_DIFF_LINES));
                if total > MAX_TOOL_DIFF_LINES {
                    let more = total - MAX_TOOL_DIFF_LINES;
                    out.push(Line::styled(format!("    … (+{more} more lines)"), DIM));
                }
            }
            ToolContent::Text(t) => {
                let wrapped = wrap(t, body);
                let total = wrapped.len();
                for l in wrapped.into_iter().take(MAX_TOOL_TEXT_LINES) {
                    out.push(Line::from(vec![
                        Span::styled("    │ ", DIM),
                        Span::styled(l, Style::new().fg(CODE_FG)),
                    ]));
                }
                if total > MAX_TOOL_TEXT_LINES {
                    let more = total - MAX_TOOL_TEXT_LINES;
                    out.push(Line::styled(format!("    … (+{more} more lines)"), DIM));
                }
            }
        }
    }
}

struct TranscriptOutput {
    lines: Vec<Line<'static>>,
    links: Vec<markdown::LinkSpan>,
    toggles: Vec<(usize, usize)>,
}

fn is_trace_entry(e: &Entry) -> bool {
    matches!(e, Entry::Thought(_) | Entry::Tool { .. })
}

fn is_meaningful_trace_entry(e: &Entry) -> bool {
    match e {
        Entry::Thought(t) => !t.trim().is_empty(),
        Entry::Tool { .. } => true,
        _ => false,
    }
}

struct TraceStats<'a> {
    thought_entries: usize,
    thought_lines: usize,
    tool_count: usize,
    failed_tools: usize,
    active_tools: usize,
    any_tool_detail: bool,
    single_tool: Option<(&'a str, &'a str, &'a str, &'a [ToolContent])>,
    kinds: Vec<(&'a str, usize)>,
}

impl TraceStats<'_> {
    fn is_empty(&self) -> bool {
        self.thought_entries == 0 && self.tool_count == 0
    }

    fn is_collapsible(&self) -> bool {
        self.thought_entries > 0
            || self.tool_count > 1
            || (self.tool_count == 1 && self.any_tool_detail)
    }
}

fn collect_trace_stats(entries: &[Entry]) -> TraceStats<'_> {
    let mut stats = TraceStats {
        thought_entries: 0,
        thought_lines: 0,
        tool_count: 0,
        failed_tools: 0,
        active_tools: 0,
        any_tool_detail: false,
        single_tool: None,
        kinds: Vec::new(),
    };
    for e in entries {
        match e {
            Entry::Thought(t) => {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    stats.thought_entries += 1;
                    stats.thought_lines += trimmed.lines().count().max(1);
                }
            }
            Entry::Tool {
                title,
                kind,
                status,
                detail,
                ..
            } => {
                stats.tool_count += 1;
                if status == "failed" {
                    stats.failed_tools += 1;
                } else if status != "completed" {
                    stats.active_tools += 1;
                }
                if !detail.is_empty() {
                    stats.any_tool_detail = true;
                }
                if stats.tool_count == 1 {
                    stats.single_tool = Some((title, kind, status, detail));
                } else {
                    stats.single_tool = None;
                }
                if !kind.is_empty() {
                    if let Some((_, count)) = stats.kinds.iter_mut().find(|(k, _)| *k == kind) {
                        *count += 1;
                    } else {
                        stats.kinds.push((kind, 1));
                    }
                }
            }
            _ => {}
        }
    }
    stats
}

fn render_tool_row(
    s: &Session,
    title: &str,
    kind: &str,
    status: &str,
    arrow: Option<&'static str>,
    width: usize,
) -> Line<'static> {
    let (g, c) = tool_glyph(s, status);
    let kind_txt = if kind.is_empty() {
        String::new()
    } else {
        format!("  {kind}")
    };
    let lead_w = if arrow.is_some() { 6 } else { 4 };
    let room = width
        .saturating_sub(lead_w + kind_txt.chars().count())
        .max(1);
    let mut spans = Vec::with_capacity(4);
    if let Some(a) = arrow {
        spans.push(Span::styled(format!("  {a} "), DIM));
    } else {
        spans.push(Span::raw("  "));
    }
    spans.push(Span::styled(format!("{g} "), Style::new().fg(c)));
    spans.push(Span::raw(fit(title, room)));
    if !kind_txt.is_empty() {
        spans.push(Span::styled(kind_txt, DIM));
    }
    Line::from(spans)
}

fn render_trace_summary(
    s: &Session,
    stats: &TraceStats<'_>,
    width: usize,
    expanded: bool,
) -> Line<'static> {
    let arrow = if expanded { "▾" } else { "▸" };
    if stats.thought_entries == 0 {
        if let Some((title, kind, status, _)) = stats.single_tool {
            return render_tool_row(s, title, kind, status, Some(arrow), width);
        }
    }

    let (g, c) = if stats.failed_tools > 0 {
        ("✗", ERR)
    } else if stats.active_tools > 0 {
        if s.status == Status::Running {
            (spinner(s), WARN)
        } else {
            ("○", WARN)
        }
    } else if stats.tool_count > 0 {
        ("✓", OK)
    } else {
        ("┊", Color::DarkGray)
    };

    if stats.tool_count == 0 {
        let label = if stats.thought_lines == 1 {
            "thought (1 line)".to_string()
        } else {
            format!("thought ({} lines)", stats.thought_lines)
        };
        let room = width.saturating_sub(6).max(1);
        return Line::from(vec![
            Span::styled(format!("  {arrow} "), DIM),
            Span::styled(format!("{g} "), Style::new().fg(c)),
            Span::styled(fit(&label, room), DIM.add_modifier(Modifier::ITALIC)),
        ]);
    }

    if let Some((title, kind, _, _)) = stats.single_tool {
        let thought_prefix = "thought · ";
        let kind_txt = if kind.is_empty() {
            String::new()
        } else {
            format!("  {kind}")
        };
        let room = width
            .saturating_sub(6 + thought_prefix.chars().count() + kind_txt.chars().count())
            .max(1);
        let mut spans = vec![
            Span::styled(format!("  {arrow} "), DIM),
            Span::styled(format!("{g} "), Style::new().fg(c)),
            Span::styled(thought_prefix, DIM),
            Span::raw(fit(title, room)),
        ];
        if !kind_txt.is_empty() {
            spans.push(Span::styled(kind_txt, DIM));
        }
        return Line::from(spans);
    }

    let kind_part = match stats.kinds.as_slice() {
        [] => String::new(),
        [(k, _)] => format!(" ({k})"),
        many => {
            let list = many
                .iter()
                .map(|(k, n)| format!("{n} {k}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(" ({list})")
        }
    };
    let prefix = if stats.thought_entries > 0 {
        "thought · "
    } else {
        ""
    };
    let body = format!("{prefix}{} tools{kind_part}", stats.tool_count);
    let fail_suffix = if stats.failed_tools > 0 {
        format!(" · {} failed", stats.failed_tools)
    } else {
        String::new()
    };
    let room = width.saturating_sub(6 + fail_suffix.chars().count()).max(1);
    let mut spans = vec![
        Span::styled(format!("  {arrow} "), DIM),
        Span::styled(format!("{g} "), Style::new().fg(c)),
        Span::styled(fit(&body, room), DIM),
    ];
    if !fail_suffix.is_empty() {
        spans.push(Span::styled(fail_suffix, Style::new().fg(ERR)));
    }
    Line::from(spans)
}

fn subagent_glyph(s: &Session, state: &SubagentState) -> (&'static str, Color) {
    match state {
        SubagentState::Running => {
            if !matches!(s.status, Status::Failed | Status::Dormant) {
                (spinner(s), ACCENT)
            } else {
                ("○", WARN)
            }
        }
        SubagentState::RequiresAction => ("◆", WARN),
        SubagentState::Idle { .. } => {
            if state.is_failed() {
                ("✗", ERR)
            } else if state.is_cancelled() {
                ("⊘", WARN)
            } else {
                ("✓", OK)
            }
        }
        SubagentState::Unknown => ("?", Color::DarkGray),
    }
}

fn count_subagent_activity(entries: &[Entry]) -> (usize, usize) {
    let mut tools = 0;
    let mut subagents = 0;
    for e in entries {
        match e {
            Entry::Tool { .. } => tools += 1,
            Entry::Subagent { .. } => subagents += 1,
            _ => {}
        }
    }
    (tools, subagents)
}

#[allow(clippy::too_many_arguments)]
fn render_subagent_header(
    s: &Session,
    session_id: &str,
    title: &str,
    description: Option<&str>,
    state: &SubagentState,
    entries: &[Entry],
    arrow: Option<&'static str>,
    depth: usize,
    width: usize,
) -> Line<'static> {
    let (g, c) = subagent_glyph(s, state);
    let indent = "  ".repeat(depth);
    let lead = match arrow {
        Some(a) => format!("  {indent}{a} "),
        None => format!("  {indent}  "),
    };
    let badge = "subagent · ";
    let primary = if !title.is_empty() {
        title
    } else if let Some(d) = description.filter(|d| !d.is_empty()) {
        d
    } else {
        session_id
    };
    let desc_part = description
        .filter(|d| !d.is_empty() && *d != primary)
        .map(|d| format!(" — {d}"))
        .unwrap_or_default();

    let (tool_count, sub_count) = count_subagent_activity(entries);
    let mut meta_parts: Vec<String> = Vec::new();
    if tool_count == 1 {
        meta_parts.push("1 tool".to_string());
    } else if tool_count > 1 {
        meta_parts.push(format!("{tool_count} tools"));
    }
    if sub_count == 1 {
        meta_parts.push("1 subagent".to_string());
    } else if sub_count > 1 {
        meta_parts.push(format!("{sub_count} subagents"));
    }
    if let Some(u) = state.usage().filter(|u| u.total_tokens > 0) {
        meta_parts.push(format!("{} tok", format_tokens(u.total_tokens)));
    }
    let meta_suffix = if meta_parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", meta_parts.join(" · "))
    };
    let (state_suffix, state_style) = match state {
        SubagentState::RequiresAction => (" · waiting for input", Style::new().fg(WARN)),
        SubagentState::Idle { .. } if state.is_failed() => (" · failed", Style::new().fg(ERR)),
        SubagentState::Idle { .. } if state.is_cancelled() => {
            (" · cancelled", Style::new().fg(WARN))
        }
        _ => ("", DIM),
    };

    let fixed_w = lead.chars().count()
        + 2
        + badge.chars().count()
        + meta_suffix.chars().count()
        + state_suffix.chars().count();
    let room = width.saturating_sub(fixed_w).max(1);
    let full_label = format!("{primary}{desc_part}");
    let fitted = fit(&full_label, room);
    let primary_chars = primary.chars().count();

    let mut spans = vec![
        Span::styled(lead, DIM),
        Span::styled(format!("{g} "), Style::new().fg(c)),
        Span::styled(badge, Style::new().fg(ACCENT)),
    ];
    if !desc_part.is_empty() && fitted.chars().count() > primary_chars {
        let split_byte = fitted
            .char_indices()
            .nth(primary_chars)
            .map_or(fitted.len(), |(idx, _)| idx);
        spans.push(Span::styled(fitted[..split_byte].to_string(), BOLD));
        spans.push(Span::styled(fitted[split_byte..].to_string(), DIM));
    } else {
        spans.push(Span::styled(fitted, BOLD));
    }
    if !meta_suffix.is_empty() {
        spans.push(Span::styled(meta_suffix, DIM));
    }
    if !state_suffix.is_empty() {
        spans.push(Span::styled(state_suffix, state_style));
    }
    Line::from(spans)
}

fn render_subagent_pulse(
    s: &Session,
    entries: &[Entry],
    bar: &str,
    width: usize,
) -> Option<Line<'static>> {
    let bar_w = bar.chars().count();
    let room = width.saturating_sub(bar_w).max(1);
    for entry in entries.iter().rev() {
        match entry {
            Entry::Tool {
                title,
                kind,
                status,
                ..
            } => {
                let (g, c) = tool_glyph(s, status);
                let kind_txt = if kind.is_empty() {
                    String::new()
                } else {
                    format!("  {kind}")
                };
                let title_room = room.saturating_sub(2 + kind_txt.chars().count()).max(1);
                let mut spans = vec![
                    Span::styled(bar.to_string(), DIM),
                    Span::styled(format!("{g} "), Style::new().fg(c)),
                    Span::raw(fit(title, title_room)),
                ];
                if !kind_txt.is_empty() {
                    spans.push(Span::styled(kind_txt, DIM));
                }
                return Some(Line::from(spans));
            }
            Entry::Thought(t) => {
                if let Some(latest) = t.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
                    let thought_room = room.saturating_sub(2).max(1);
                    return Some(Line::from(vec![
                        Span::styled(bar.to_string(), DIM),
                        Span::styled("┊ ", DIM),
                        Span::styled(
                            fit(latest, thought_room),
                            DIM.add_modifier(Modifier::ITALIC),
                        ),
                    ]));
                }
            }
            Entry::Agent(t) => {
                if let Some(latest) = t.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
                    return Some(Line::from(vec![
                        Span::styled(bar.to_string(), DIM),
                        Span::styled(fit(latest, room), DIM),
                    ]));
                }
            }
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn render_subagent_block(
    s: &Session,
    session_id: &str,
    title: &str,
    description: Option<&str>,
    state: &SubagentState,
    entries: &[Entry],
    expanded: bool,
    depth: usize,
    width: usize,
    cwd: Option<&Path>,
    out: &mut Vec<Line<'static>>,
    links: &mut Vec<markdown::LinkSpan>,
) {
    let arrow = if depth == 0 {
        Some(if expanded { "▾" } else { "▸" })
    } else {
        None
    };
    out.push(render_subagent_header(
        s,
        session_id,
        title,
        description,
        state,
        entries,
        arrow,
        depth,
        width,
    ));

    let bar = format!("    {}│ ", "  ".repeat(depth));
    let bar_w = bar.chars().count();
    let body_w = width.saturating_sub(bar_w).max(1);

    if !expanded {
        if state.is_active() {
            if let Some(pulse) = render_subagent_pulse(s, entries, &bar, width) {
                out.push(pulse);
            }
        }
        if let Some(err) = state.error_message() {
            out.push(Line::from(vec![
                Span::styled(bar, DIM),
                Span::styled(fit(&format!("error: {err}"), body_w), Style::new().fg(ERR)),
            ]));
        }
        return;
    }

    if entries.is_empty() && state.error_message().is_none() {
        out.push(Line::from(vec![
            Span::styled(bar, DIM),
            Span::styled("(no output yet)", DIM),
        ]));
        return;
    }

    for entry in entries {
        match entry {
            Entry::User(prompt) => {
                let prefix = "prompt: ";
                let first_w = body_w.saturating_sub(prefix.chars().count()).max(1);
                let mut wrapped = wrap(prompt, first_w);
                if wrapped.is_empty() {
                    wrapped.push(String::new());
                }
                for (idx, line) in wrapped.into_iter().enumerate() {
                    if idx == 0 {
                        out.push(Line::from(vec![
                            Span::styled(bar.clone(), DIM),
                            Span::styled(prefix, Style::new().fg(ACCENT)),
                            Span::raw(line),
                        ]));
                    } else {
                        out.push(Line::from(vec![
                            Span::styled(bar.clone(), DIM),
                            Span::raw(format!("{}{line}", " ".repeat(prefix.chars().count()))),
                        ]));
                    }
                }
            }
            Entry::Thought(t) => {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    let thought_w = body_w.saturating_sub(2).max(1);
                    for l in wrap(trimmed, thought_w) {
                        out.push(Line::from(vec![
                            Span::styled(bar.clone(), DIM),
                            Span::styled("┊ ", DIM),
                            Span::styled(l, DIM.add_modifier(Modifier::ITALIC)),
                        ]));
                    }
                }
            }
            Entry::Tool {
                title,
                kind,
                status,
                detail,
                ..
            } => {
                let (g, c) = tool_glyph(s, status);
                let kind_txt = if kind.is_empty() {
                    String::new()
                } else {
                    format!("  {kind}")
                };
                let title_room = body_w.saturating_sub(2 + kind_txt.chars().count()).max(1);
                let mut spans = vec![
                    Span::styled(bar.clone(), DIM),
                    Span::styled(format!("{g} "), Style::new().fg(c)),
                    Span::raw(fit(title, title_room)),
                ];
                if !kind_txt.is_empty() {
                    spans.push(Span::styled(kind_txt, DIM));
                }
                out.push(Line::from(spans));
                if !detail.is_empty() {
                    let mut detail_lines = Vec::new();
                    render_tool_detail(detail, body_w, &mut detail_lines);
                    for dl in detail_lines {
                        let mut dspans = vec![Span::styled(bar.clone(), DIM)];
                        dspans.extend(dl.spans);
                        out.push(Line::from(dspans));
                    }
                }
            }
            Entry::Agent(t) => {
                let base_line = out.len();
                let rendered = markdown::render_with_links(t, body_w, cwd);
                for l in rendered.lines {
                    let mut spans = vec![Span::styled(bar.clone(), DIM)];
                    spans.extend(l.spans);
                    out.push(Line::from(spans));
                }
                let bar_u16 = u16::try_from(bar_w).unwrap_or(u16::MAX);
                for mut ls in rendered.links {
                    ls.line += base_line;
                    ls.start_col = ls.start_col.saturating_add(bar_u16);
                    ls.end_col = ls.end_col.saturating_add(bar_u16);
                    links.push(ls);
                }
            }
            Entry::Notice(t) => {
                for l in wrap(t, body_w) {
                    out.push(Line::from(vec![
                        Span::styled(bar.clone(), DIM),
                        Span::styled(l, Style::new().fg(ERR)),
                    ]));
                }
            }
            Entry::Subagent {
                session_id: child_sid,
                title: child_title,
                description: child_desc,
                state: child_state,
                entries: child_entries,
            } => {
                render_subagent_block(
                    s,
                    child_sid,
                    child_title,
                    child_desc.as_deref(),
                    child_state,
                    child_entries,
                    true,
                    depth + 1,
                    width,
                    cwd,
                    out,
                    links,
                );
            }
        }
    }

    if let Some(err) = state.error_message() {
        for l in wrap(&format!("error: {err}"), body_w) {
            out.push(Line::from(vec![
                Span::styled(bar.clone(), DIM),
                Span::styled(l, Style::new().fg(ERR)),
            ]));
        }
    }
}

#[cfg(test)]
fn transcript_lines(s: &Session, width: usize, show_trace: bool) -> Vec<Line<'static>> {
    transcript_lines_with_links(s, width, |_| show_trace, None).lines
}

/// Transcript body for one session, already wrapped to `width` columns, so
/// scrolling is exact and every wrapped line keeps its gutter. Contiguous
/// chain-of-thought and tool-call entries are grouped into collapsible trace
/// blocks controlled by `is_expanded(block_start_entry_idx)`.
fn transcript_lines_with_links(
    s: &Session,
    width: usize,
    is_expanded: impl Fn(usize) -> bool,
    cwd: Option<&Path>,
) -> TranscriptOutput {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut links: Vec<markdown::LinkSpan> = Vec::new();
    let mut toggles: Vec<(usize, usize)> = Vec::new();
    let body = width.saturating_sub(4).max(1);
    let prose = |t: &str, gutter: &'static str, gutter_style: Style, style: Style| {
        wrap(t, body)
            .into_iter()
            .map(|l| {
                Line::from(vec![
                    Span::styled(gutter, gutter_style),
                    Span::styled(l, style),
                ])
            })
            .collect::<Vec<_>>()
    };

    let mut i = 0;
    while i < s.entries.len() {
        match &s.entries[i] {
            Entry::User(t) => {
                out.extend(prose(t, "  ▎ ", Style::new().fg(ACCENT), BOLD));
                out.push(Line::from(""));
                i += 1;
            }
            Entry::Agent(t) => {
                let base_line = out.len();
                let rendered = markdown::render_with_links(t, body, cwd);
                for l in rendered.lines {
                    let mut spans = vec![Span::raw("    ")];
                    spans.extend(l.spans);
                    out.push(Line::from(spans));
                }
                for mut ls in rendered.links {
                    ls.line += base_line;
                    ls.start_col = ls.start_col.saturating_add(4);
                    ls.end_col = ls.end_col.saturating_add(4);
                    links.push(ls);
                }
                out.push(Line::from(""));
                i += 1;
            }
            Entry::Notice(t) => {
                out.extend(prose(t, "  ▎ ", Style::new().fg(ERR), Style::new().fg(ERR)));
                out.push(Line::from(""));
                i += 1;
            }
            Entry::Subagent {
                session_id,
                title,
                description,
                state,
                entries,
            } => {
                toggles.push((out.len(), i));
                render_subagent_block(
                    s,
                    session_id,
                    title,
                    description.as_deref(),
                    state,
                    entries,
                    is_expanded(i),
                    0,
                    width,
                    cwd,
                    &mut out,
                    &mut links,
                );
                out.push(Line::from(""));
                i += 1;
            }
            e if is_trace_entry(e) => {
                let start = i;
                while i < s.entries.len() && is_trace_entry(&s.entries[i]) {
                    i += 1;
                }
                let slice = &s.entries[start..i];
                let stats = collect_trace_stats(slice);
                if stats.is_empty() {
                    continue;
                }

                let is_live_tail = i == s.entries.len()
                    && matches!(
                        s.status,
                        Status::Running | Status::AwaitingPermission | Status::AwaitingQuestion
                    );

                if !stats.is_collapsible() {
                    if let Some((title, kind, status, _)) = stats.single_tool {
                        out.push(render_tool_row(s, title, kind, status, None, width));
                    }
                    out.push(Line::from(""));
                    continue;
                }

                if is_expanded(start) {
                    if stats.thought_entries == 0 {
                        if let Some((title, kind, status, detail)) = stats.single_tool {
                            toggles.push((out.len(), start));
                            out.push(render_tool_row(s, title, kind, status, Some("▾"), width));
                            if !detail.is_empty() {
                                render_tool_detail(detail, width, &mut out);
                            }
                            out.push(Line::from(""));
                            continue;
                        }
                    }

                    toggles.push((out.len(), start));
                    out.push(render_trace_summary(s, &stats, width, true));
                    let meaningful: Vec<&Entry> = slice
                        .iter()
                        .filter(|entry| is_meaningful_trace_entry(entry))
                        .collect();
                    for (j, entry) in meaningful.iter().enumerate() {
                        match entry {
                            Entry::Thought(t) => {
                                out.extend(prose(
                                    t,
                                    "  ┊ ",
                                    DIM,
                                    DIM.add_modifier(Modifier::ITALIC),
                                ));
                            }
                            Entry::Tool {
                                title,
                                kind,
                                status,
                                detail,
                                ..
                            } => {
                                out.push(render_tool_row(s, title, kind, status, None, width));
                                if !detail.is_empty() {
                                    render_tool_detail(detail, width, &mut out);
                                }
                            }
                            _ => {}
                        }
                        if let Some(next) = meaningful.get(j + 1) {
                            let both_tools = matches!(entry, Entry::Tool { .. })
                                && matches!(next, Entry::Tool { .. });
                            if !both_tools {
                                out.push(Line::from(""));
                            }
                        }
                    }
                    out.push(Line::from(""));
                    continue;
                }

                // Collapsed view: show a live pulse when actively working at the tail.
                if is_live_tail {
                    if let Some(last_rel) = slice.iter().rposition(is_meaningful_trace_entry) {
                        match &slice[last_rel] {
                            Entry::Tool {
                                title,
                                kind,
                                status,
                                ..
                            } if status != "completed" && status != "failed" => {
                                let earlier = collect_trace_stats(&slice[..last_rel]);
                                if !earlier.is_empty() {
                                    toggles.push((out.len(), start));
                                    out.push(render_trace_summary(s, &earlier, width, false));
                                    out.push(render_tool_row(s, title, kind, status, None, width));
                                } else {
                                    toggles.push((out.len(), start));
                                    out.push(render_tool_row(
                                        s,
                                        title,
                                        kind,
                                        status,
                                        Some("▸"),
                                        width,
                                    ));
                                }
                                out.push(Line::from(""));
                                continue;
                            }
                            Entry::Thought(t) if s.status == Status::Running => {
                                let latest = t
                                    .lines()
                                    .rev()
                                    .map(str::trim)
                                    .find(|l| !l.is_empty())
                                    .unwrap_or("");
                                let earlier = collect_trace_stats(&slice[..last_rel]);
                                if !earlier.is_empty() {
                                    toggles.push((out.len(), start));
                                    out.push(render_trace_summary(s, &earlier, width, false));
                                    out.push(Line::from(vec![
                                        Span::styled("  ┊ ", DIM),
                                        Span::styled(
                                            fit(latest, body),
                                            DIM.add_modifier(Modifier::ITALIC),
                                        ),
                                    ]));
                                } else {
                                    toggles.push((out.len(), start));
                                    let prefix = "thinking · ";
                                    let room =
                                        width.saturating_sub(6 + prefix.chars().count()).max(1);
                                    out.push(Line::from(vec![
                                        Span::styled("  ▸ ", DIM),
                                        Span::styled("┊ ", DIM),
                                        Span::styled(
                                            format!("{prefix}{}", fit(latest, room)),
                                            DIM.add_modifier(Modifier::ITALIC),
                                        ),
                                    ]));
                                }
                                out.push(Line::from(""));
                                continue;
                            }
                            _ => {}
                        }
                    }
                }

                toggles.push((out.len(), start));
                out.push(render_trace_summary(s, &stats, width, false));
                out.push(Line::from(""));
            }
            _ => {
                i += 1;
            }
        }
    }
    TranscriptOutput {
        lines: out,
        links,
        toggles,
    }
}

/// Trailing status line for busy or lazily-restored sessions.
fn activity_line(s: &Session) -> Option<Line<'static>> {
    match s.status {
        Status::Dormant => {
            let msg = if s.acp_session_id.is_some() {
                "  ○ standby — send a prompt to resume agent context"
            } else {
                "  ○ standby — send a prompt to start a fresh agent"
            };
            Some(Line::styled(msg, DIM))
        }
        Status::Running => {
            let sub_n = s.active_subagent_count();
            let sub_note = match sub_n {
                0 => String::new(),
                1 => " · 1 subagent".to_string(),
                n => format!(" · {n} subagents"),
            };
            Some(Line::from(vec![
                Span::styled(format!("  {} ", spinner(s)), Style::new().fg(ACCENT)),
                Span::styled(format!("working… {}{sub_note}", elapsed(s)), DIM),
            ]))
        }
        Status::Idle => {
            let sub_n = s.active_subagent_count();
            if sub_n > 0 {
                let label = if sub_n == 1 {
                    "1 background subagent running…".to_string()
                } else {
                    format!("{sub_n} background subagents running…")
                };
                Some(Line::from(vec![
                    Span::styled(format!("  {} ", spinner(s)), Style::new().fg(ACCENT)),
                    Span::styled(label, DIM),
                ]))
            } else {
                None
            }
        }
        Status::AwaitingPermission => Some(Line::styled(
            "  ◆ waiting for your permission",
            Style::new().fg(ASK),
        )),
        Status::AwaitingQuestion => Some(Line::styled(
            "  ◆ waiting for your answer",
            Style::new().fg(ASK),
        )),
        _ => None,
    }
}

fn key_hint(key: &'static str, what: &'static str) -> Vec<Span<'static>> {
    vec![
        Span::styled(key, BOLD),
        Span::styled(format!(" {what}"), DIM),
    ]
}

fn logo_lines() -> Vec<Line<'static>> {
    let pot = Style::new().fg(ACCENT);
    vec![
        Line::styled("   ° ˚ °", DIM),
        Line::styled(" ╭───────╮", pot),
        Line::from(vec![
            Span::styled("━┥ ", pot),
            Span::styled("◕ ‿ ◕", Style::new().fg(WARN)),
            Span::styled(" ┝━", pot),
            Span::styled("  mijote", BOLD),
        ]),
        Line::styled(" ╰───────╯", pot),
    ]
}

fn render_logo(f: &mut Frame, area: Rect) {
    let lines = logo_lines();
    let pad_y = u16::from(area.height > lines.len() as u16);
    let r = Rect {
        x: area.x + 1,
        y: area.y + pad_y,
        width: area.width.saturating_sub(1),
        height: (lines.len() as u16).min(area.height.saturating_sub(pad_y)),
    };
    f.render_widget(Paragraph::new(lines), r);
}

fn render_welcome(f: &mut Frame, area: Rect) {
    let rows = [
        ("n", "new isolated session (git worktree)"),
        ("N", "new session in the current directory (i / Enter)"),
        ("h", "browse & reopen saved sessions"),
        ("?", "key help"),
        ("q", "quit"),
    ];
    render_logo(f, area);
    let mut lines = vec![
        Line::styled("the coding agents you already pay for, in one place", DIM),
        Line::from(""),
    ];
    for (k, what) in rows {
        let mut spans = vec![Span::styled(
            format!("{k:>3}  "),
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        )];
        spans.push(Span::raw(what));
        lines.push(Line::from(spans));
    }
    let r = centered(area, 56, lines.len() as u16);
    f.render_widget(Paragraph::new(lines), r);
}

/// Display column ranges `[from, to)` of every case-insensitive occurrence of
/// `query` in `line`.
fn find_match_cols(line: &str, query: &str) -> Vec<(u16, u16)> {
    use unicode_width::UnicodeWidthChar;

    let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut lowered: Vec<(char, u16, u16)> = Vec::new();
    let mut col = 0u16;
    for ch in line.chars() {
        let w = ch.width().unwrap_or(0) as u16;
        let end = col.saturating_add(w);
        for lc in ch.to_lowercase() {
            lowered.push((lc, col, end));
        }
        col = end;
    }
    let mut out = Vec::new();
    let n = needle.len();
    let mut i = 0;
    while i + n <= lowered.len() {
        if (0..n).all(|k| lowered[i + k].0 == needle[k]) {
            let from = lowered[i].1;
            let to = lowered[i + n - 1].2;
            if from < to {
                out.push((from, to));
            }
            i += n;
        } else {
            i += 1;
        }
    }
    out
}

fn render_transcript(f: &mut Frame, app: &App, area: Rect) {
    let inner = area;
    app.transcript_height.set(inner.height);
    let Some(s) = app.current() else {
        app.max_scroll.set(0);
        app.transcript_text.borrow_mut().clear();
        app.trace_toggles.borrow_mut().clear();
        render_welcome(f, inner);
        return;
    };
    if s.entries.is_empty() {
        app.max_scroll.set(0);
        app.transcript_text.borrow_mut().clear();
        app.trace_toggles.borrow_mut().clear();
        render_logo(f, inner);
        let msg = match s.status {
            Status::Dormant => Some("standby — send a prompt to start the agent"),
            Status::Starting => Some("starting agent (first run may install the adapter)…"),
            Status::Failed => Some("agent failed to start"),
            _ => None,
        };
        if let Some(msg) = msg {
            let r = centered(inner, 52, 1);
            f.render_widget(Paragraph::new(Line::styled(msg, DIM)), r);
        }
        return;
    }

    let cwd = s
        .worktree
        .as_ref()
        .map(|w| w.path.as_path())
        .unwrap_or_else(|| app.cwd());
    let TranscriptOutput {
        mut lines,
        links: link_spans,
        toggles,
    } = transcript_lines_with_links(
        s,
        inner.width as usize,
        |block_start| app.is_trace_expanded(s.id, block_start),
        Some(cwd),
    );
    *app.trace_toggles.borrow_mut() = toggles;
    lines.extend(activity_line(s));
    let total = lines.len().min(u16::MAX as usize) as u16;
    let max_scroll = total.saturating_sub(inner.height);
    app.max_scroll.set(max_scroll);
    let from_top = max_scroll.saturating_sub(app.scroll.min(max_scroll));
    let text: Vec<String> = lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
    f.render_widget(Paragraph::new(lines).scroll((from_top, 0)), inner);

    let first_line = from_top as usize;
    let last_line = first_line.saturating_add(inner.height as usize);
    let visible_links: Vec<ScreenLink> = link_spans
        .into_iter()
        .filter(|ls| ls.line >= first_line && ls.line < last_line)
        .filter_map(|ls| {
            let start = ls.start_col.min(inner.width);
            let end = ls.end_col.min(inner.width);
            if start >= end {
                return None;
            }
            Some(ScreenLink {
                x: inner.x.saturating_add(start),
                y: inner.y.saturating_add((ls.line - first_line) as u16),
                width: end - start,
                url: ls.url,
            })
        })
        .collect();
    app.visible_links.borrow_mut().extend(visible_links);

    if !app.search_query.is_empty() {
        let current_line = app
            .search_current
            .and_then(|i| app.search_matches.get(i).copied());
        let match_style = Style::new().fg(Color::Black).bg(WARN);
        let current_style = Style::new()
            .fg(Color::Black)
            .bg(ACCENT)
            .add_modifier(Modifier::BOLD);
        for y in 0..inner.height {
            let line = from_top as usize + y as usize;
            let Some(t) = text.get(line) else {
                break;
            };
            let style = if current_line == Some(line) {
                current_style
            } else {
                match_style
            };
            for (from, to) in find_match_cols(t, &app.search_query) {
                for x in from..to.min(inner.width) {
                    if let Some(cell) = f.buffer_mut().cell_mut((inner.x + x, inner.y + y)) {
                        cell.set_style(style);
                    }
                }
            }
        }
    }

    if let Some(sel) = app.selection {
        for y in 0..inner.height {
            let line = from_top as usize + y as usize;
            let Some(t) = text.get(line) else {
                break;
            };
            if let Some((from, to)) = sel.content_cols_on(line, t) {
                for x in from..to.min(inner.width) {
                    if let Some(cell) = f.buffer_mut().cell_mut((inner.x + x, inner.y + y)) {
                        cell.set_style(Style::new().add_modifier(Modifier::REVERSED));
                    }
                }
            }
        }
    }
    *app.transcript_text.borrow_mut() = text;
}

fn render_queue(f: &mut Frame, app: &App, area: Rect) {
    let Some(s) = app.current() else { return };
    if s.queue.is_empty() || area.height == 0 || area.width < 6 {
        return;
    }
    let width = area.width as usize;
    let count = s.queue.len();
    let header_spans = if s.is_interrupting() {
        let mut sp = vec![
            Span::styled("  ↳ ", Style::new().fg(WARN).add_modifier(Modifier::BOLD)),
            Span::styled("sending next (interrupting…)", Style::new().fg(WARN)),
        ];
        if count > 1 {
            sp.push(Span::styled(format!(" · +{} queued", count - 1), DIM));
        }
        sp.push(Span::styled("  ·  ↑ edit · ^X clear", DIM));
        sp
    } else if s.status == Status::Idle {
        vec![
            Span::styled("  ↳ ", Style::new().fg(WARN).add_modifier(Modifier::BOLD)),
            Span::styled(format!("queued ({count} · paused)"), Style::new().fg(WARN)),
            Span::styled("  ·  Enter resume · ↑ edit · ^X clear", DIM),
        ]
    } else if s.status == Status::Starting {
        vec![
            Span::styled("  ↳ ", Style::new().fg(WARN).add_modifier(Modifier::BOLD)),
            Span::styled(format!("queued ({count} · waiting for agent)"), DIM),
            Span::styled("  ·  ↑ edit · ^X clear", DIM),
        ]
    } else {
        let now_label = if s.supports_steering() {
            "^S steer"
        } else {
            "^S send now"
        };
        vec![
            Span::styled("  ↳ ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)),
            Span::styled(format!("queued ({count})"), Style::new().fg(ACCENT)),
            Span::styled(format!("  ·  {now_label} · ↑ edit · ^X clear"), DIM),
        ]
    };

    let mut lines = vec![Line::from(truncate_spans(header_spans, width))];
    let item_slots = (area.height as usize).saturating_sub(1);
    if item_slots > 0 {
        let has_overflow = count > item_slots;
        let show = if has_overflow && item_slots >= 2 {
            item_slots - 1
        } else {
            count.min(item_slots)
        };
        for (i, msg) in s.queue.iter().take(show).enumerate() {
            let preview: String = msg
                .text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ↵ ");
            let (prefix, prefix_style) = if i == 0 && s.is_interrupting() {
                ("    » ".to_string(), Style::new().fg(WARN))
            } else {
                (format!("    {}. ", i + 1), DIM)
            };
            let room = width.saturating_sub(str_width(&prefix)).max(1);
            lines.push(Line::from(vec![
                Span::styled(prefix, prefix_style),
                Span::styled(fit(&preview, room), Style::new().fg(CODE_FG)),
            ]));
        }
        if has_overflow && item_slots >= 2 {
            let more = count - show;
            lines.push(Line::styled(format!("    … (+{more} more)"), DIM));
        }
    }
    f.render_widget(Paragraph::new(lines), area);
}

fn prompt_action_hint(s: &Session, input_empty: bool, max_width: usize) -> Option<Line<'static>> {
    if max_width < 12 {
        return None;
    }
    let candidates: Vec<Line<'static>> = if s.status == Status::Running {
        let now_label = if s.supports_steering() {
            "steer"
        } else {
            "send now"
        };
        vec![
            hint_line(&[("Enter", "queue"), ("^Enter/^S", now_label)]),
            hint_line(&[("Enter", "queue"), ("^S", now_label)]),
            hint_line(&[("Enter", "queue")]),
        ]
    } else if s.status == Status::Starting {
        vec![
            hint_line(&[("Enter", "queue until ready")]),
            hint_line(&[("Enter", "queue")]),
        ]
    } else if s.status == Status::Dormant {
        let action = if s.acp_session_id.is_some() {
            "resume & send"
        } else {
            "start & send"
        };
        vec![
            hint_line(&[("Enter", action)]),
            hint_line(&[("Enter", "send")]),
        ]
    } else if s.status == Status::Idle && !s.queue.is_empty() && input_empty {
        vec![
            hint_line(&[("Enter", "resume queue"), ("^X", "clear")]),
            hint_line(&[("Enter", "resume")]),
        ]
    } else {
        return None;
    };
    candidates
        .into_iter()
        .find(|line| line.width() <= max_width)
}

fn render_input(f: &mut Frame, app: &App, area: Rect) {
    let active = app.mode == Mode::Insert;
    let border = if active { ACCENT } else { Color::DarkGray };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .padding(Padding::horizontal(1));
    let image_count = app.active_image_count();
    if image_count > 0 {
        let label = if image_count == 1 {
            " 1 image ".to_string()
        } else {
            format!(" {image_count} images ")
        };
        block = block.title_top(Line::styled(
            label,
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(s) = app.current() {
        let max_title_w = area.width.saturating_sub(4) as usize;
        if let Some(title) = prompt_usage_title(&s.usage, max_title_w) {
            block = block.title_top(title.right_aligned());
        }
        if let Some(hint) = prompt_action_hint(s, app.input.is_empty(), max_title_w) {
            block = block.title_bottom(hint.right_aligned());
        }
    }
    let inner = block.inner(area);
    f.render_widget(block, area);

    let text_rows = (app.input.line_count() as u16).min(MAX_INPUT_ROWS);
    let show_thumbs =
        app.image_previews && image_count > 0 && inner.height >= text_rows + THUMB_STRIP_ROWS;
    let text_area = if show_thumbs {
        Rect {
            height: text_rows,
            ..inner
        }
    } else {
        inner
    };

    let prompt = |style: Style| Span::styled("› ", style);
    let lines: Vec<Line> = if app.input.is_empty() && !active {
        let hint = if app.sessions.is_empty() {
            "press i or Enter to start a session"
        } else if app
            .current()
            .is_some_and(|s| s.is_busy() || s.status == Status::Starting)
        {
            "press i to queue a follow-up"
        } else {
            "press i to write a prompt"
        };
        vec![Line::from(vec![prompt(DIM), Span::styled(hint, DIM)])]
    } else {
        // Scroll sideways and vertically just enough to keep the cursor in view.
        let room = (text_area.width as usize).saturating_sub(3).max(1);
        let (crow, ccol) = app.input.cursor_pos();
        let off = (ccol + 1).saturating_sub(room);
        let rows = app.input.line_count().min(MAX_INPUT_ROWS as usize);
        let first = (crow + 1).saturating_sub(rows);
        // Insert mode uses the terminal cursor; normal mode paints a block.
        let paint_block = app.mode == Mode::Normal && !app.sessions.is_empty();
        if active && !(app.leader && app.leader_hint) {
            let x = text_area.x + 2 + (ccol - off) as u16;
            if x < text_area.right() {
                let pos = (x, text_area.y + (crow - first) as u16);
                f.set_cursor_position(pos);
                app.cursor_pos.set(Some(pos));
            }
        }
        app.input
            .text()
            .split('\n')
            .enumerate()
            .skip(first)
            .take(rows)
            .map(|(i, p)| {
                let lead = if i == 0 {
                    prompt(if active { Style::new().fg(ACCENT) } else { DIM })
                } else {
                    Span::raw("  ")
                };
                let chars: Vec<char> = p.chars().skip(off).collect();
                let mut spans = vec![lead];
                if paint_block && i == crow {
                    let at = (ccol - off).min(chars.len());
                    let under = chars.get(at).copied().unwrap_or(' ');
                    spans.push(Span::raw(chars[..at].iter().collect::<String>()));
                    spans.push(Span::styled(
                        under.to_string(),
                        Style::new().add_modifier(Modifier::REVERSED),
                    ));
                    spans.push(Span::raw(chars.iter().skip(at + 1).collect::<String>()));
                } else {
                    spans.push(Span::raw(chars.into_iter().collect::<String>()));
                }
                Line::from(spans)
            })
            .collect()
    };
    f.render_widget(Paragraph::new(lines), text_area);

    if show_thumbs {
        let thumb_area = Rect {
            x: inner.x,
            y: inner.y + text_rows,
            width: inner.width,
            height: THUMB_STRIP_ROWS,
        };
        render_input_thumbs(f, app, thumb_area);
    }
}

fn render_input_thumbs(f: &mut Frame, app: &App, area: Rect) {
    let entries = app.active_image_entries();
    if entries.is_empty() || area.height < THUMB_STRIP_ROWS || area.width < 6 {
        return;
    }
    let thumb_cols = app.thumb_cols.max(4);
    let step = thumb_cols + graphics::THUMB_GAP;
    let x0 = area.x.saturating_add(2);
    let avail = area.right().saturating_sub(x0);
    if avail < thumb_cols {
        return;
    }

    let total = entries.len();
    let max_all = (1 + (avail - thumb_cols) / step) as usize;
    let (show_count, overflow) = if total <= max_all {
        (total, 0)
    } else {
        // Reserve space for a compact `+N` suffix on the caption row.
        let avail_with_more = avail.saturating_sub(6);
        let fit_n = if avail_with_more >= thumb_cols {
            (1 + (avail_with_more - thumb_cols) / step) as usize
        } else {
            1
        };
        let show = fit_n.min(total.saturating_sub(1)).max(1);
        (show, total - show)
    };

    let mut label_spans: Vec<Span<'static>> = vec![Span::raw("  ")];
    let mut thumbs = app.visible_thumbs.borrow_mut();
    for (i, (placeholder, id)) in entries.iter().take(show_count).enumerate() {
        let x = x0 + (i as u16) * step;
        thumbs.push(ScreenThumb {
            id: *id,
            x,
            y: area.y + 1,
            cols: thumb_cols,
            rows: THUMB_ROWS,
        });
        let tag = placeholder
            .strip_prefix("[Image ")
            .and_then(|s| s.strip_suffix(']'))
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("#{}", i + 1));
        let tag_w = str_width(&tag);
        let pad = (thumb_cols as usize).saturating_sub(tag_w);
        label_spans.push(Span::styled(tag, DIM));
        let trailing = if i + 1 < show_count || overflow > 0 {
            pad + graphics::THUMB_GAP as usize
        } else {
            pad
        };
        if trailing > 0 {
            label_spans.push(Span::raw(" ".repeat(trailing)));
        }
    }
    if overflow > 0 {
        label_spans.push(Span::styled(format!("+{overflow}"), DIM));
    }
    let label_area = Rect { height: 1, ..area };
    f.render_widget(Paragraph::new(Line::from(label_spans)), label_area);
}

fn search_count_span(app: &App) -> Span<'static> {
    if app.search_matches.is_empty() {
        Span::styled("no matches", Style::new().fg(ERR))
    } else {
        let cur = app.search_current.map_or(0, |i| i + 1);
        Span::styled(format!("[{cur}/{}]", app.search_matches.len()), DIM)
    }
}

fn format_cwd(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if let Ok(rel) = path.strip_prefix(home) {
            if rel.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rel.display());
        }
    }
    path.display().to_string()
}

fn render_status(f: &mut Frame, app: &App, area: Rect) {
    let (badge, badge_bg) = match app.mode {
        _ if app.leader => (" LEADER ", ASK),
        Mode::Normal => (" NORMAL ", ACCENT),
        Mode::Insert => (" INSERT ", OK),
        Mode::Sidebar => (" SIDEBAR ", ACCENT),
        Mode::Picker => (" PICK ", ASK),
        Mode::Model => (" MODEL ", ASK),
        Mode::Effort => (" EFFORT ", ASK),
        Mode::SessionModes => (" MODE ", ASK),
        Mode::Switcher => (" SESSIONS ", ASK),
        Mode::Help => (" HELP ", ASK),
        Mode::Rename => (" RENAME ", ASK),
        Mode::Task => (" TASK ", ASK),
        Mode::History => (" HISTORY ", ASK),
        Mode::Search => (" SEARCH ", WARN),
        Mode::Usage => (" USAGE ", ASK),
    };
    let mut spans = vec![
        Span::styled(
            badge,
            Style::new()
                .fg(Color::Black)
                .bg(badge_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ];
    let has_pending_perm = app.current().is_some_and(|s| s.pending.is_some());
    let has_pending_question = app.current().is_some_and(|s| s.pending_question.is_some());
    if app.mode == Mode::Search && !has_pending_perm && !has_pending_question {
        let prefix_w: u16 = spans
            .iter()
            .map(|s| crate::selection::text_width(s.content.as_ref()))
            .sum();
        let query_w = crate::selection::text_width(&app.search_query);
        spans.push(Span::styled("/", BOLD));
        spans.push(Span::raw(app.search_query.clone()));
        let cursor_x = area
            .x
            .saturating_add(prefix_w)
            .saturating_add(1)
            .saturating_add(query_w);
        if cursor_x < area.right() {
            let pos = (cursor_x, area.y);
            f.set_cursor_position(pos);
            app.cursor_pos.set(Some(pos));
        }
        if !app.search_query.is_empty() {
            spans.push(Span::raw("  "));
            spans.push(search_count_span(app));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    let pending = app.input.pending();
    if !pending.is_empty() {
        spans.push(Span::styled(format!("{pending}  "), Style::new().fg(WARN)));
    }
    if !app.leader && app.confirm.is_none() && !has_pending_perm && !has_pending_question {
        if let Some(m) = app.message() {
            spans.push(Span::styled(m, Style::new().fg(WARN)));
            f.render_widget(Paragraph::new(Line::from(spans)), area);
            return;
        }
    }

    if !app.search_query.is_empty()
        && !app.leader
        && app.confirm.is_none()
        && !has_pending_perm
        && !has_pending_question
        && matches!(app.mode, Mode::Normal | Mode::Insert)
    {
        spans.push(Span::styled(
            format!("/{} ", fit(&app.search_query, 24)),
            BOLD,
        ));
        spans.push(search_count_span(app));
        if app.mode == Mode::Normal {
            spans.push(Span::styled("  n/N · Esc", DIM));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    // Quiet status line: location, multi-session count, mouse-off indicator,
    // and a subtle right-aligned `? help` breadcrumb.
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let cwd = format_cwd(app.cwd(), home.as_deref());
    spans.push(Span::styled(cwd, DIM));
    if app.sessions.len() > 1 {
        spans.push(Span::styled(
            format!("  [{}/{} sessions]", app.selected + 1, app.sessions.len()),
            DIM,
        ));
    }
    if !app.mouse {
        spans.push(Span::styled("  [mouse off]", Style::new().fg(WARN)));
    }

    let show_help_cue = !app.leader
        && app.confirm.is_none()
        && !has_pending_perm
        && !has_pending_question
        && matches!(app.mode, Mode::Normal | Mode::Insert);
    let right_text = "? help ";
    let right_w = if show_help_cue {
        str_width(right_text)
    } else {
        0
    };
    let left_w = spans_display_width(&spans);
    let fits_right = show_help_cue && left_w + right_w + 2 <= area.width as usize;
    let left_budget = if fits_right {
        (area.width as usize).saturating_sub(right_w + 2)
    } else {
        area.width as usize
    };
    let left = truncate_spans(spans, left_budget);
    f.render_widget(Paragraph::new(Line::from(left)), area);
    if fits_right {
        f.render_widget(
            Paragraph::new(Line::styled(right_text, DIM)).alignment(Alignment::Right),
            area,
        );
    }
}

fn leader_item_spans(
    key: &'static str,
    desc: &'static str,
    key_w: usize,
    col_w: usize,
) -> Vec<Span<'static>> {
    let key_pad = key_w.saturating_sub(str_width(key));
    let desc_room = col_w.saturating_sub(key_w + 2).max(1);
    let desc_fit = fit(desc, desc_room);
    let used = key_w + 2 + str_width(&desc_fit);
    let trail = col_w.saturating_sub(used);
    vec![
        Span::styled(key, Style::new().fg(ASK).add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(key_pad + 2)),
        Span::raw(desc_fit),
        Span::raw(" ".repeat(trail)),
    ]
}

fn render_leader_popup(f: &mut Frame, app: &App, status: Rect) {
    let max_avail_h = status.y.saturating_sub(1);
    if max_avail_h < 3 || status.width < 22 {
        return;
    }
    let trace_label = if app.show_trace { "compact" } else { "details" };
    let mouse_label = if app.mouse { "mouse off" } else { "mouse on" };
    let sidebar_label = if app.sidebar_visible {
        "hide sidebar"
    } else {
        "show sidebar"
    };

    let session_items: &[(&str, &str)] = &[
        ("n", "new worktree"),
        ("N", "new here"),
        ("s", "sessions"),
        ("h", "history"),
        ("j/k", "next / prev"),
        ("r", "rename"),
        ("T", "task"),
        ("d", "close"),
    ];
    let agent_items: &[(&str, &str)] = &[
        ("M", "model"),
        ("e", "effort"),
        ("o", "mode"),
        ("u", "usage & context"),
        ("t", trace_label),
        ("x", "clear queue"),
    ];
    let view_items: &[(&str, &str)] = &[
        ("b", sidebar_label),
        ("B", "focus sidebar"),
        ("/", "search"),
        ("g/G", "top / bottom"),
        ("v", "paste image"),
        ("m", mouse_label),
        ("?", "help"),
        ("q", "quit"),
    ];

    let w = status.width.min(92);
    let inner_w = w.saturating_sub(6) as usize;
    let heading_style = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if inner_w >= 66 {
        let gap = 3usize;
        let col_w = (inner_w - gap * 2) / 3;
        let hdr = |name: &'static str| {
            let pad = col_w.saturating_sub(str_width(name));
            vec![
                Span::styled(name, heading_style),
                Span::raw(" ".repeat(pad)),
            ]
        };
        let mut h_spans = Vec::new();
        h_spans.extend(hdr("session"));
        h_spans.push(Span::raw(" ".repeat(gap)));
        h_spans.extend(hdr("agent"));
        h_spans.push(Span::raw(" ".repeat(gap)));
        h_spans.extend(hdr("view"));
        lines.push(Line::from(h_spans));

        let rows = session_items
            .len()
            .max(agent_items.len())
            .max(view_items.len());
        for i in 0..rows {
            let mut spans = Vec::new();
            for (ci, group) in [session_items, agent_items, view_items].iter().enumerate() {
                if ci > 0 {
                    spans.push(Span::raw(" ".repeat(gap)));
                }
                if let Some(&(k, d)) = group.get(i) {
                    spans.extend(leader_item_spans(k, d, 3, col_w));
                } else {
                    spans.push(Span::raw(" ".repeat(col_w)));
                }
            }
            lines.push(Line::from(spans));
        }
    } else if inner_w >= 42 {
        let gap = 3usize;
        let col_w = (inner_w - gap) / 2;
        let hdr = |name: &'static str| {
            let pad = col_w.saturating_sub(str_width(name));
            vec![
                Span::styled(name, heading_style),
                Span::raw(" ".repeat(pad)),
            ]
        };
        let mut h_spans = Vec::new();
        h_spans.extend(hdr("session"));
        h_spans.push(Span::raw(" ".repeat(gap)));
        h_spans.extend(hdr("agent"));
        lines.push(Line::from(h_spans));

        let top_rows = session_items.len().max(agent_items.len());
        for i in 0..top_rows {
            let mut spans = Vec::new();
            if let Some(&(k, d)) = session_items.get(i) {
                spans.extend(leader_item_spans(k, d, 3, col_w));
            } else {
                spans.push(Span::raw(" ".repeat(col_w)));
            }
            spans.push(Span::raw(" ".repeat(gap)));
            if let Some(&(k, d)) = agent_items.get(i) {
                spans.extend(leader_item_spans(k, d, 3, col_w));
            } else {
                spans.push(Span::raw(" ".repeat(col_w)));
            }
            lines.push(Line::from(spans));
        }

        lines.push(Line::from(""));
        lines.push(Line::styled("view", heading_style));
        let half = view_items.len().div_ceil(2);
        for i in 0..half {
            let mut spans = Vec::new();
            if let Some(&(k, d)) = view_items.get(i) {
                spans.extend(leader_item_spans(k, d, 3, col_w));
            }
            if let Some(&(k, d)) = view_items.get(i + half) {
                spans.push(Span::raw(" ".repeat(gap)));
                spans.extend(leader_item_spans(k, d, 3, col_w));
            }
            lines.push(Line::from(spans));
        }
    } else {
        for (gi, (title, group)) in [
            ("session", session_items),
            ("agent", agent_items),
            ("view", view_items),
        ]
        .iter()
        .enumerate()
        {
            if gi > 0 {
                lines.push(Line::from(""));
            }
            lines.push(Line::styled(*title, heading_style));
            for &(k, d) in *group {
                lines.push(Line::from(leader_item_spans(k, d, 3, inner_w)));
            }
        }
    }

    let h = (lines.len() as u16 + 2).min(max_avail_h);
    let x = status.x + (status.width.saturating_sub(w)) / 2;
    let area = Rect {
        x,
        y: status.y.saturating_sub(h),
        width: w,
        height: h,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ASK))
        .title(Line::from(vec![
            Span::raw(" "),
            Span::styled(
                "commands",
                Style::new().fg(ASK).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
        ]))
        .title_bottom(hint_line(&[("Esc", "cancel")]).right_aligned())
        .padding(Padding::horizontal(2));

    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let [_, v, _] = Layout::new(
        Direction::Vertical,
        [
            Constraint::Fill(1),
            Constraint::Length(h.min(area.height)),
            Constraint::Fill(1),
        ],
    )
    .areas(area);
    let [_, c, _] = Layout::new(
        Direction::Horizontal,
        [
            Constraint::Fill(1),
            Constraint::Length(w.min(area.width)),
            Constraint::Fill(1),
        ],
    )
    .areas(v);
    c
}

/// Rounded modal frame with a coloured border and a hint line on the bottom edge.
fn modal(title: impl Into<String>, color: Color, hint: Line<'static>) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(color))
        .title(Line::from(vec![
            Span::raw(" "),
            Span::styled(
                title.into(),
                Style::new().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
        ]))
        .title_bottom(hint.right_aligned())
        .padding(Padding::new(2, 2, 1, 1))
}

fn hint_line(pairs: &[(&'static str, &'static str)]) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (i, (k, what)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", DIM));
        }
        spans.extend(key_hint(k, what));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

fn picker_status_badge(status: AgentStatus) -> (&'static str, Color) {
    match status {
        AgentStatus::Ready => ("● installed", OK),
        AgentStatus::NeedsLogin => ("○ needs login", WARN),
        AgentStatus::NeedsInstall => ("↓ will install", ACCENT),
        AgentStatus::Missing => ("✗ not installed", ERR),
    }
}

fn render_picker(f: &mut Frame, app: &App) {
    let area = centered(f.area(), 58, app.picker.len() as u16 + 4);
    let inner_w = area.width.saturating_sub(8) as usize;
    let title = if app.picker_isolated {
        "new session · worktree"
    } else {
        "new session · current directory"
    };
    let items: Vec<ListItem> = app
        .picker
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let idx = format!("{} ", i + 1);
            let mut spans = vec![Span::styled(idx.clone(), DIM)];
            if let Some(status) = app.picker_status.get(i).copied() {
                let (badge, color) = picker_status_badge(status);
                let idx_len = idx.chars().count();
                let badge_len = badge.chars().count();
                let name_room = inner_w.saturating_sub(idx_len + badge_len + 2);
                let name = if name_room > 0 {
                    fit(a.name, name_room)
                } else {
                    a.name.to_string()
                };
                let gap = inner_w
                    .saturating_sub(idx_len + name.chars().count() + badge_len)
                    .max(2);
                spans.push(Span::raw(name));
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(Span::styled(badge, Style::new().fg(color)));
            } else {
                spans.push(Span::raw(a.name));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.picker_cursor));
    let list = List::new(items)
        .block(modal(
            title,
            ACCENT,
            hint_line(&[("Enter", "choose"), ("Esc", "close")]),
        ))
        .highlight_symbol("▌ ")
        .highlight_style(BOLD.fg(ACCENT).bg(SELECTED_BG));
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, &mut state);
}

fn render_switcher(f: &mut Frame, app: &App) {
    let order = app.switcher_order();
    let grouped = app.sessions.iter().any(|s| s.task.is_some());
    // Count group header rows so the modal height fits all sessions cleanly.
    let mut header_count = 0usize;
    if grouped {
        let mut last_group: Option<Option<&str>> = None;
        for &si in &order {
            let g = app.sessions[si].task.as_deref();
            if last_group != Some(g) {
                header_count += 1;
                last_group = Some(g);
            }
        }
    }
    let rows = (order.len() + header_count) as u16;
    let area = centered(f.area(), 78, rows + 4);
    // 2 borders + 4 horizontal padding + 2 highlight symbol ("▌ ").
    let inner_w = area.width.saturating_sub(8) as usize;
    let mut items: Vec<ListItem> = Vec::with_capacity(order.len() + header_count);
    let mut selected_row = 0usize;
    let mut last_group: Option<Option<&str>> = None;
    for (vis_idx, &si) in order.iter().enumerate() {
        let s = &app.sessions[si];
        if grouped {
            let g = s.task.as_deref();
            if last_group != Some(g) {
                let heading = match g {
                    Some(name) => Line::from(vec![
                        Span::styled("▾ ", Style::new().fg(ASK)),
                        Span::styled(
                            name.to_string(),
                            Style::new().fg(ASK).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    None => Line::styled("▾ ungrouped", DIM),
                };
                items.push(ListItem::new(heading));
                last_group = Some(g);
            }
        }
        if vis_idx == app.switcher_cursor {
            selected_row = items.len();
        }
        let (g, c) = status_glyph(s.status);
        let (glyph, glyph_style) = if matches!(
            s.status,
            Status::AwaitingPermission | Status::AwaitingQuestion
        ) {
            ("◆", Style::new().fg(ASK).add_modifier(Modifier::BOLD))
        } else if s.attention {
            ("★", Style::new().fg(OK).add_modifier(Modifier::BOLD))
        } else if s.status == Status::Running {
            (spinner(s), Style::new().fg(c))
        } else {
            (g, Style::new().fg(c))
        };

        let wt_spans = worktree_state_spans(s);
        let wt_w: usize = wt_spans.iter().map(|sp| sp.content.chars().count()).sum();

        let ctx_badge: Option<(String, Style)> = s.usage.context_pct().map(|pct| {
            let used = s.usage.context_used.unwrap_or(0);
            let size = s.usage.context_size.unwrap_or(1);
            let label = format!("ctx {}", format_pct(used, size));
            let style = if pct >= 80.0 {
                Style::new().fg(ERR).add_modifier(Modifier::BOLD)
            } else if pct >= 60.0 {
                Style::new().fg(WARN)
            } else {
                DIM
            };
            (label, style)
        });
        let ctx_w = ctx_badge.as_ref().map_or(0, |(t, _)| 2 + t.chars().count());

        let trailing: Option<(String, Style)> = if s.status == Status::AwaitingPermission {
            Some((
                "◆ needs permission".into(),
                Style::new().fg(ASK).add_modifier(Modifier::BOLD),
            ))
        } else if s.status == Status::AwaitingQuestion {
            Some((
                "◆ needs answer".into(),
                Style::new().fg(ASK).add_modifier(Modifier::BOLD),
            ))
        } else if s.attention {
            Some((
                "★ done".into(),
                Style::new().fg(OK).add_modifier(Modifier::BOLD),
            ))
        } else if s.status != Status::Idle {
            let mut label = status_label(s).0;
            if !s.queue.is_empty() {
                label.push_str(&format!(" · {} queued", s.queue.len()));
            }
            Some((label, Style::new().fg(c)))
        } else if !s.queue.is_empty() {
            Some((format!("{} queued", s.queue.len()), Style::new().fg(WARN)))
        } else {
            None
        };
        let trailing_w = trailing.as_ref().map_or(0, |(t, _)| 2 + t.chars().count());

        let indent = if grouped { "  " } else { "" };
        let idx_str = format!("{indent}{} ", vis_idx + 1);
        let avail = inner_w.saturating_sub(idx_str.chars().count() + 2 + wt_w + ctx_w + trailing_w);

        let title = s.display_title();
        let place = match &s.worktree {
            Some(wt) => format!("⎇ {}", wt.branch),
            None => match s.origin_cwd().filter(|c| *c != app.cwd()) {
                Some(origin) => {
                    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
                    format_cwd(origin, home.as_deref())
                }
                None => "current directory".to_string(),
            },
        };
        let title_w = title.chars().count();
        let place_w = place.chars().count();
        let (title_room, place_room) = if title_w + 2 + place_w <= avail {
            (title_w, place_w)
        } else {
            let tr = avail
                .saturating_sub(place_w.min(avail / 2) + 2)
                .max(8)
                .min(avail);
            let shown_t = title_w.min(tr);
            let pr = avail.saturating_sub(shown_t + 2);
            (tr, pr)
        };

        let mut spans = vec![
            Span::styled(idx_str, DIM),
            Span::styled(format!("{glyph} "), glyph_style),
        ];
        if title_w <= title_room {
            match &s.label {
                Some(lbl) => {
                    spans.push(Span::raw(lbl.clone()));
                    spans.push(Span::styled(format!(" · {}", s.spec.name), DIM));
                }
                None => spans.push(Span::raw(s.spec.name)),
            }
        } else {
            spans.push(Span::raw(fit(&title, title_room)));
        }
        if place_room >= 3 {
            let place_style = if s.label.is_none() && s.worktree.is_some() {
                Style::new().fg(CODE_FG)
            } else {
                DIM
            };
            spans.push(Span::styled(
                format!("  {}", fit(&place, place_room)),
                place_style,
            ));
        }
        spans.extend(wt_spans);
        if let Some((text, style)) = ctx_badge {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(text, style));
        }
        if let Some((text, style)) = trailing {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(text, style));
        }
        items.push(ListItem::new(Line::from(spans)));
    }
    let mut state = ListState::default();
    if !order.is_empty() {
        state.select(Some(selected_row));
    }
    let list = List::new(items)
        .block(modal(
            "sessions",
            ACCENT,
            hint_line(&[
                ("Enter", "switch"),
                ("r", "rename"),
                ("t", "task"),
                ("h", "history"),
                ("Esc", "close"),
            ]),
        ))
        .highlight_symbol("▌ ")
        .highlight_style(BOLD.fg(ACCENT).bg(SELECTED_BG));
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, &mut state);
}

fn render_rename(f: &mut Frame, app: &App) {
    let area = centered(f.area(), 52, 5);
    let block = modal(
        "rename session",
        ACCENT,
        hint_line(&[("Enter", "save"), ("Esc", "cancel")]),
    );
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);

    let room = (inner.width as usize).saturating_sub(3).max(1);
    let len = app.rename_buf.chars().count();
    let off = (len + 1).saturating_sub(room);
    let visible: String = app.rename_buf.chars().skip(off).collect();
    let line = if app.rename_buf.is_empty() {
        Line::from(vec![
            Span::styled("› ", Style::new().fg(ACCENT)),
            Span::styled("session label (empty clears)", DIM),
        ])
    } else {
        Line::from(vec![
            Span::styled("› ", Style::new().fg(ACCENT)),
            Span::raw(visible),
        ])
    };
    f.render_widget(Paragraph::new(line), inner);
    let x = inner.x + 2 + (len - off) as u16;
    if x < inner.right() && inner.height > 0 {
        let pos = (x, inner.y);
        f.set_cursor_position(pos);
        app.cursor_pos.set(Some(pos));
    }
}

fn render_task(f: &mut Frame, app: &App) {
    let existing = app.existing_tasks();
    let height = if existing.is_empty() { 5 } else { 7 };
    let area = centered(f.area(), 56, height);
    let hints: &[(&str, &str)] = if existing.is_empty() {
        &[("Enter", "save"), ("Esc", "cancel")]
    } else {
        &[("Enter", "save"), ("Tab", "cycle"), ("Esc", "cancel")]
    };
    let block = modal("assign task", ASK, hint_line(hints));
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);

    let room = (inner.width as usize).saturating_sub(3).max(1);
    let len = app.task_buf.chars().count();
    let off = (len + 1).saturating_sub(room);
    let visible: String = app.task_buf.chars().skip(off).collect();
    let mut lines = vec![if app.task_buf.is_empty() {
        Line::from(vec![
            Span::styled("› ", Style::new().fg(ASK)),
            Span::styled("task name (empty clears)", DIM),
        ])
    } else {
        Line::from(vec![
            Span::styled("› ", Style::new().fg(ASK)),
            Span::raw(visible),
        ])
    }];
    if !existing.is_empty() {
        lines.push(Line::from(""));
        let mut pills = vec![Span::styled("existing: ", DIM)];
        for (i, t) in existing.iter().enumerate() {
            if i > 0 {
                pills.push(Span::styled(" · ", DIM));
            }
            let style = if t == app.task_buf.trim() {
                Style::new().fg(ASK).add_modifier(Modifier::BOLD)
            } else {
                DIM
            };
            pills.push(Span::styled(t.clone(), style));
        }
        lines.push(Line::from(pills));
    }
    f.render_widget(Paragraph::new(lines), inner);
    let x = inner.x + 2 + (len - off) as u16;
    if x < inner.right() && inner.height > 0 {
        let pos = (x, inner.y);
        f.set_cursor_position(pos);
        app.cursor_pos.set(Some(pos));
    }
}

/// Truncate a path from the left so the trailing directory name stays visible.
fn fit_path(text: &str, width: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "…".to_string();
    }
    let start = chars.len() - (width - 1);
    let mut out = String::with_capacity(width);
    out.push('…');
    out.extend(&chars[start..]);
    out
}

fn format_age(updated_ms: u128, now_ms: u128) -> String {
    if updated_ms == 0 || now_ms < updated_ms {
        return String::new();
    }
    let secs = (now_ms - updated_ms) / 1000;
    if secs < 60 {
        "now".into()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

fn render_history(f: &mut Frame, app: &App) {
    let (local_count, total_count) = app.history_counts();
    let title = if app.history_all_dirs {
        format!("history · all dirs ({total_count})")
    } else {
        format!("history · this dir ({local_count}/{total_count})")
    };
    let scope_hint = if app.history_all_dirs {
        "this dir"
    } else {
        "all dirs"
    };
    let desired_h = (app.history_filtered.len().clamp(3, 14) + 6) as u16;
    let area = centered(f.area(), 92, desired_h);
    let hints = if app.history_searching {
        hint_line(&[
            ("Enter", "open"),
            ("Tab", scope_hint),
            ("^X", "delete"),
            ("Esc", "browse"),
        ])
    } else {
        let esc_hint = if app.history_query.is_empty() {
            "close"
        } else {
            "clear"
        };
        hint_line(&[
            ("j/k", "move"),
            ("/", "search"),
            ("Enter", "open"),
            ("Tab", scope_hint),
            ("x", "delete"),
            ("Esc", esc_hint),
        ])
    };
    let block = modal(title, ACCENT, hints);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let search_area = Rect { height: 1, ..inner };
    let list_area = Rect {
        y: inner.y + 2,
        height: inner.height.saturating_sub(2),
        ..inner
    };

    let room = (search_area.width as usize).saturating_sub(3).max(1);
    let qlen = app.history_query.chars().count();
    let off = (qlen + 1).saturating_sub(room);
    let visible_q: String = app.history_query.chars().skip(off).collect();
    let search_line = if app.history_searching {
        if app.history_query.is_empty() {
            Line::from(vec![
                Span::styled("/ ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Span::styled("search by task, label, agent, dir, or prompt…", DIM),
            ])
        } else {
            Line::from(vec![
                Span::styled("/ ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Span::raw(visible_q),
            ])
        }
    } else if app.history_query.is_empty() {
        Line::from(vec![
            Span::styled("/ ", DIM),
            Span::styled("press / to search…", DIM),
        ])
    } else {
        Line::from(vec![
            Span::styled("/ ", Style::new().fg(ACCENT)),
            Span::raw(visible_q),
        ])
    };
    f.render_widget(Paragraph::new(search_line), search_area);
    if app.history_searching {
        let cx = search_area.x + 2 + (qlen - off) as u16;
        if cx < search_area.right() {
            let pos = (cx, search_area.y);
            f.set_cursor_position(pos);
            app.cursor_pos.set(Some(pos));
        }
    }

    if list_area.height == 0 {
        return;
    }
    if app.history_filtered.is_empty() {
        let empty_msg = if app.history_items.is_empty() {
            "no saved sessions yet"
        } else if !app.history_all_dirs && total_count > 0 && app.history_query.is_empty() {
            "no saved sessions for this directory (press Tab for all dirs)"
        } else {
            "no matching sessions"
        };
        f.render_widget(Paragraph::new(Line::styled(empty_msg, DIM)), list_area);
        return;
    }

    let now_ms = u128::from(crate::store::now_millis());
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    // Reserve 2 cells for highlight symbol ("▌ ").
    let row_w = list_area.width.saturating_sub(2) as usize;
    let items: Vec<ListItem> = app
        .history_filtered
        .iter()
        .filter_map(|&idx| app.history_items.get(idx))
        .map(|item| {
            let rec = &item.record;
            let (glyph, glyph_style) = if item.is_open {
                ("●", Style::new().fg(OK))
            } else if rec.session_id.is_some() {
                ("↺", Style::new().fg(ACCENT))
            } else {
                ("○", DIM)
            };
            let agent_name = crate::agent::find(&rec.agent).map_or(rec.agent.as_str(), |a| a.name);
            let title = match &rec.label {
                Some(lbl) => format!("{lbl} · {agent_name}"),
                None => agent_name.to_string(),
            };
            let task_tag = rec.task.as_deref().map(|t| format!("[{t}] "));
            let age = format_age(rec.effective_updated_at(&item.key), now_ms);
            let status_tag = if item.is_open {
                "open".to_string()
            } else if rec.closed {
                if age.is_empty() {
                    "closed".to_string()
                } else {
                    format!("closed · {age}")
                }
            } else {
                age
            };
            let dir_tag = if app.history_all_dirs || rec.cwd != app.cwd() {
                Some(format_cwd(&rec.cwd, home.as_deref()))
            } else {
                rec.worktree.as_ref().map(|w| format!("⎇ {}", w.branch))
            };

            let mut right_parts: Vec<(String, Style)> = Vec::new();
            if let Some(d) = dir_tag {
                let shown = if d.starts_with('⎇') {
                    fit(&d, 24)
                } else {
                    fit_path(&d, 24)
                };
                right_parts.push((shown, DIM));
            }
            if !status_tag.is_empty() {
                let style = if item.is_open {
                    Style::new().fg(OK)
                } else {
                    DIM
                };
                right_parts.push((status_tag, style));
            }
            let right_w: usize = right_parts.iter().map(|(t, _)| 2 + t.chars().count()).sum();

            let mut used = 2usize; // glyph + space
            let mut spans = vec![Span::styled(format!("{glyph} "), glyph_style)];
            if let Some(tag) = task_tag {
                let tag_fit = fit(&tag, 18);
                used += tag_fit.chars().count();
                spans.push(Span::styled(
                    tag_fit,
                    Style::new().fg(ASK).add_modifier(Modifier::BOLD),
                ));
            }
            let left_budget = row_w.saturating_sub(used + right_w);
            let title_w = title.chars().count();
            if item.preview.is_empty() || left_budget <= title_w + 6 {
                let shown = fit(&title, left_budget.max(8));
                spans.push(Span::raw(shown));
            } else {
                match &rec.label {
                    Some(lbl) => {
                        spans.push(Span::raw(lbl.clone()));
                        spans.push(Span::styled(format!(" · {agent_name}"), DIM));
                    }
                    None => spans.push(Span::raw(agent_name.to_string())),
                }
                let prev_budget = left_budget.saturating_sub(title_w + 2);
                if prev_budget >= 4 {
                    spans.push(Span::styled(
                        format!("  {}", fit(&item.preview, prev_budget)),
                        DIM,
                    ));
                }
            }
            for (text, style) in right_parts {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(text, style));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.history_cursor));
    let list = List::new(items)
        .highlight_symbol("▌ ")
        .highlight_style(BOLD.fg(ACCENT).bg(SELECTED_BG));
    f.render_stateful_widget(list, list_area, &mut state);
}

/// Build a dot-and-line effort slider like `●━━━●━━━○───○  high`.
fn effort_slider_spans(idx: usize, total: usize, label: &str, focused: bool) -> Vec<Span<'static>> {
    let seg = if total <= 4 { 4 } else { 2 };
    let mut active = String::new();
    let mut inactive = String::new();
    for i in 0..total {
        if i <= idx {
            if i > 0 {
                for _ in 0..seg {
                    active.push('━');
                }
            }
            active.push('●');
        } else {
            for _ in 0..seg {
                inactive.push('─');
            }
            inactive.push('○');
        }
    }
    let active_style = if focused { BOLD.fg(ACCENT) } else { BOLD };
    let label_style = if focused { BOLD.fg(ACCENT) } else { DIM };
    vec![
        Span::styled(active, active_style),
        Span::styled(inactive, DIM),
        Span::styled(format!("  {label}"), label_style),
    ]
}

fn render_models(f: &mut Frame, app: &App) {
    let Some(s) = app.current() else { return };
    let current = s.model();
    let rows = app.model_rows();
    let active_row = rows.get(app.model_cursor);
    let extra_opts = app.visible_model_extra_options();
    let has_variant_selector = active_row.is_some_and(|r| r.variants.len() > 1);
    let has_effort_slider = !s.effort.available.is_empty();
    let mut sub_rows = 0u16;
    if has_variant_selector {
        sub_rows += 1;
    }
    sub_rows += extra_opts.len() as u16;
    if has_effort_slider {
        sub_rows += 1;
    }

    let list_rows = rows.len().clamp(1, 10) as u16;
    let extra_panel_h = if sub_rows > 0 { sub_rows + 1 } else { 0 };
    // border (2) + search (1) + blank (1) + list + optional divider & sub-rows
    let height = 4 + list_rows + extra_panel_h;
    let width = if sub_rows > 0 { 68 } else { 56 };
    let area = centered(f.area(), width, height);

    let step_label = match app.active_model_step_field() {
        Some(ModelField::Effort) => "effort",
        Some(ModelField::ExtraConfig(id))
            if extra_opts
                .iter()
                .find(|o| o.id == id)
                .is_some_and(is_effort_extra_option) =>
        {
            "effort"
        }
        _ => "adjust",
    };

    let hints = if app.model_search_active {
        hint_line(&[
            ("↑/↓", "nav"),
            ("Enter", "choose"),
            ("Tab", "field"),
            ("Esc", "done"),
        ])
    } else if sub_rows > 0 {
        hint_line(&[
            ("/", "search"),
            ("↑/↓", "nav"),
            ("←/→", step_label),
            ("Tab", "field"),
            ("Enter", "choose"),
            ("Esc", "close"),
        ])
    } else {
        hint_line(&[("/", "search"), ("Enter", "choose"), ("Esc", "close")])
    };

    let blk = modal("model", ACCENT, hints);
    let inner = blk.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(blk, area);
    if inner.width < 10 || inner.height < 3 {
        return;
    }

    let mut constraints = vec![
        Constraint::Length(1), // Search
        Constraint::Length(1), // Spacer
        Constraint::Length(list_rows),
    ];
    if sub_rows > 0 {
        constraints.push(Constraint::Length(1)); // Divider
        constraints.push(Constraint::Length(sub_rows));
    }
    let chunks = Layout::vertical(constraints).split(inner);

    // 1. Search bar
    let search_spans = if app.model_search_active {
        vec![
            Span::styled(" Search: ", DIM),
            Span::raw(app.model_search.clone()),
            Span::styled("▌", Style::default().fg(ACCENT)),
        ]
    } else if app.model_search.is_empty() {
        vec![
            Span::styled(" Search: ", DIM),
            Span::styled("press / to filter", DIM),
        ]
    } else {
        vec![
            Span::styled(" Search: ", DIM),
            Span::raw(app.model_search.clone()),
        ]
    };
    f.render_widget(Paragraph::new(Line::from(search_spans)), chunks[0]);

    // 2. Model list
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled("  no matching models", DIM))),
            chunks[2],
        );
    } else {
        let list_focused = app.model_focus == ModelField::List;
        let items: Vec<ListItem> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let is_current = current.is_some_and(|c| row.variants.iter().any(|v| v.id == c));
                let mut spans = vec![
                    Span::styled(format!("{} ", i + 1), DIM),
                    Span::raw(row.label.clone()),
                ];
                if row.variants.len() > 1 && i != app.model_cursor {
                    if let Some(cur_var) =
                        current.and_then(|c| row.variants.iter().find(|v| v.id == c))
                    {
                        spans.push(Span::styled(format!(" ({})", cur_var.short_label), DIM));
                    }
                }
                if is_current {
                    spans.push(Span::styled("  (current)", DIM));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let mut state = ListState::default();
        state.select(Some(app.model_cursor));
        let highlight_style = if list_focused {
            BOLD.fg(ACCENT).bg(SELECTED_BG)
        } else {
            Style::default().fg(ACCENT)
        };
        let list = List::new(items)
            .highlight_symbol(if list_focused { "▌ " } else { "  " })
            .highlight_style(highlight_style);
        f.render_stateful_widget(list, chunks[2], &mut state);
    }

    // 3. Optional divider + sub-fields (Orchestrator variants / extra ACP options / Effort)
    if sub_rows > 0 {
        let div = "─".repeat(chunks[3].width as usize);
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(div, DIM))),
            chunks[3],
        );

        let mut lines: Vec<Line> = Vec::new();
        if let Some(row) = active_row.filter(|r| r.variants.len() > 1) {
            let focused = app.model_focus == ModelField::Variant;
            let vi = app
                .model_variant_cursor
                .min(row.variants.len().saturating_sub(1));
            let var = &row.variants[vi];
            let role = if row.is_orchestrator {
                "Planner "
            } else {
                "Variant "
            };
            let marker = if focused { "▸ " } else { "  " };
            let arrow_style = if focused {
                Style::default().fg(ACCENT)
            } else {
                DIM
            };
            let val_style = if focused {
                BOLD.fg(ACCENT)
            } else {
                Style::default()
            };
            lines.push(Line::from(vec![
                Span::styled(marker, arrow_style),
                Span::styled(format!("{role:<10}"), if focused { BOLD } else { DIM }),
                Span::styled("◂ ", arrow_style),
                Span::styled(format!("[{}]", var.short_label), val_style),
                Span::styled(" ▸  ", arrow_style),
                Span::styled(format!("{} of {}", vi + 1, row.variants.len()), DIM),
            ]));
        }

        for opt in &extra_opts {
            let focused = matches!(&app.model_focus, ModelField::ExtraConfig(id) if id == &opt.id);
            let ci = app
                .model_extra_cursors
                .get(&opt.id)
                .copied()
                .unwrap_or(0)
                .min(opt.available.len().saturating_sub(1));
            let val = &opt.available[ci];
            let marker = if focused { "▸ " } else { "  " };
            let arrow_style = if focused {
                Style::default().fg(ACCENT)
            } else {
                DIM
            };
            let is_effort_opt = is_effort_extra_option(opt);
            let mut spans = vec![
                Span::styled(marker, arrow_style),
                Span::styled(
                    format!("{:<10}", opt.name),
                    if focused { BOLD } else { DIM },
                ),
            ];
            if is_effort_opt {
                spans.extend(effort_slider_spans(
                    ci,
                    opt.available.len(),
                    &val.name,
                    focused,
                ));
            } else {
                let val_style = if focused {
                    BOLD.fg(ACCENT)
                } else {
                    Style::default()
                };
                spans.extend([
                    Span::styled("◂ ", arrow_style),
                    Span::styled(format!("[{}]", val.name), val_style),
                    Span::styled(" ▸  ", arrow_style),
                    Span::styled(format!("{} of {}", ci + 1, opt.available.len()), DIM),
                ]);
            }
            lines.push(Line::from(spans));
        }

        if has_effort_slider {
            let focused = app.model_focus == ModelField::Effort;
            let ei = app
                .model_effort_cursor
                .unwrap_or(0)
                .min(s.effort.available.len().saturating_sub(1));
            let eff = &s.effort.available[ei];
            let marker = if focused { "▸ " } else { "  " };
            let arrow_style = if focused {
                Style::default().fg(ACCENT)
            } else {
                DIM
            };
            let mut spans = vec![
                Span::styled(marker, arrow_style),
                Span::styled(
                    format!("{:<10}", "Effort"),
                    if focused { BOLD } else { DIM },
                ),
            ];
            spans.extend(effort_slider_spans(
                ei,
                s.effort.available.len(),
                &eff.name,
                focused,
            ));
            lines.push(Line::from(spans));
        }

        f.render_widget(Paragraph::new(lines), chunks[4]);
    }
}

fn render_effort(f: &mut Frame, app: &App) {
    let Some(s) = app.current() else { return };
    let current = s.effort();
    let has_desc = s.effort.available.iter().any(|e| e.description.is_some());
    let width = if has_desc { 62 } else { 44 };
    let area = centered(f.area(), width, s.effort.available.len() as u16 + 4);
    let inner_w = area.width.saturating_sub(8) as usize;
    let items: Vec<ListItem> = s
        .effort
        .available
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mark = if current == Some(e.id.as_str()) {
                " ✓"
            } else {
                ""
            };
            let idx = format!("{} ", i + 1);
            let label = format!("{}{mark}", e.name);
            let mut spans = vec![Span::styled(idx.clone(), DIM), Span::raw(label.clone())];
            if let Some(desc) = &e.description {
                let used = idx.chars().count() + label.chars().count() + 2;
                let room = inner_w.saturating_sub(used);
                if room >= 4 {
                    spans.push(Span::styled(format!("  {}", fit(desc, room)), DIM));
                }
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.effort_cursor));
    let list = List::new(items)
        .block(modal(
            "effort",
            ACCENT,
            hint_line(&[("Enter", "choose"), ("Esc", "close")]),
        ))
        .highlight_symbol("▌ ")
        .highlight_style(BOLD.fg(ACCENT).bg(SELECTED_BG));
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, &mut state);
}

fn session_mode_style(id: &str, name: &str) -> Style {
    let lower_id = id.to_ascii_lowercase();
    let lower_name = name.to_ascii_lowercase();
    if lower_id.contains("bypass")
        || lower_id.contains("yolo")
        || lower_id.contains("dontask")
        || lower_id == "auto"
        || lower_name.contains("bypass")
        || lower_name.contains("yolo")
        || lower_name == "auto"
    {
        Style::new().fg(WARN)
    } else if lower_id.contains("plan")
        || lower_id.contains("architect")
        || lower_id == "ask"
        || lower_name.contains("plan")
    {
        Style::new().fg(ACCENT)
    } else if lower_id.contains("accept") || lower_name.contains("accept") {
        Style::new().fg(OK)
    } else {
        DIM
    }
}

fn render_session_mode(f: &mut Frame, app: &App) {
    let Some(s) = app.current() else { return };
    let current = s.session_mode();
    let has_desc = s.modes.available.iter().any(|m| m.description.is_some());
    let width = if has_desc { 66 } else { 44 };
    let area = centered(f.area(), width, s.modes.available.len() as u16 + 4);
    let inner_w = area.width.saturating_sub(8) as usize;
    let items: Vec<ListItem> = s
        .modes
        .available
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mark = if current == Some(m.id.as_str()) {
                " ✓"
            } else {
                ""
            };
            let idx = format!("{} ", i + 1);
            let label = format!("{}{mark}", m.name);
            let mut spans = vec![Span::styled(idx.clone(), DIM), Span::raw(label.clone())];
            if let Some(desc) = &m.description {
                let used = idx.chars().count() + label.chars().count() + 2;
                let room = inner_w.saturating_sub(used);
                if room >= 4 {
                    spans.push(Span::styled(format!("  {}", fit(desc, room)), DIM));
                }
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.session_mode_cursor));
    let list = List::new(items)
        .block(modal(
            "mode",
            ACCENT,
            hint_line(&[("Enter", "choose"), ("Esc", "close")]),
        ))
        .highlight_symbol("▌ ")
        .highlight_style(BOLD.fg(ACCENT).bg(SELECTED_BG));
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, &mut state);
}

fn render_help(f: &mut Frame) {
    let heading = |title: &'static str| {
        Line::styled(title, Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))
    };
    let row = |key: &'static str, what: &'static str| {
        Line::from(vec![
            Span::styled(format!("  {key:<14} "), BOLD),
            Span::raw(what),
        ])
    };
    let pair = |k1: &'static str, d1: &'static str, k2: &'static str, d2: &'static str| {
        Line::from(vec![
            Span::styled(format!("  {k1:<9} "), BOLD),
            Span::raw(format!("{d1:<20}")),
            Span::styled(format!("{k2:<7} "), BOLD),
            Span::raw(d2),
        ])
    };

    let lines = vec![
        heading("prompt (vim)"),
        row("i / Enter", "insert mode, Esc for normal"),
        row("Enter / C-s", "send or queue / send now (also C-Enter)"),
        row("S-Enter / C-j", "insert newline (also Alt-Enter)"),
        row("C-v / Alt-v", "paste clipboard image (or drop file path)"),
        row("↑/↓  C-x", "edit queued or history · clear queue"),
        row("/ @  d c y u", "slash (/clear, …), mentions, vim & undo"),
        Line::from(""),
        heading("commands (Space in normal · C-a anywhere)"),
        pair("n", "new worktree", "N", "new here"),
        pair("s / Tab", "switcher", "h", "history (/history)"),
        pair("j / k", "next / prev", "T", "task (/task)"),
        pair("d", "close session", "r", "rename session"),
        pair("M", "model (/model)", "e", "effort (/effort)"),
        pair("o", "mode (/mode)", "u", "usage (/usage)"),
        pair("b / B", "sidebar hide/focus", "t", "thoughts & tools"),
        pair("x", "clear queue", "v / /", "image / search"),
        pair("m", "mouse toggle", "g/G ? q", "scroll / help / quit"),
        Line::from(""),
        heading("session & scroll"),
        row("S-Tab / C-o", "cycle session mode / toggle details"),
        row("PgUp/Dn C-u/d", "scroll transcript · / n N search"),
        row("C-c / C-d", "cancel turn or quit / quit · drag copy"),
    ];

    let area = centered(f.area(), 68, lines.len() as u16 + 4);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).block(modal("help", ACCENT, hint_line(&[("Esc/q/?", "close")]))),
        area,
    );
}

fn render_usage(f: &mut Frame, app: &App) {
    let Some(s) = app.current() else { return };
    let quota_supported = crate::agent::quota::supports_quota(s.spec.id);
    let frame = f.area();
    let target_w = if quota_supported { 76 } else { 66 };
    let modal_w = target_w
        .min(frame.width.saturating_sub(2))
        .max(frame.width.min(36));
    let inner_w = modal_w.saturating_sub(6) as usize;
    let bar_w = inner_w.saturating_sub(12).clamp(10, 48);

    let heading = |title: &'static str| {
        Line::styled(title, Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))
    };
    let kv = |label: &'static str, value: String, style: Style| {
        Line::from(vec![
            Span::styled(format!("  {label:<12} "), DIM),
            Span::styled(value, style),
        ])
    };

    let mut header = vec![Span::styled(s.display_title(), BOLD)];
    if let Some(m) = s.model_name() {
        header.push(Span::styled(format!("  · {m}"), DIM));
    }
    if let Some(e) = s.effort_name() {
        header.push(Span::styled(format!("  · effort: {e}"), DIM));
    }
    if let (Some(mode_id), Some(mode_name)) = (s.session_mode(), s.session_mode_name()) {
        header.push(Span::styled(
            format!("  · mode: {mode_name}"),
            session_mode_style(mode_id, &mode_name),
        ));
    }
    let mut lines: Vec<Line<'static>> = vec![Line::from(header), Line::from("")];

    let has_session_usage = s.usage.has_data();
    if has_session_usage {
        if let (Some(used), Some(size)) = (
            s.usage.context_used,
            s.usage.context_size.filter(|&sz| sz > 0),
        ) {
            let pct = (used as f64 / size as f64) * 100.0;
            let color = context_color(pct);
            lines.push(heading("context window"));
            let mut bar = vec![Span::raw("  ")];
            bar.extend(bracketed_bar_spans(pct, bar_w, color));
            bar.push(Span::styled(
                format!(" {pct:5.1}%"),
                Style::new().fg(color).add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::from(bar));
            lines.push(kv(
                "used",
                format!(
                    "{} / {} tokens",
                    format_tokens_exact(used),
                    format_tokens_exact(size)
                ),
                Style::new(),
            ));
            if size >= used {
                let rem = size - used;
                let rem_pct = (rem as f64 / size as f64) * 100.0;
                lines.push(kv(
                    "remaining",
                    format!("{} tokens ({rem_pct:.1}%)", format_tokens_exact(rem)),
                    DIM,
                ));
            } else {
                let over = used - size;
                lines.push(kv(
                    "over window",
                    format!("+{} tokens", format_tokens_exact(over)),
                    Style::new().fg(ERR).add_modifier(Modifier::BOLD),
                ));
            }
        }

        if let Some(cost) = &s.usage.cost {
            let formatted = if cost.currency.eq_ignore_ascii_case("USD") {
                format!("{} USD", format_cost(cost))
            } else {
                format_cost(cost)
            };
            lines.push(kv("session cost", formatted, Style::new()));
        }

        if let Some(status) = s.usage.cache.status() {
            let (val, style) = match status {
                CacheStatus::Warm { ttl, remaining } => {
                    let style = if remaining.as_secs() < 60 {
                        Style::new().fg(WARN)
                    } else {
                        Style::new().fg(OK)
                    };
                    (
                        format!(
                            "warm · {} left ({} TTL)",
                            format_cache_remaining(remaining),
                            ttl.label()
                        ),
                        style,
                    )
                }
                CacheStatus::Expired {
                    by_model_switch: true,
                    ..
                } => (
                    "cold (invalidated by model switch)".to_string(),
                    Style::new().fg(WARN),
                ),
                CacheStatus::Expired {
                    ttl,
                    by_model_switch: false,
                } => (
                    format!("expired ({} TTL elapsed)", ttl.label()),
                    Style::new().fg(WARN),
                ),
            };
            lines.push(kv("prompt cache", val, style));
        }

        if let Some(tok) = &s.usage.tokens {
            if lines.len() > 2 {
                lines.push(Line::from(""));
            }
            lines.push(heading("token usage"));
            lines.push(kv("total", format_tokens_exact(tok.total_tokens), BOLD));
            lines.push(kv(
                "input",
                format_tokens_exact(tok.input_tokens),
                Style::new(),
            ));
            lines.push(kv(
                "output",
                format_tokens_exact(tok.output_tokens),
                Style::new(),
            ));
            if let Some(uncached) = tok.uncached_input_tokens() {
                let total_input = tok.total_input_tokens();
                let style = if uncached >= 10_000 && uncached.saturating_mul(2) >= total_input {
                    Style::new().fg(WARN)
                } else {
                    Style::new()
                };
                lines.push(kv("uncached", format_tokens_exact(uncached), style));
            }
            if let Some(cr) = tok.cached_read_tokens.filter(|&v| v > 0) {
                let denom = tok.total_input_tokens();
                let val = if denom > 0 {
                    let hit = (cr as f64 / denom as f64) * 100.0;
                    format!("{} ({hit:.0}% cache hit)", format_tokens_exact(cr))
                } else {
                    format_tokens_exact(cr)
                };
                lines.push(kv("cache read", val, Style::new().fg(OK)));
            }
            if let Some(cw) = tok.cached_write_tokens.filter(|&v| v > 0) {
                lines.push(kv("cache write", format_tokens_exact(cw), DIM));
            }
            if let Some(th) = tok.thought_tokens.filter(|&v| v > 0) {
                lines.push(kv("thought", format_tokens_exact(th), DIM));
            }
        }
    } else if !quota_supported {
        lines.push(Line::styled("No context or token usage reported yet.", DIM));
        lines.push(Line::styled(
            "Updates appear once the agent reports ACP usage_update or turn usage.",
            DIM,
        ));
    }

    if quota_supported {
        if has_session_usage {
            lines.push(Line::from(""));
        }
        let entry = app.quota_for(s.spec.id);
        let mut q_head = vec![Span::styled(
            "account quota",
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        )];
        if let Some(e) = entry {
            if let Some(started) = e.loading_since {
                if e.report.is_some() {
                    q_head.push(Span::styled(
                        format!("  {} refreshing…", spinner_since(started)),
                        Style::new().fg(ACCENT),
                    ));
                }
            } else if let Some(at) = e.fetched_at {
                q_head.push(Span::styled(
                    format!("  · updated {}", format_elapsed_age(at)),
                    DIM,
                ));
            }
        }
        lines.push(Line::from(q_head));

        let wrap_w = inner_w.saturating_sub(2).max(16);
        match entry {
            Some(e) if e.report.is_some() => {
                if let Some(err) = &e.error {
                    for seg in wrap(&format!("Refresh failed: {err}"), wrap_w) {
                        lines.push(Line::styled(format!("  {seg}"), Style::new().fg(WARN)));
                    }
                }
                if let Some(report) = &e.report {
                    if let Some(acct) = &report.account {
                        lines.push(Line::from(vec![
                            Span::styled("  Account: ", DIM),
                            Span::styled(acct.clone(), BOLD),
                        ]));
                    }
                    if report.groups.is_empty() {
                        lines.push(Line::styled("  No quota groups reported.", DIM));
                    }
                    for group in &report.groups {
                        lines.push(Line::from(""));
                        lines.push(Line::styled(group.name.to_ascii_uppercase(), BOLD));
                        if let Some(desc) = &group.description {
                            for seg in wrap(desc, wrap_w) {
                                lines.push(Line::styled(
                                    format!("  {seg}"),
                                    Style::new().fg(ACCENT),
                                ));
                            }
                        }
                        for bucket in &group.buckets {
                            let pct = (bucket.remaining_fraction * 100.0).clamp(0.0, 100.0);
                            let color = quota_color(pct);
                            lines.push(Line::from(""));
                            lines.push(Line::styled(format!("  {}", bucket.name), BOLD));
                            let mut bar = vec![Span::raw("  ")];
                            bar.extend(bracketed_bar_spans(pct, bar_w, color));
                            bar.push(Span::styled(
                                format!(" {pct:6.2}%"),
                                Style::new().fg(color).add_modifier(Modifier::BOLD),
                            ));
                            lines.push(Line::from(bar));
                            let detail = if let Some(desc) = &bucket.description {
                                desc.clone()
                            } else if bucket.remaining_fraction <= 0.0 {
                                match &bucket.reset_time {
                                    Some(rt) => format!("Quota exhausted · resets {rt}"),
                                    None => "Quota exhausted".to_string(),
                                }
                            } else {
                                match &bucket.reset_time {
                                    Some(rt) if pct < 99.99 => {
                                        format!("Quota available · resets {rt}")
                                    }
                                    _ => "Quota available".to_string(),
                                }
                            };
                            for seg in wrap(&detail, wrap_w) {
                                lines
                                    .push(Line::styled(format!("  {seg}"), Style::new().fg(color)));
                            }
                        }
                    }
                    if let Some(note) = &report.description {
                        lines.push(Line::from(""));
                        for seg in wrap(note, inner_w.max(16)) {
                            lines.push(Line::styled(seg, DIM));
                        }
                    }
                }
            }
            Some(e) if e.loading_since.is_some() => {
                if let Some(started) = e.loading_since {
                    lines.push(Line::styled(
                        format!("  {} Fetching account quota…", spinner_since(started)),
                        Style::new().fg(ACCENT),
                    ));
                }
            }
            Some(e) if e.error.is_some() => {
                if let Some(err) = &e.error {
                    for seg in wrap(&format!("Failed to load quota: {err}"), wrap_w) {
                        lines.push(Line::styled(format!("  {seg}"), Style::new().fg(ERR)));
                    }
                    lines.push(Line::styled("  Press r to retry.", DIM));
                }
            }
            _ => {
                lines.push(Line::styled("  Press r to fetch account quota.", DIM));
            }
        }

        if !has_session_usage {
            lines.push(Line::from(""));
            lines.push(Line::styled("No context or token usage reported yet.", DIM));
        }
    }

    let total = lines.len();
    let max_h = frame.height.saturating_sub(2).max(frame.height.min(10));
    let natural_h = (total as u16).saturating_add(4);
    let needs_scroll = natural_h > max_h;
    let modal_h = if needs_scroll { max_h } else { natural_h };

    let title = if quota_supported {
        "usage & quota"
    } else {
        "usage & context"
    };
    let hint = match (needs_scroll, quota_supported) {
        (true, true) => hint_line(&[
            ("↑/↓", "scroll"),
            ("PgUp/Dn", "page"),
            ("g/G", "top/end"),
            ("r", "refresh"),
            ("Esc/q", "close"),
        ]),
        (false, true) => hint_line(&[("r", "refresh"), ("Esc/q/u", "close")]),
        (true, false) => hint_line(&[("↑/↓", "scroll"), ("PgUp/Dn", "page"), ("Esc/q/u", "close")]),
        (false, false) => hint_line(&[("Esc/q/u", "close")]),
    };

    let area = centered(frame, modal_w, modal_h);
    let block = modal(title, ACCENT, hint);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);

    if needs_scroll && inner.height >= 2 {
        let view_h = inner.height.saturating_sub(1) as usize;
        let max_scroll = total.saturating_sub(view_h).min(u16::MAX as usize) as u16;
        let offset = app.usage_scroll.get().min(max_scroll);
        app.usage_scroll.set(offset);
        app.usage_max_scroll.set(max_scroll);
        app.usage_page.set((view_h as u16).max(1));

        let start = offset as usize;
        let end = (start + view_h).min(total);
        let body = Rect {
            height: view_h as u16,
            ..inner
        };
        let footer = Rect {
            y: inner.y + view_h as u16,
            height: 1,
            ..inner
        };
        f.render_widget(Paragraph::new(lines[start..end].to_vec()), body);
        f.render_widget(
            Paragraph::new(Line::styled(
                format!("({}–{} of {} lines)", start + 1, end, total),
                DIM,
            )),
            footer,
        );
    } else {
        app.usage_scroll.set(0);
        app.usage_max_scroll.set(0);
        app.usage_page.set(inner.height.max(1));
        f.render_widget(Paragraph::new(lines), inner);
    }
}

fn render_slash_popup(f: &mut Frame, popup: &SlashPopup, input: Rect) {
    const MAX_ROWS: usize = 10;
    let max_avail_h = input.y.saturating_sub(2);
    if max_avail_h < 3 || input.width < 24 {
        return;
    }
    let rows = popup.matches.len().clamp(1, MAX_ROWS) as u16;
    let h = (rows + 2).min(max_avail_h);
    let visible_rows = h.saturating_sub(2) as usize;
    let w = input.width.clamp(48, 88).min(input.width);
    let area = Rect {
        x: input.x,
        y: input.y.saturating_sub(h),
        width: w,
        height: h,
    };

    let title = if popup.matches.is_empty() {
        format!(" /{} · no matches ", fit(&popup.query, 24))
    } else if popup.query.is_empty() {
        format!(" / commands ({}) ", popup.total_commands)
    } else {
        format!(
            " /{} ({}/{}) ",
            fit(&popup.query, 24),
            popup.matches.len(),
            popup.total_commands
        )
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::from(Span::styled(
            title,
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        )))
        .title_bottom(
            hint_line(&[
                ("Tab", "complete"),
                ("Enter", "run"),
                ("↑/↓", "move"),
                ("Esc", "close"),
            ])
            .right_aligned(),
        )
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);

    let items: Vec<Line<'static>> = if popup.matches.is_empty() {
        vec![Line::styled("  no matching commands", DIM)]
    } else {
        let start = if popup.cursor >= visible_rows {
            popup.cursor + 1 - visible_rows
        } else {
            0
        };
        let room = inner.width.saturating_sub(2) as usize;
        let visible: Vec<_> = popup
            .matches
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_rows)
            .collect();
        let max_name_w = visible
            .iter()
            .map(|(_, m)| 1 + m.command.name.chars().count())
            .max()
            .unwrap_or(1);
        let name_col = max_name_w.min((room / 3).max(10)).min(room);

        visible
            .into_iter()
            .map(|(idx, m)| {
                let selected = idx == popup.cursor;
                let base_style = if selected {
                    Style::new().bg(SELECTED_BG)
                } else {
                    Style::new()
                };
                let match_style = if selected {
                    BOLD.fg(ACCENT).bg(SELECTED_BG)
                } else {
                    BOLD.fg(ACCENT)
                };
                let dim_style = if selected { DIM.bg(SELECTED_BG) } else { DIM };
                let local_style = if selected {
                    Style::new().fg(ACCENT).bg(SELECTED_BG)
                } else {
                    Style::new().fg(ACCENT)
                };

                let mut spans = vec![Span::styled(
                    if selected { "▌ " } else { "  " },
                    if selected {
                        Style::new().fg(ACCENT).bg(SELECTED_BG)
                    } else {
                        base_style
                    },
                )];

                // Leading `/` + highlighted command name.
                let mut used = 0;
                if room > 0 {
                    spans.push(Span::styled("/", base_style));
                    used += 1;
                }
                let name_budget = name_col.saturating_sub(1);
                let chars: Vec<char> = m.command.name.chars().collect();
                let show_len = chars.len().min(name_budget);
                let mut run = String::new();
                let mut run_hl = false;
                for (ci, &ch) in chars.iter().take(show_len).enumerate() {
                    let hl = m.positions.binary_search(&ci).is_ok();
                    if !run.is_empty() && hl != run_hl {
                        spans.push(Span::styled(
                            std::mem::take(&mut run),
                            if run_hl { match_style } else { base_style },
                        ));
                    }
                    run_hl = hl;
                    run.push(ch);
                }
                if !run.is_empty() {
                    spans.push(Span::styled(
                        run,
                        if run_hl { match_style } else { base_style },
                    ));
                }
                used += show_len;

                if used < name_col {
                    let pad = name_col - used;
                    spans.push(Span::styled(" ".repeat(pad), base_style));
                    used += pad;
                }

                // Description, optional input hint, and `local` tag.
                let rem = room.saturating_sub(used);
                if rem >= 4 {
                    spans.push(Span::styled("  ", base_style));
                    used += 2;
                    let mut avail = room.saturating_sub(used);
                    let show_local = m.command.local && avail >= 14;
                    let local_reserve = if show_local { 8 } else { 0 };
                    avail = avail.saturating_sub(local_reserve);

                    let hint_fmt = m.command.input_hint.as_deref().map(|h| {
                        if h.starts_with('[') || h.starts_with('<') {
                            h.to_string()
                        } else {
                            format!("<{h}>")
                        }
                    });

                    if !m.command.description.is_empty() && avail > 0 {
                        let shown = fit(&m.command.description, avail);
                        let w = shown.chars().count();
                        spans.push(Span::styled(shown, dim_style));
                        used += w;
                        avail = avail.saturating_sub(w);
                    }

                    if let Some(hint) = hint_fmt {
                        let sep = if !m.command.description.is_empty() {
                            "  "
                        } else {
                            ""
                        };
                        let needed = sep.len() + 4;
                        if avail >= needed {
                            if !sep.is_empty() {
                                spans.push(Span::styled(sep, base_style));
                                used += sep.len();
                                avail = avail.saturating_sub(sep.len());
                            }
                            let shown = fit(&hint, avail);
                            let w = shown.chars().count();
                            spans.push(Span::styled(shown, dim_style));
                            used += w;
                        }
                    }

                    if show_local {
                        spans.push(Span::styled(" · ", dim_style));
                        spans.push(Span::styled("local", local_style));
                        used += 8;
                    }
                }

                if selected && used < room {
                    spans.push(Span::styled(" ".repeat(room - used), base_style));
                }
                Line::from(spans)
            })
            .collect()
    };

    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(items).block(block), area);
}

fn render_mention_popup(f: &mut Frame, popup: &MentionPopup, input: Rect) {
    const MAX_ROWS: usize = 8;
    let max_avail_h = input.y.saturating_sub(2);
    if max_avail_h < 3 || input.width < 20 {
        return;
    }
    let rows = popup.matches.len().clamp(1, MAX_ROWS) as u16;
    let h = (rows + 2).min(max_avail_h);
    let visible_rows = h.saturating_sub(2) as usize;
    let w = input.width.clamp(36, 76).min(input.width);
    let area = Rect {
        x: input.x,
        y: input.y.saturating_sub(h),
        width: w,
        height: h,
    };

    let title = if popup.matches.is_empty() {
        format!(" @{} · no matches ", fit(&popup.query, 24))
    } else if popup.query.is_empty() {
        format!(" @ files ({}) ", popup.total_files)
    } else {
        format!(
            " @{} ({}/{}) ",
            fit(&popup.query, 24),
            popup.matches.len(),
            popup.total_files
        )
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::from(Span::styled(
            title,
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        )))
        .title_bottom(
            hint_line(&[("Tab/Enter", "insert"), ("↑/↓", "move"), ("Esc", "close")])
                .right_aligned(),
        )
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);

    let items: Vec<Line<'static>> = if popup.matches.is_empty() {
        vec![Line::styled("  no matching files in workspace", DIM)]
    } else {
        let start = if popup.cursor >= visible_rows {
            popup.cursor + 1 - visible_rows
        } else {
            0
        };
        let room = inner.width.saturating_sub(2) as usize;
        popup
            .matches
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_rows)
            .map(|(idx, m)| {
                let selected = idx == popup.cursor;
                let base_style = if selected {
                    Style::new().bg(SELECTED_BG)
                } else {
                    Style::new()
                };
                let match_style = if selected {
                    BOLD.fg(ACCENT).bg(SELECTED_BG)
                } else {
                    BOLD.fg(ACCENT)
                };
                let mut spans = vec![Span::styled(
                    if selected { "▌ " } else { "  " },
                    if selected {
                        Style::new().fg(ACCENT).bg(SELECTED_BG)
                    } else {
                        base_style
                    },
                )];
                let chars: Vec<char> = m.path.chars().collect();
                let show_len = chars.len().min(room);
                let mut run = String::new();
                let mut run_hl = false;
                for (ci, &ch) in chars.iter().take(show_len).enumerate() {
                    let hl = m.positions.binary_search(&ci).is_ok();
                    if !run.is_empty() && hl != run_hl {
                        spans.push(Span::styled(
                            std::mem::take(&mut run),
                            if run_hl { match_style } else { base_style },
                        ));
                    }
                    run_hl = hl;
                    run.push(ch);
                }
                if !run.is_empty() {
                    spans.push(Span::styled(
                        run,
                        if run_hl { match_style } else { base_style },
                    ));
                }
                if selected && show_len < room {
                    spans.push(Span::styled(" ".repeat(room - show_len), base_style));
                }
                Line::from(spans)
            })
            .collect()
    };

    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(items).block(block), area);
}

fn render_confirm(f: &mut Frame, c: Confirm) {
    let text = match c {
        Confirm::CloseSession => "Close this session? Its transcript will be lost.",
        Confirm::Quit => "An agent is mid-turn. Quit and stop it?",
    };
    let area = centered(f.area(), 56, 7);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(text)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(modal(
                "confirm",
                WARN,
                hint_line(&[("y/Enter", "yes"), ("any other key", "no")]),
            )),
        area,
    );
}

const MAX_PERMISSION_WIDTH: u16 = 78;
const MAX_PERMISSION_DETAIL_LINES: usize = 12;

fn permission_kind_label(kind: &str) -> Option<&str> {
    match kind {
        "allow_once" => Some("allow once"),
        "allow_always" => Some("always allow"),
        "reject_once" => Some("reject once"),
        "reject_always" => Some("always reject"),
        "" => None,
        other => Some(other),
    }
}

fn render_permission(f: &mut Frame, s: &Session) {
    let Some(req) = &s.pending else { return };
    let term = f.area();
    let max_w = if term.width > 4 {
        (term.width - 4).min(MAX_PERMISSION_WIDTH)
    } else {
        term.width
    };
    let max_h = term.height.saturating_sub(4);
    let inner_w = (max_w.saturating_sub(6) as usize).max(1);
    let inner_max_h = max_h.saturating_sub(4) as usize;

    let title = req
        .title
        .as_deref()
        .filter(|t| !t.is_empty())
        .unwrap_or(&req.tool_call_id);
    let title_line = if let Some(kind) = &req.kind {
        let badge = format!("[{kind}]");
        let room = inner_w.saturating_sub(badge.chars().count() + 2).max(1);
        Line::from(vec![
            Span::styled(fit(title, room), BOLD),
            Span::raw("  "),
            Span::styled(badge, Style::new().fg(WARN)),
        ])
    } else {
        Line::styled(fit(title, inner_w), BOLD)
    };

    let mut detail_lines: Vec<Line<'static>> = Vec::new();
    if let Some(label) = req
        .session_id
        .as_deref()
        .and_then(|sid| s.subagent_label(sid))
    {
        detail_lines.push(Line::styled(
            fit(&format!("subagent: {label}"), inner_w),
            Style::new().fg(ACCENT),
        ));
    }
    for loc in &req.locations {
        detail_lines.push(Line::styled(fit(loc, inner_w), Style::new().fg(CODE_FG)));
    }
    if let Some(cmd) = &req.command {
        let already_in_locations = req
            .locations
            .iter()
            .any(|l| l == cmd || l.starts_with(&format!("{cmd}:")));
        if !already_in_locations {
            let is_file_tool = matches!(
                req.kind.as_deref(),
                Some("edit" | "read" | "delete" | "move")
            );
            if is_file_tool {
                detail_lines.push(Line::styled(fit(cmd, inner_w), Style::new().fg(CODE_FG)));
            } else {
                let cmd_w = inner_w.saturating_sub(2).max(1);
                let mut first = true;
                for raw in cmd.lines() {
                    for chunk in wrap_code(raw, cmd_w) {
                        let prefix = if first { "$ " } else { "  " };
                        first = false;
                        detail_lines.push(Line::styled(
                            format!("{prefix}{chunk}"),
                            Style::new().fg(ACCENT),
                        ));
                    }
                }
            }
        }
    }
    for diff in &req.diffs {
        let show_path = !diff.path.is_empty()
            && (req.diffs.len() > 1
                || !req
                    .locations
                    .iter()
                    .any(|l| l == &diff.path || l.starts_with(&format!("{}:", diff.path))));
        if show_path {
            detail_lines.push(Line::styled(fit(&diff.path, inner_w), DIM));
        }
        for dl in diff_lines(diff.old_text.as_deref(), &diff.new_text) {
            let (text, style) = match dl {
                DiffLine::Context(l) => (format!("  {l}"), DIM),
                DiffLine::Removed(l) => (format!("- {l}"), Style::new().fg(ERR)),
                DiffLine::Added(l) => (format!("+ {l}"), Style::new().fg(OK)),
            };
            detail_lines.push(Line::styled(fit(&text, inner_w), style));
        }
    }
    if req.diffs.is_empty() {
        if let Some(preview) = &req.preview_text {
            for raw in preview.lines() {
                for chunk in wrap_code(raw, inner_w) {
                    detail_lines.push(Line::styled(chunk, Style::new().fg(CODE_FG)));
                }
            }
        }
    }

    let mut lines = vec![title_line];
    let fixed_rows = 1 + 1 + req.options.len();
    if !detail_lines.is_empty() {
        let avail = inner_max_h.saturating_sub(fixed_rows);
        if avail >= 2 {
            let cap = (avail - 1).min(MAX_PERMISSION_DETAIL_LINES);
            if detail_lines.len() > cap {
                let keep = cap.saturating_sub(1);
                let remaining = detail_lines.len() - keep;
                let noun = if remaining == 1 { "line" } else { "lines" };
                detail_lines.truncate(keep);
                detail_lines.push(Line::styled(format!("… ({remaining} more {noun})"), DIM));
            }
            lines.push(Line::from(""));
            lines.extend(detail_lines);
        }
    }
    lines.push(Line::from(""));

    let allow_idx = req.allow_index();
    let reject_idx = req.reject_index();
    let has_shortcut = allow_idx.is_some() || reject_idx.is_some();
    for (i, o) in req.options.iter().enumerate() {
        let mut spans = vec![Span::styled(
            format!("{} ", i + 1),
            Style::new().fg(ASK).add_modifier(Modifier::BOLD),
        )];
        if Some(i) == allow_idx {
            spans.push(Span::styled(
                "[a] ",
                Style::new().fg(OK).add_modifier(Modifier::BOLD),
            ));
        } else if Some(i) == reject_idx {
            spans.push(Span::styled(
                "[r] ",
                Style::new().fg(ERR).add_modifier(Modifier::BOLD),
            ));
        } else if has_shortcut {
            spans.push(Span::raw("    "));
        }
        spans.push(Span::raw(o.name.clone()));
        if let Some(label) = permission_kind_label(&o.kind) {
            let name_norm = o.name.trim();
            let raw_spaced = o.kind.replace('_', " ");
            if !name_norm.eq_ignore_ascii_case(label)
                && !name_norm.eq_ignore_ascii_case(&raw_spaced)
            {
                spans.push(Span::styled(format!("  {label}"), DIM));
            }
        }
        lines.push(Line::from(spans));
    }

    let hint = hint_line(&[
        ("a", "allow"),
        ("r", "reject"),
        ("1-9", "choose"),
        ("Esc", "cancel"),
    ]);
    let min_w = (hint.width() as u16 + 4).max(56).min(max_w);
    let content_w = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = (content_w + 6).clamp(min_w, max_w);
    let height = (lines.len() as u16 + 4).min(max_h);
    let area = centered(term, width, height);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).block(modal("permission requested", ASK, hint)),
        area,
    );
}

#[allow(clippy::too_many_arguments)]
fn push_question_option_lines(
    lines: &mut Vec<Line<'static>>,
    gutter: &Span<'static>,
    mark: &'static str,
    mark_style: Style,
    num: &str,
    label: &str,
    description: Option<&str>,
    focused: bool,
    body_w: usize,
) {
    let row_bg = if focused {
        Style::new().bg(SELECTED_BG)
    } else {
        Style::new()
    };
    let label_style = if focused { BOLD.patch(row_bg) } else { row_bg };
    let desc_style = DIM.patch(row_bg);
    let prefix_w = str_width(mark) + str_width(num);
    let opt_w = body_w.saturating_sub(prefix_w).max(1);
    let indent = " ".repeat(prefix_w);

    // Compact one-line form when label + " — " + description all fit on one line.
    if let Some(desc) = description {
        let single_line = !label.contains('\n')
            && !desc.contains('\n')
            && str_width(label) + 3 + str_width(desc) <= opt_w;
        if single_line {
            lines.push(Line::from(vec![
                gutter.clone(),
                Span::styled(mark, mark_style.patch(row_bg)),
                Span::styled(num.to_string(), DIM.patch(row_bg)),
                Span::styled(label.to_string(), label_style),
                Span::styled(format!(" — {desc}"), desc_style),
            ]));
            return;
        }
    }

    let mut label_lines = wrap(label, opt_w);
    if label_lines.is_empty() {
        label_lines.push(String::new());
    }
    for (i, part) in label_lines.into_iter().enumerate() {
        if i == 0 {
            lines.push(Line::from(vec![
                gutter.clone(),
                Span::styled(mark, mark_style.patch(row_bg)),
                Span::styled(num.to_string(), DIM.patch(row_bg)),
                Span::styled(part, label_style),
            ]));
        } else {
            lines.push(Line::from(vec![
                gutter.clone(),
                Span::styled(indent.clone(), row_bg),
                Span::styled(part, label_style),
            ]));
        }
    }

    if let Some(desc) = description {
        for part in wrap(desc, opt_w) {
            lines.push(Line::from(vec![
                gutter.clone(),
                Span::styled(indent.clone(), row_bg),
                Span::styled(part, desc_style),
            ]));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_inline_other_option(
    lines: &mut Vec<Line<'static>>,
    gutter: &Span<'static>,
    mark: &'static str,
    mark_style: Style,
    num: &str,
    label: &str,
    text: &str,
    picked: bool,
    focused: bool,
    body_w: usize,
) -> Option<(usize, u16)> {
    let placeholder = if focused || !text.is_empty() {
        None
    } else {
        Some("type custom answer…")
    };
    push_question_option_lines(
        lines,
        gutter,
        mark,
        mark_style,
        num,
        label,
        placeholder,
        focused,
        body_w,
    );
    if !focused && text.is_empty() {
        return None;
    }
    let prefix_w = str_width(mark) + str_width(num);
    let indent = " ".repeat(prefix_w);
    let text_w = body_w.saturating_sub(prefix_w + 2).max(1);
    let prompt_style = if focused {
        Style::new().fg(ACCENT)
    } else {
        DIM
    };
    let text_style = if focused || picked { Style::new() } else { DIM };
    let wrapped = wrap_input(text, text_w);
    let mut last_w = 0;
    for (i, part) in wrapped.into_iter().enumerate() {
        last_w = str_width(&part);
        let lead = if i == 0 {
            Span::styled("› ", prompt_style)
        } else {
            Span::raw("  ")
        };
        lines.push(Line::from(vec![
            gutter.clone(),
            Span::raw(indent.clone()),
            lead,
            Span::styled(part, text_style),
        ]));
    }
    if focused {
        let base_col = (4 + prefix_w) as u16;
        if last_w >= text_w {
            lines.push(Line::from(vec![
                gutter.clone(),
                Span::raw(indent),
                Span::raw("  "),
            ]));
            Some((lines.len() - 1, base_col))
        } else {
            Some((lines.len() - 1, base_col + last_w as u16))
        }
    } else {
        None
    }
}

fn render_question(f: &mut Frame, app: &App, s: &Session, req: &ElicitationRequest) {
    let fallback;
    let draft = match &app.question_draft {
        Some(d) if d.matches_request(s.id, req) => d,
        _ => {
            fallback = QuestionDraft::from_request(s.id, req);
            &fallback
        }
    };

    let term = f.area();
    let max_w = if term.width > 4 {
        (term.width - 4).min(80)
    } else {
        term.width
    };
    let inner_w = (max_w.saturating_sub(6) as usize).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut focus_start: usize = 0;
    let mut focus_end: usize = 0;
    let mut text_cursor: Option<(usize, u16)> = None;

    if let Some(label) = req
        .session_id
        .as_deref()
        .and_then(|sid| s.subagent_label(sid))
    {
        lines.push(Line::styled(
            fit(&format!("subagent: {label}"), inner_w),
            Style::new().fg(ACCENT),
        ));
    }

    if !req.message.is_empty() {
        for l in wrap(&req.message, inner_w) {
            lines.push(Line::styled(l, BOLD));
        }
    }

    for (fi, item) in draft.items.iter().enumerate() {
        let field = &req.fields[item.field_idx];
        let custom_label = item
            .custom_idx
            .and_then(|ci| req.fields[ci].title.as_deref())
            .unwrap_or("Other");
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        let field_start = lines.len();
        let active = fi == draft.field_idx;
        let gutter = if active {
            Span::styled("▎ ", Style::new().fg(ACCENT))
        } else {
            Span::raw("  ")
        };
        let body_w = inner_w.saturating_sub(2).max(1);

        if let Some(title) = &field.title {
            let title_style = if active { BOLD.fg(ACCENT) } else { BOLD };
            let mut wrapped = wrap(title, body_w);
            if wrapped.is_empty() {
                wrapped.push(String::new());
            }
            let last_idx = wrapped.len() - 1;
            for (i, part) in wrapped.into_iter().enumerate() {
                let is_last = i == last_idx;
                let needs_new_line_for_star =
                    is_last && field.required && str_width(&part) + 2 > body_w;
                let mut spans = vec![gutter.clone(), Span::styled(part, title_style)];
                if is_last && field.required && !needs_new_line_for_star {
                    spans.push(Span::styled(" *", Style::new().fg(ERR)));
                }
                lines.push(Line::from(spans));
                if needs_new_line_for_star {
                    lines.push(Line::from(vec![
                        gutter.clone(),
                        Span::styled("*", Style::new().fg(ERR)),
                    ]));
                }
            }
        }
        if let Some(desc) = &field.description {
            for l in wrap(desc, body_w) {
                lines.push(Line::from(vec![gutter.clone(), Span::styled(l, DIM)]));
            }
        }
        if active {
            focus_start = field_start;
            focus_end = lines.len().saturating_sub(1);
        }

        match (&field.kind, draft.values.get(fi)) {
            (
                FieldKind::SingleSelect { options, .. },
                Some(FieldDraft::Single {
                    selected,
                    other_selected,
                    other_text,
                }),
            ) => {
                for (oi, opt) in options.iter().enumerate() {
                    let focused = active && oi == draft.option_idx;
                    let start = lines.len();
                    let picked = !*other_selected && *selected == Some(oi);
                    let mark = if picked { "◉ " } else { "○ " };
                    let mark_style = if picked {
                        Style::new().fg(OK).add_modifier(Modifier::BOLD)
                    } else if focused {
                        Style::new().fg(ACCENT)
                    } else {
                        DIM
                    };
                    let num = format!("{}. ", oi + 1);
                    push_question_option_lines(
                        &mut lines,
                        &gutter,
                        mark,
                        mark_style,
                        &num,
                        &opt.label,
                        opt.description.as_deref(),
                        focused,
                        body_w,
                    );
                    if focused {
                        focus_start = start;
                        focus_end = lines.len().saturating_sub(1);
                    }
                }
                if item.custom_idx.is_some() {
                    let oi = options.len();
                    let focused = active && oi == draft.option_idx;
                    let start = lines.len();
                    let picked = *other_selected;
                    let mark = if picked { "◉ " } else { "○ " };
                    let mark_style = if picked {
                        Style::new().fg(OK).add_modifier(Modifier::BOLD)
                    } else if focused {
                        Style::new().fg(ACCENT)
                    } else {
                        DIM
                    };
                    let num = format!("{}. ", oi + 1);
                    if let Some(cursor) = push_inline_other_option(
                        &mut lines,
                        &gutter,
                        mark,
                        mark_style,
                        &num,
                        custom_label,
                        other_text,
                        picked,
                        focused,
                        body_w,
                    ) {
                        text_cursor = Some(cursor);
                    }
                    if focused {
                        focus_start = start;
                        focus_end = lines.len().saturating_sub(1);
                    }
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
                for (oi, opt) in options.iter().enumerate() {
                    let focused = active && oi == draft.option_idx;
                    let start = lines.len();
                    let checked = checks.get(oi).copied().unwrap_or(false);
                    let mark = if checked { "[x] " } else { "[ ] " };
                    let mark_style = if checked {
                        Style::new().fg(OK).add_modifier(Modifier::BOLD)
                    } else if focused {
                        Style::new().fg(ACCENT)
                    } else {
                        DIM
                    };
                    let num = format!("{}. ", oi + 1);
                    push_question_option_lines(
                        &mut lines,
                        &gutter,
                        mark,
                        mark_style,
                        &num,
                        &opt.label,
                        opt.description.as_deref(),
                        focused,
                        body_w,
                    );
                    if focused {
                        focus_start = start;
                        focus_end = lines.len().saturating_sub(1);
                    }
                }
                if item.custom_idx.is_some() {
                    let oi = options.len();
                    let focused = active && oi == draft.option_idx;
                    let start = lines.len();
                    let checked = *other_checked;
                    let mark = if checked { "[x] " } else { "[ ] " };
                    let mark_style = if checked {
                        Style::new().fg(OK).add_modifier(Modifier::BOLD)
                    } else if focused {
                        Style::new().fg(ACCENT)
                    } else {
                        DIM
                    };
                    let num = format!("{}. ", oi + 1);
                    if let Some(cursor) = push_inline_other_option(
                        &mut lines,
                        &gutter,
                        mark,
                        mark_style,
                        &num,
                        custom_label,
                        other_text,
                        checked,
                        focused,
                        body_w,
                    ) {
                        text_cursor = Some(cursor);
                    }
                    if focused {
                        focus_start = start;
                        focus_end = lines.len().saturating_sub(1);
                    }
                }
            }
            (FieldKind::Bool { .. }, Some(FieldDraft::Bool(val))) => {
                let start = lines.len();
                let row_bg = if active {
                    Style::new().bg(SELECTED_BG)
                } else {
                    Style::new()
                };
                let (mark, label, color) = if *val {
                    ("[x] ", "yes", OK)
                } else {
                    ("[ ] ", "no", Color::DarkGray)
                };
                lines.push(Line::from(vec![
                    gutter.clone(),
                    Span::styled(
                        mark,
                        Style::new()
                            .fg(color)
                            .add_modifier(Modifier::BOLD)
                            .patch(row_bg),
                    ),
                    Span::styled(label, if active { BOLD.patch(row_bg) } else { row_bg }),
                ]));
                if active {
                    focus_start = start;
                    focus_end = lines.len().saturating_sub(1);
                }
            }
            (FieldKind::Text { .. } | FieldKind::Number { .. }, Some(FieldDraft::Text(buf))) => {
                let start = lines.len();
                let text_w = body_w.saturating_sub(2).max(1);
                let prompt_style = if active { Style::new().fg(ACCENT) } else { DIM };
                if buf.is_empty() && !active {
                    let ph = match field.kind {
                        FieldKind::Number { integer: true, .. } => "integer (optional)",
                        FieldKind::Number { integer: false, .. } => "number (optional)",
                        _ if field.required => "type answer…",
                        _ => "type custom answer (optional)…",
                    };
                    for (i, part) in wrap(ph, text_w).into_iter().enumerate() {
                        let lead = if i == 0 {
                            Span::styled("› ", prompt_style)
                        } else {
                            Span::raw("  ")
                        };
                        lines.push(Line::from(vec![
                            gutter.clone(),
                            lead,
                            Span::styled(part, DIM),
                        ]));
                    }
                } else {
                    let wrapped = wrap_input(buf, text_w);
                    let mut last_w = 0;
                    for (i, part) in wrapped.into_iter().enumerate() {
                        last_w = str_width(&part);
                        let lead = if i == 0 {
                            Span::styled("› ", prompt_style)
                        } else {
                            Span::raw("  ")
                        };
                        lines.push(Line::from(vec![gutter.clone(), lead, Span::raw(part)]));
                    }
                    if active {
                        if last_w >= text_w {
                            lines.push(Line::from(vec![gutter.clone(), Span::raw("  ")]));
                            text_cursor = Some((lines.len() - 1, 4));
                        } else {
                            text_cursor = Some((lines.len() - 1, 4 + last_w as u16));
                        }
                    }
                }
                if active {
                    focus_start = start;
                    focus_end = lines.len().saturating_sub(1);
                }
            }
            _ => {}
        }
    }

    if let Some(err) = &draft.error {
        lines.push(Line::from(""));
        for l in wrap(err, inner_w.saturating_sub(2).max(1)) {
            lines.push(Line::styled(format!("  {l}"), Style::new().fg(ERR)));
        }
    }

    let hint = match (draft.focused_on_other(req), draft.items.len() > 1) {
        (true, true) => hint_line(&[
            ("↑/↓", "options"),
            ("Tab", "field"),
            ("Enter", "submit"),
            ("Esc", "cancel"),
        ]),
        (true, false) => hint_line(&[("↑/↓", "options"), ("Enter", "submit"), ("Esc", "cancel")]),
        (false, true) => hint_line(&[
            ("↑/↓", "move"),
            ("Space", "toggle"),
            ("Tab", "field"),
            ("Enter", "submit"),
            ("Esc", "cancel"),
        ]),
        (false, false) => hint_line(&[
            ("↑/↓", "move"),
            ("Space", "toggle"),
            ("Enter", "submit"),
            ("Esc", "cancel"),
        ]),
    };
    let min_w = (hint.width() as u16 + 4).max(56).min(max_w);
    let mut content_w = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    if let Some((_, col)) = text_cursor {
        content_w = content_w.max(col.saturating_add(1));
    }
    let w = (content_w + 6).clamp(min_w, max_w);
    let max_h = term.height.saturating_sub(4).max(7);
    let h = (lines.len() as u16 + 4).min(max_h);
    let area = centered(term, w, h);
    let block = modal("question", ASK, hint);
    let inner = block.inner(area);

    let scroll_y = if focus_end >= inner.height as usize {
        let need = focus_end + 1 - inner.height as usize;
        let clamped = if text_cursor.is_some() {
            need
        } else {
            need.min(focus_start)
        };
        clamped as u16
    } else {
        0
    };

    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).scroll((scroll_y, 0)).block(block),
        area,
    );

    if let Some((line_idx, col)) = text_cursor {
        let rel_y = line_idx.saturating_sub(scroll_y as usize) as u16;
        if rel_y < inner.height {
            let cx = inner.x.saturating_add(col);
            if cx < inner.right() {
                let pos = (cx, inner.y.saturating_add(rel_y));
                f.set_cursor_position(pos);
                app.cursor_pos.set(Some(pos));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::find;
    use crate::session::Session;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::path::PathBuf;
    use std::sync::mpsc;

    fn dump(term: &Terminal<TestBackend>) -> String {
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_empty_and_populated_states() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();

        term.draw(|f| render(f, &app)).unwrap();
        assert!(dump(&term).contains("new isolated session"));

        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.entries.push(Entry::User("fix the bug".into()));
        s.entries.push(Entry::Agent("on it".into()));
        app.sessions.push(s);
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("▎ fix the bug"), "{screen}");
        assert!(screen.contains("on it"));
        assert!(screen.contains("Claude Code"));

        app.sessions[0].status = Status::Running;
        app.sessions[0].turn_started = Some(std::time::Instant::now());
        term.draw(|f| render(f, &app)).unwrap();
        assert!(dump(&term).contains("working… 0s"));

        app.mode = Mode::Switcher;
        term.draw(|f| render(f, &app)).unwrap();
        assert!(dump(&term).contains("sessions"));
        app.mode = Mode::Normal;

        app.confirm = Some(Confirm::Quit);
        term.draw(|f| render(f, &app)).unwrap();
        assert!(dump(&term).contains("Quit and stop it?"));
    }

    #[test]
    fn renders_help_overlay_and_persistent_notice() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();

        app.set_message("copied selection");
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("copied selection"), "{screen}");

        app.mode = Mode::Help;
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains(" HELP "), "{screen}");
        assert!(screen.contains("prompt (vim)"), "{screen}");
        assert!(
            screen.contains("commands (Space in normal · C-a anywhere)"),
            "{screen}"
        );
        assert!(screen.contains("session & scroll"), "{screen}");
        assert!(screen.contains("Esc/q/? close"), "{screen}");
    }

    #[test]
    fn prompt_shows_a_block_cursor_in_normal_mode() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        app.sessions.push(s);
        app.input.set_text("ab\ncd");
        app.input.normal('0');
        app.input.normal('l');
        let mut term = Terminal::new(TestBackend::new(60, 14)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let buf = term.backend().buffer();
        let reversed: Vec<&str> = buf
            .content()
            .iter()
            .filter(|c| c.modifier.contains(Modifier::REVERSED))
            .map(|c| c.symbol())
            .collect();
        assert_eq!(reversed, vec!["d"], "{}", dump(&term));
    }

    #[test]
    fn picker_renders_install_and_login_status_badges() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        app.mode = Mode::Picker;
        app.picker = vec![
            find("claude").unwrap(),
            find("codex").unwrap(),
            find("antigravity").unwrap(),
        ];
        app.picker_status = vec![
            AgentStatus::Ready,
            AgentStatus::NeedsLogin,
            AgentStatus::NeedsInstall,
        ];
        let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("● installed"), "{screen}");
        assert!(screen.contains("○ needs login"), "{screen}");
        assert!(screen.contains("↓ will install"), "{screen}");

        app.picker_status = vec![
            AgentStatus::Missing,
            AgentStatus::Ready,
            AgentStatus::NeedsLogin,
        ];
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("✗ not installed"), "{screen}");
    }

    #[test]
    fn wrap_breaks_words_and_long_tokens() {
        assert_eq!(wrap("aaa bbb ccc", 7), vec!["aaa bbb", "ccc"]);
        assert_eq!(wrap("abcdefgh", 3), vec!["abc", "def", "gh"]);
        assert_eq!(wrap("a\n\nb", 5), vec!["a", "", "b"]);
        assert_eq!(wrap_code("  x = 1", 4), vec!["  x ", "= 1"]);
        assert_eq!(fit("abcdef", 4), "abc…");
    }

    #[test]
    fn render_permission_shows_command_human_labels_and_hints() {
        use crate::agent::acp::{PermissionOption, PermissionRequest};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::AwaitingPermission;
        s.pending = Some(PermissionRequest {
            tool_call_id: "c1".into(),
            title: Some("Run cargo test".into()),
            kind: Some("execute".into()),
            command: Some("cargo test --all".into()),
            options: vec![
                PermissionOption {
                    id: "a1".into(),
                    name: "Allow once".into(),
                    kind: "allow_once".into(),
                },
                PermissionOption {
                    id: "a2".into(),
                    name: "Allow".into(),
                    kind: "allow_always".into(),
                },
                PermissionOption {
                    id: "r1".into(),
                    name: "Reject".into(),
                    kind: "reject_once".into(),
                },
            ],
            ..Default::default()
        });
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);

        assert!(screen.contains("Run cargo test"), "{screen}");
        assert!(screen.contains("[execute]"), "{screen}");
        assert!(screen.contains("$ cargo test --all"), "{screen}");
        assert!(screen.contains("1 [a] Allow once"), "{screen}");
        assert!(screen.contains("2     Allow  always allow"), "{screen}");
        assert!(screen.contains("3 [r] Reject  reject once"), "{screen}");
        // No raw ACP kind strings and no duplicate `Allow once  allow once`.
        assert!(!screen.contains("allow_once"), "{screen}");
        assert!(!screen.contains("allow_always"), "{screen}");
        assert!(!screen.contains("reject_once"), "{screen}");
        assert!(!screen.contains("Allow once  allow once"), "{screen}");
        assert!(
            screen.contains("a allow · r reject · 1-9 choose · Esc cancel"),
            "{screen}"
        );
    }

    #[test]
    fn render_permission_shows_diff_lines_and_truncates_long_diffs() {
        use crate::agent::acp::{PermissionDiff, PermissionOption, PermissionRequest};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::AwaitingPermission;
        let many_new = (1..=20)
            .map(|i| format!("let line_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        s.pending = Some(PermissionRequest {
            tool_call_id: "c2".into(),
            title: Some("Edit src/client.rs".into()),
            kind: Some("edit".into()),
            locations: vec!["src/client.rs:10".into()],
            diffs: vec![PermissionDiff {
                path: "src/client.rs".into(),
                old_text: Some("let old_val = 0;\n".into()),
                new_text: many_new,
            }],
            options: vec![
                PermissionOption {
                    id: "ok".into(),
                    name: "Allow once".into(),
                    kind: "allow_once".into(),
                },
                PermissionOption {
                    id: "no".into(),
                    name: "Reject once".into(),
                    kind: "reject_once".into(),
                },
            ],
            ..Default::default()
        });
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(90, 22)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);

        assert!(screen.contains("[edit]"), "{screen}");
        assert!(screen.contains("src/client.rs:10"), "{screen}");
        assert!(screen.contains("- let old_val = 0;"), "{screen}");
        assert!(screen.contains("+ let line_1 = 1;"), "{screen}");
        assert!(screen.contains("more lines)"), "{screen}");
        // Options remain visible even when diff is truncated.
        assert!(screen.contains("1 [a] Allow once"), "{screen}");
        assert!(screen.contains("2 [r] Reject once"), "{screen}");

        // Verify diff colors: removed line is Red, added line is Green.
        let buf = term.backend().buffer();
        let has_red_minus = buf
            .content()
            .iter()
            .any(|c| c.symbol() == "-" && c.fg == ERR);
        let has_green_plus = buf
            .content()
            .iter()
            .any(|c| c.symbol() == "+" && c.fg == OK);
        assert!(has_red_minus, "expected red '-' in diff:\n{screen}");
        assert!(has_green_plus, "expected green '+' in diff:\n{screen}");
    }

    #[test]
    fn tool_call_detail_renders_expanded_and_collapsed() {
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.entries.push(Entry::Tool {
            id: "t0".into(),
            title: "Read Cargo.toml".into(),
            kind: "read".into(),
            status: "completed".into(),
            detail: vec![],
        });
        s.entries.push(Entry::Tool {
            id: "t1".into(),
            title: "Edit src/main.rs".into(),
            kind: "edit".into(),
            status: "completed".into(),
            detail: vec![ToolContent::Diff {
                path: "src/main.rs".into(),
                old_text: Some("fn main() {\n    old();\n}".into()),
                new_text: "fn main() {\n    new();\n}".into(),
            }],
        });
        s.entries.push(Entry::Tool {
            id: "t2".into(),
            title: "Run tests".into(),
            kind: "execute".into(),
            status: "completed".into(),
            detail: vec![ToolContent::Text("test ok\npassed".into())],
        });

        let to_text = |lines: &[Line<'static>]| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
                .collect()
        };

        let expanded = transcript_lines(&s, 80, true);
        let exp_text = to_text(&expanded);
        assert!(exp_text[0].contains("▾ ✓ 3 tools (1 read, 1 edit, 1 execute)"));
        assert!(exp_text.iter().any(|l| l.contains("Read Cargo.toml")));
        assert!(exp_text.iter().any(|l| l.contains("Edit src/main.rs")));
        assert!(exp_text.iter().any(|l| l == "    ┄ src/main.rs"));
        assert!(exp_text.iter().any(|l| l == "      fn main() {"));
        assert!(exp_text.iter().any(|l| l == "    -     old();"));
        assert!(exp_text.iter().any(|l| l == "    +     new();"));
        assert!(exp_text.iter().any(|l| l == "      }"));
        assert!(exp_text.iter().any(|l| l.contains("Run tests")));
        assert!(exp_text.iter().any(|l| l == "    │ test ok"));
        assert!(exp_text.iter().any(|l| l == "    │ passed"));

        // Verify red/green styles on diff lines.
        let removed = expanded
            .iter()
            .find(|l| l.spans.iter().any(|sp| sp.content.contains("-     old();")))
            .unwrap();
        assert_eq!(removed.style.fg, Some(ERR));
        let added = expanded
            .iter()
            .find(|l| l.spans.iter().any(|sp| sp.content.contains("+     new();")))
            .unwrap();
        assert_eq!(added.style.fg, Some(OK));

        let collapsed = transcript_lines(&s, 80, false);
        let col_text = to_text(&collapsed);
        assert!(col_text
            .iter()
            .any(|l| l.contains("▸ ✓ 3 tools (1 read, 1 edit, 1 execute)")));
        assert!(!col_text.iter().any(|l| l.contains("┄ src/main.rs")));
        assert!(!col_text.iter().any(|l| l.contains("    - ")));
        assert!(!col_text.iter().any(|l| l.contains("    │ ")));
    }

    #[test]
    fn trace_blocks_collapse_thoughts_tools_and_live_tail_smartly() {
        let to_text = |lines: &[Line<'static>]| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
                .collect()
        };

        // 1. Completed mixed trace (thoughts + tools + one failure) folds to 1 line.
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.entries.push(Entry::User("fix tests".into()));
        s.entries.push(Entry::Thought(
            "First line of reasoning\nSecond line".into(),
        ));
        s.entries.push(Entry::Tool {
            id: "t1".into(),
            title: "Read src/lib.rs".into(),
            kind: "read".into(),
            status: "completed".into(),
            detail: vec![ToolContent::Text("fn foo() {}".into())],
        });
        s.entries.push(Entry::Tool {
            id: "t2".into(),
            title: "Run cargo test".into(),
            kind: "execute".into(),
            status: "failed".into(),
            detail: vec![ToolContent::Text("FAILED".into())],
        });
        s.entries.push(Entry::Agent("Found the issue.".into()));

        let compact = to_text(&transcript_lines(&s, 90, false));
        assert!(
            compact
                .iter()
                .any(|l| l.contains("▸ ✗ thought · 2 tools (1 read, 1 execute) · 1 failed")),
            "{compact:?}"
        );
        assert!(!compact
            .iter()
            .any(|l| l.contains("First line of reasoning")));
        assert!(!compact.iter().any(|l| l.contains("FAILED")));
        assert!(compact.iter().any(|l| l.contains("Found the issue.")));

        let full = to_text(&transcript_lines(&s, 90, true));
        assert!(
            full.iter()
                .any(|l| l.contains("▾ ✗ thought · 2 tools (1 read, 1 execute) · 1 failed")),
            "{full:?}"
        );
        assert!(full.iter().any(|l| l.contains("┊ First line of reasoning")));
        assert!(full.iter().any(|l| l.contains("│ FAILED")));

        // 2. Thoughts-only block collapses to line count.
        let (mut s2, _) = Session::detached(1, find("claude").unwrap());
        s2.status = Status::Idle;
        s2.entries
            .push(Entry::Thought("Line A\nLine B\nLine C".into()));
        s2.entries.push(Entry::Agent("Answer.".into()));
        let compact2 = to_text(&transcript_lines(&s2, 80, false));
        assert!(
            compact2.iter().any(|l| l.contains("▸ ┊ thought (3 lines)")),
            "{compact2:?}"
        );
        assert!(!compact2.iter().any(|l| l.contains("Line A")));

        // 3. Single tool with no detail renders without a misleading toggle arrow;
        //    single tool with detail toggles directly on its row.
        let (mut s3, _) = Session::detached(2, find("claude").unwrap());
        s3.status = Status::Idle;
        s3.entries.push(Entry::Tool {
            id: "a".into(),
            title: "Read Cargo.toml".into(),
            kind: "read".into(),
            status: "completed".into(),
            detail: vec![],
        });
        s3.entries.push(Entry::Agent("mid".into()));
        s3.entries.push(Entry::Tool {
            id: "b".into(),
            title: "Edit src/lib.rs".into(),
            kind: "edit".into(),
            status: "completed".into(),
            detail: vec![ToolContent::Text("diff here".into())],
        });
        let compact3 = to_text(&transcript_lines(&s3, 80, false));
        assert!(
            compact3
                .iter()
                .any(|l| l.contains("✓ Read Cargo.toml") && !l.contains('▸')),
            "{compact3:?}"
        );
        assert!(
            compact3.iter().any(|l| l.contains("▸ ✓ Edit src/lib.rs")),
            "{compact3:?}"
        );
        assert!(!compact3.iter().any(|l| l.contains("diff here")));

        let full3 = to_text(&transcript_lines(&s3, 80, true));
        assert!(
            full3.iter().any(|l| l.contains("▾ ✓ Edit src/lib.rs")),
            "{full3:?}"
        );
        assert!(full3.iter().any(|l| l.contains("│ diff here")));

        // 4. Live tail while running shows a 1-line pulse for streaming thoughts and active tools.
        let (mut s4, _) = Session::detached(3, find("claude").unwrap());
        s4.status = Status::Running;
        s4.entries.push(Entry::Thought(
            "Earlier reasoning\nChecking parser.rs now".into(),
        ));
        let live_thought = to_text(&transcript_lines(&s4, 80, false));
        assert!(
            live_thought
                .iter()
                .any(|l| l.contains("▸ ┊ thinking · Checking parser.rs now")),
            "{live_thought:?}"
        );
        assert!(!live_thought.iter().any(|l| l.contains("Earlier reasoning")));

        s4.entries.push(Entry::Tool {
            id: "run1".into(),
            title: "Run cargo test".into(),
            kind: "execute".into(),
            status: "in_progress".into(),
            detail: vec![],
        });
        let live_tool = to_text(&transcript_lines(&s4, 80, false));
        assert!(
            live_tool
                .iter()
                .any(|l| l.contains("▸ ┊ thought (2 lines)")),
            "{live_tool:?}"
        );
        assert!(
            live_tool.iter().any(|l| l.contains("Run cargo test")),
            "{live_tool:?}"
        );
    }

    #[test]
    fn render_shows_full_trace_indicator_and_per_block_toggle() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.entries.push(Entry::User("hi".into()));
        s.entries.push(Entry::Thought("hidden reasoning".into()));
        s.entries.push(Entry::Agent("first reply".into()));
        s.entries.push(Entry::Thought("second reasoning".into()));
        s.entries.push(Entry::Agent("second reply".into()));
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();

        // Compact by default: both thoughts collapsed, status stays quiet.
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(!screen.contains("full trace"), "{screen}");
        assert!(!screen.contains("^O details"), "{screen}");
        assert!(!screen.contains("hidden reasoning"), "{screen}");
        assert!(!screen.contains("second reasoning"), "{screen}");
        assert_eq!(app.trace_toggles.borrow().len(), 2);

        // Expanding only the first block leaves the second collapsed.
        let first_block = app.trace_toggles.borrow()[0].1;
        app.trace_overrides.insert((0, first_block));
        term.draw(|f| render(f, &app)).unwrap();
        let partial = dump(&term);
        assert!(partial.contains("hidden reasoning"), "{partial}");
        assert!(!partial.contains("second reasoning"), "{partial}");

        // Global toggle expands everything and shows header badge + ^O compact.
        app.toggle_trace();
        term.draw(|f| render(f, &app)).unwrap();
        let expanded = dump(&term);
        assert!(expanded.contains("· full trace"), "{expanded}");
        assert!(expanded.contains("hidden reasoning"), "{expanded}");
        assert!(expanded.contains("second reasoning"), "{expanded}");
    }

    #[test]
    fn tool_call_detail_caps_large_diffs_and_text() {
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        let many_added: String = (1..=25)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let many_text: String = (1..=15)
            .map(|i| format!("out {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        s.entries.push(Entry::Tool {
            id: "t1".into(),
            title: "Create big.rs".into(),
            kind: "edit".into(),
            status: "completed".into(),
            detail: vec![ToolContent::Diff {
                path: "big.rs".into(),
                old_text: None,
                new_text: many_added,
            }],
        });
        s.entries.push(Entry::Tool {
            id: "t2".into(),
            title: "Verbose output".into(),
            kind: "execute".into(),
            status: "completed".into(),
            detail: vec![ToolContent::Text(many_text)],
        });

        let lines: Vec<String> = transcript_lines(&s, 80, true)
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        assert!(lines.iter().any(|l| l == "    … (+9 more lines)"));
        assert!(lines.iter().any(|l| l == "    … (+5 more lines)"));
        assert!(!lines.iter().any(|l| l.contains("line 25")));
        assert!(!lines.iter().any(|l| l.contains("out 15")));
    }

    #[test]
    fn large_file_diff_shows_changed_hunk_instead_of_file_top() {
        let mut old: Vec<String> = (1..=40).map(|i| format!("keep {i}")).collect();
        let mut new = old.clone();
        old[25] = "before".into();
        new[25] = "after".into();
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.entries.push(Entry::Tool {
            id: "t1".into(),
            title: "Edit large.rs".into(),
            kind: "edit".into(),
            status: "completed".into(),
            detail: vec![ToolContent::Diff {
                path: "large.rs".into(),
                old_text: Some(old.join("\n")),
                new_text: new.join("\n"),
            }],
        });
        let lines: Vec<String> = transcript_lines(&s, 80, true)
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        assert!(lines.iter().any(|l| l == "    - before"));
        assert!(lines.iter().any(|l| l == "    + after"));
        assert!(!lines.iter().any(|l| l == "      keep 1"));
    }

    fn fake_worktree(branch: &str) -> crate::worktree::Worktree {
        serde_json::from_value(serde_json::json!({
            "path": "/tmp/wt",
            "branch": branch,
            "repo": "/tmp/repo",
            "base": "deadbeef"
        }))
        .unwrap()
    }

    #[test]
    fn header_and_switcher_render_labels_worktree_state_and_attention() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );

        let (mut s0, _) = Session::detached(0, find("claude").unwrap());
        s0.status = Status::Idle;
        s0.label = Some("fix-retry".into());
        s0.worktree = Some(fake_worktree("mijote/claude-1"));
        s0.worktree_state = Some(crate::worktree::State {
            dirty: true,
            commits: 2,
        });

        let (mut s1, _) = Session::detached(1, find("claude").unwrap());
        s1.status = Status::AwaitingPermission;
        s1.worktree = Some(fake_worktree("mijote/claude-2"));
        s1.worktree_state = Some(crate::worktree::State {
            dirty: true,
            commits: 0,
        });

        let (mut s2, _) = Session::detached(2, find("codex").unwrap());
        s2.status = Status::Idle;
        s2.attention = true;
        s2.worktree = Some(fake_worktree("mijote/codex-1"));
        s2.worktree_state = Some(crate::worktree::State {
            dirty: false,
            commits: 3,
        });

        app.sessions.push(s0);
        app.sessions.push(s1);
        app.sessions.push(s2);
        app.selected = 0;

        let mut term = Terminal::new(TestBackend::new(120, 20)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("fix-retry · Claude Code"), "{screen}");
        assert!(screen.contains("⎇ mijote/claude-1 * +2"), "{screen}");
        assert!(screen.contains("◆ 1 waiting"), "{screen}");
        assert!(screen.contains("★ 1 done"), "{screen}");
        assert!(screen.contains("[1/3 sessions]"), "{screen}");

        // Switcher shows all labels/branches, worktree badges, attention states, and rename hint.
        app.mode = Mode::Switcher;
        term.draw(|f| render(f, &app)).unwrap();
        let switcher = dump(&term);
        assert!(switcher.contains("fix-retry · Claude Code"), "{switcher}");
        assert!(switcher.contains("⎇ mijote/claude-1 * +2"), "{switcher}");
        assert!(switcher.contains("⎇ mijote/claude-2 *"), "{switcher}");
        assert!(switcher.contains("◆ needs permission"), "{switcher}");
        assert!(switcher.contains("⎇ mijote/codex-1 +3"), "{switcher}");
        assert!(switcher.contains("★ done"), "{switcher}");
        assert!(switcher.contains("r rename"), "{switcher}");

        // Rename modal renders buffer and hints.
        app.mode = Mode::Rename;
        app.rename_buf = "api-cleanup".into();
        term.draw(|f| render(f, &app)).unwrap();
        let rename = dump(&term);
        assert!(rename.contains("rename session"), "{rename}");
        assert!(rename.contains("api-cleanup"), "{rename}");
        assert!(rename.contains("Enter save"), "{rename}");
        assert!(rename.contains("Esc cancel"), "{rename}");
    }

    #[test]
    fn find_match_cols_handles_case_and_wide_chars() {
        assert_eq!(
            find_match_cols("  ▎ Fix BUG and bug", "bug"),
            vec![(8, 11), (16, 19)]
        );
        assert_eq!(find_match_cols("日本語abc", "語A"), vec![(4, 7)]);
        assert!(find_match_cols("hello", "").is_empty());
        assert!(find_match_cols("hello", "xyz").is_empty());
    }

    #[test]
    fn render_highlights_search_matches_and_shows_counts() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.entries.push(Entry::User("first bug here".into()));
        s.entries.push(Entry::Agent("second BUG there".into()));
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
        // Initial draw populates transcript_text and transcript_height.
        term.draw(|f| render(f, &app)).unwrap();
        assert_eq!(app.transcript_height.get(), 11);

        app.handle_key(key(KeyCode::Char('/')));
        for c in "bug".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("SEARCH"), "{screen}");
        assert!(screen.contains("/bug"), "{screen}");
        assert!(screen.contains("[1/2]"), "{screen}");

        let transcript_highlights = |term: &Terminal<TestBackend>, app: &App| {
            let buf = term.backend().buffer();
            let view = transcript_area(buf.area, app.sidebar_visible, app.input.line_count(), 0, 0);
            let mut cur_hl = String::new();
            let mut other_hl = String::new();
            for y in view.y..view.bottom() {
                for x in view.x..view.right() {
                    let c = &buf[(x, y)];
                    if c.bg == ACCENT && c.fg == Color::Black && c.modifier.contains(Modifier::BOLD)
                    {
                        cur_hl.push_str(c.symbol());
                    } else if c.bg == WARN && c.fg == Color::Black {
                        other_hl.push_str(c.symbol());
                    }
                }
            }
            (cur_hl, other_hl)
        };

        // Current match cells use ACCENT + BOLD; other match cells use WARN.
        assert_eq!(
            transcript_highlights(&term, &app),
            ("bug".to_string(), "BUG".to_string())
        );

        // Enter returns to Normal mode with compact counter and quiet n/N · Esc cue.
        app.handle_key(key(KeyCode::Enter));
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("NORMAL"), "{screen}");
        assert!(screen.contains("/bug [1/2]"), "{screen}");
        assert!(screen.contains("n/N · Esc"), "{screen}");

        // Stepping to the next match swaps current highlight to the second line.
        app.handle_key(key(KeyCode::Char('n')));
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("[2/2]"), "{screen}");
        assert_eq!(
            transcript_highlights(&term, &app),
            ("BUG".to_string(), "bug".to_string())
        );

        // Non-matching query displays "no matches".
        app.handle_key(key(KeyCode::Char('/')));
        for c in "zzzz".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        term.draw(|f| render(f, &app)).unwrap();
        assert!(dump(&term).contains("no matches"));
    }

    #[test]
    fn render_collects_visible_links_clears_on_modal_and_emits_osc8() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.entries.push(Entry::Agent(
            "Read [ACP docs](https://agentclientprotocol.com) now.".into(),
        ));
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let buf = term.draw(|f| render(f, &app)).unwrap().buffer.clone();
        let screen = dump(&term);
        assert!(screen.contains("ACP docs[1]"), "{screen}");
        assert!(
            screen.contains("[1] https://agentclientprotocol.com"),
            "{screen}"
        );

        let links = app.visible_links.borrow().clone();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].url, "https://agentclientprotocol.com");

        let mut bytes = Vec::new();
        write_osc8_links(&mut bytes, &links, &buf, Some((5, 18))).unwrap();
        let out = String::from_utf8(bytes).unwrap();
        assert!(out.contains("\x1b]8;;https://agentclientprotocol.com\x1b\\"));
        assert!(out.contains("\x1b]8;;\x1b\\"));

        // Control characters in a URL must be stripped before writing OSC 8.
        let dirty = vec![ScreenLink {
            url: "https://x.y/\x1b[31m\x07evil".into(),
            ..links[0].clone()
        }];
        let mut bytes = Vec::new();
        write_osc8_links(&mut bytes, &dirty, &buf, None).unwrap();
        let out = String::from_utf8(bytes).unwrap();
        assert!(out.contains("\x1b]8;;https://x.y/[31mevil\x1b\\"));

        // Opening a modal suppresses visible links so OSC 8 never paints over it.
        app.mode = Mode::Help;
        term.draw(|f| render(f, &app)).unwrap();
        assert!(app.visible_links.borrow().is_empty());
    }

    #[test]
    fn render_shows_at_mention_popup_above_prompt() {
        let work = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(work.path().join("src")).unwrap();
        std::fs::write(work.path().join("src/main.rs"), "").unwrap();
        std::fs::write(work.path().join("Cargo.toml"), "").unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            work.path().to_path_buf(),
            work.path().to_path_buf(),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        app.sessions.push(s);
        app.mode = Mode::Insert;

        for c in "edit @ma".chars() {
            app.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(c),
                crossterm::event::KeyModifiers::NONE,
            ));
        }

        let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("@ma"), "{screen}");
        assert!(screen.contains("src/main.rs"), "{screen}");
        assert!(screen.contains("Tab/Enter insert"), "{screen}");
    }

    #[test]
    fn render_shows_question_modal_options_and_background_badge() {
        use crate::agent::acp::{QuestionField, QuestionOption};
        use crate::session::{Msg, UiMsg};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (s0, _, _) = Session::detached_with_questions(0, find("claude").unwrap());
        let (s1, _, _) = Session::detached_with_questions(1, find("codex").unwrap());
        app.sessions.push(s0);
        app.sessions.push(s1);

        let req = ElicitationRequest {
            session_id: None,
            message: "Which transport?".into(),
            fields: vec![
                QuestionField {
                    key: "question_0".into(),
                    title: Some("Transport".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::SingleSelect {
                        options: vec![
                            QuestionOption {
                                value: "ACP".into(),
                                label: "ACP".into(),
                                description: Some("Standard stdio".into()),
                            },
                            QuestionOption {
                                value: "JSON".into(),
                                label: "JSON".into(),
                                description: None,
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
            ],
        };
        // Session 1 (background) asks a question: header badge + bell.
        app.handle_msg(Msg {
            session: 1,
            body: UiMsg::Question(req.clone()),
        });
        assert!(app.pending_bell);
        let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        assert!(dump(&term).contains("1 waiting"));

        // Switch to session 1: question modal renders cleanly with inline Other option.
        app.selected = 1;
        app.sync_question_draft();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("question"), "{screen}");
        assert!(screen.contains("Which transport?"), "{screen}");
        assert!(screen.contains("1. ACP"), "{screen}");
        assert!(screen.contains("Standard stdio"), "{screen}");
        assert!(screen.contains("3. Other"), "{screen}");
        assert!(!screen.contains("Tab field"), "{screen}");
    }

    #[test]
    fn question_modal_wraps_long_titles_options_descriptions_text_and_errors() {
        use crate::agent::acp::{QuestionField, QuestionOption};
        use crate::session::{Msg, UiMsg};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (s0, _, _) = Session::detached_with_questions(0, find("claude").unwrap());
        app.sessions.push(s0);

        let req = ElicitationRequest {
            session_id: None,
            message: "Choose how the migration should proceed when dealing with long identifiers and schemas END_OF_MESSAGE".into(),
            fields: vec![
                QuestionField {
                    key: "question_0".into(),
                    title: Some(
                        "Which database rollout strategy should we adopt across every production region END_OF_TITLE"
                            .into(),
                    ),
                    description: None,
                    required: true,
                    kind: FieldKind::SingleSelect {
                        options: vec![
                            QuestionOption {
                                value: "blue_green".into(),
                                label: "Blue-green deployment with automated dual-write verification across all shards END_OF_SINGLE_LABEL".into(),
                                description: Some(
                                    "Keeps the previous cluster warm so we can cut back instantaneously if latency spikes END_OF_SINGLE_DESC"
                                        .into(),
                                ),
                            },
                            QuestionOption {
                                value: "fast".into(),
                                label: "Fast".into(),
                                description: Some("Short inline desc".into()),
                            },
                        ],
                        default: None,
                    },
                },
                QuestionField {
                    key: "question_1".into(),
                    title: Some("Checks".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::MultiSelect {
                        options: vec![QuestionOption {
                            value: "audit".into(),
                            label: "Run exhaustive schema compatibility checks against every historical snapshot END_OF_MULTI_LABEL".into(),
                            description: Some(
                                "Validates both forward and backward deserialization before approving END_OF_MULTI_DESC"
                                    .into(),
                            ),
                        }],
                        default: Vec::new(),
                    },
                },
                QuestionField {
                    key: "question_0_custom".into(),
                    title: Some("Other".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::Text {
                        default: Some(
                            "A very long custom answer typed by the user that definitely exceeds a single modal line END_OF_TEXT_INPUT"
                                .into(),
                        ),
                    },
                },
            ],
        };
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(req),
        });
        app.sync_question_draft();
        if let Some(draft) = app.question_draft.as_mut() {
            draft.error = Some(
                "Validation failed because the chosen configuration needs confirmation before proceeding END_OF_ERROR"
                    .into(),
            );
        }

        let mut term = Terminal::new(TestBackend::new(84, 38)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("END_OF_MESSAGE"), "{screen}");
        assert!(screen.contains("END_OF_TITLE *"), "{screen}");
        assert!(screen.contains("END_OF_SINGLE_LABEL"), "{screen}");
        assert!(screen.contains("END_OF_SINGLE_DESC"), "{screen}");
        // Short option label + description stay compact on one line.
        assert!(screen.contains("2. Fast — Short inline desc"), "{screen}");
        assert!(screen.contains("END_OF_MULTI_LABEL"), "{screen}");
        assert!(screen.contains("END_OF_MULTI_DESC"), "{screen}");
        assert!(screen.contains("END_OF_TEXT_INPUT"), "{screen}");
        assert!(screen.contains("END_OF_ERROR"), "{screen}");

        // Narrow terminal (< 48 cols) still wraps cleanly inside borders without clipping.
        let mut narrow = Terminal::new(TestBackend::new(40, 58)).unwrap();
        narrow.draw(|f| render(f, &app)).unwrap();
        let narrow_screen = dump(&narrow);
        assert!(narrow_screen.contains("END_OF_MESSAGE"), "{narrow_screen}");
        assert!(narrow_screen.contains("END_OF_TITLE *"), "{narrow_screen}");
        assert!(
            narrow_screen.contains("END_OF_SINGLE_LABEL"),
            "{narrow_screen}"
        );
        assert!(
            narrow_screen.contains("END_OF_SINGLE_DESC"),
            "{narrow_screen}"
        );
        assert!(
            narrow_screen.contains("END_OF_MULTI_LABEL"),
            "{narrow_screen}"
        );
        assert!(
            narrow_screen.contains("END_OF_MULTI_DESC"),
            "{narrow_screen}"
        );
        assert!(
            narrow_screen.contains("END_OF_TEXT_INPUT"),
            "{narrow_screen}"
        );
        assert!(narrow_screen.contains("END_OF_ERROR"), "{narrow_screen}");
    }

    #[test]
    fn question_modal_scrolls_wrapped_focused_option_and_places_wrapped_text_cursor() {
        use crate::agent::acp::{QuestionField, QuestionOption};
        use crate::session::{Msg, UiMsg};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (s0, _, _) = Session::detached_with_questions(0, find("claude").unwrap());
        app.sessions.push(s0);

        let req = ElicitationRequest {
            session_id: None,
            message: "Pick an option".into(),
            fields: vec![
                QuestionField {
                    key: "question_0".into(),
                    title: Some("Choices".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::SingleSelect {
                        options: vec![
                            QuestionOption {
                                value: "a".into(),
                                label: "First option".into(),
                                description: Some("Line one description that wraps across multiple rows in a short viewport".into()),
                            },
                            QuestionOption {
                                value: "b".into(),
                                label: "Second option".into(),
                                description: Some("Line two description that wraps across multiple rows in a short viewport".into()),
                            },
                            QuestionOption {
                                value: "c".into(),
                                label: "Third option with a long label that wraps cleanly onto a second line".into(),
                                description: Some("Detailed final option description ending with BOTTOM_MARKER".into()),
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
                    kind: FieldKind::Text {
                        default: Some(
                            "Typed a long custom answer that wraps onto multiple lines CURSOR_END"
                                .into(),
                        ),
                    },
                },
                QuestionField {
                    key: "notes".into(),
                    title: Some("Notes".into()),
                    description: None,
                    required: false,
                    kind: FieldKind::Text {
                        default: Some(
                            "Standalone note field that also wraps onto multiple lines NOTE_END"
                                .into(),
                        ),
                    },
                },
            ],
        };
        app.handle_msg(Msg {
            session: 0,
            body: UiMsg::Question(req),
        });
        app.sync_question_draft();
        // Focus the last preset option in a short terminal: its wrapped tail must scroll into view.
        if let Some(draft) = app.question_draft.as_mut() {
            draft.field_idx = 0;
            draft.option_idx = 2;
        }
        let mut short = Terminal::new(TestBackend::new(60, 12)).unwrap();
        short.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&short);
        assert!(screen.contains("BOTTOM_MARKER"), "{screen}");

        // Focus the inline Other option: wrapped custom text tail and cursor stay visible.
        if let Some(draft) = app.question_draft.as_mut() {
            draft.field_idx = 0;
            draft.option_idx = 3;
        }
        app.cursor_pos.set(None);
        short.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&short);
        assert!(screen.contains("CURSOR_END"), "{screen}");
        assert!(
            app.cursor_pos.get().is_some(),
            "expected inline Other text cursor"
        );

        // Focus the standalone wrapped text field: tail and cursor stay visible inside the modal.
        if let Some(draft) = app.question_draft.as_mut() {
            draft.field_idx = 1;
            draft.option_idx = 0;
        }
        app.cursor_pos.set(None);
        short.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&short);
        assert!(screen.contains("NOTE_END"), "{screen}");
        assert!(
            app.cursor_pos.get().is_some(),
            "expected standalone text cursor"
        );
    }

    #[test]
    fn wrap_input_preserves_spaces_and_breaks_words() {
        assert_eq!(wrap_input("", 10), vec![""]);
        assert_eq!(wrap_input("hello world", 7), vec!["hello ", "world"]);
        assert_eq!(wrap_input("hello ", 6), vec!["hello "]);
        assert_eq!(wrap_input("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn render_shows_effort_in_header_and_picker_modal() {
        use crate::agent::acp::{EffortState, ModelInfo, ModelState, SelectOptionInfo};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.models = ModelState {
            current: Some("opus".into()),
            available: vec![ModelInfo {
                id: "opus".into(),
                name: "Opus".into(),
            }],
            config_id: Some("model".into()),
        };
        s.effort = EffortState {
            current: Some("high".into()),
            available: vec![
                SelectOptionInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: None,
                },
                SelectOptionInfo {
                    id: "high".into(),
                    name: "High".into(),
                    description: Some("Deeper reasoning".into()),
                },
            ],
            config_id: Some("effort".into()),
        };
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("· Opus"), "{screen}");
        assert!(screen.contains("· High"), "{screen}");
        assert!(!screen.contains("effort:"), "{screen}");

        app.mode = Mode::Effort;
        app.effort_cursor = 1;
        term.draw(|f| render(f, &app)).unwrap();
        let modal_screen = dump(&term);
        assert!(modal_screen.contains("EFFORT"), "{modal_screen}");
        assert!(modal_screen.contains("effort"), "{modal_screen}");
        assert!(modal_screen.contains("High ✓"), "{modal_screen}");
        assert!(modal_screen.contains("Deeper reasoning"), "{modal_screen}");
    }

    #[test]
    fn render_shows_session_mode_in_header_and_picker_modal() {
        use crate::agent::acp::{SelectOptionInfo, SessionModeState};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.modes = SessionModeState {
            current: Some("bypassPermissions".into()),
            available: vec![
                SelectOptionInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: Some("Ask before edits".into()),
                },
                SelectOptionInfo {
                    id: "bypassPermissions".into(),
                    name: "Auto".into(),
                    description: Some("Approve edits automatically".into()),
                },
            ],
            config_id: Some("mode".into()),
        };
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("· Auto"), "{screen}");
        assert!(!screen.contains("mode:"), "{screen}");

        app.mode = Mode::SessionModes;
        app.session_mode_cursor = 1;
        term.draw(|f| render(f, &app)).unwrap();
        let modal_screen = dump(&term);
        assert!(modal_screen.contains("MODE"), "{modal_screen}");
        assert!(modal_screen.contains("Auto ✓"), "{modal_screen}");
        assert!(
            modal_screen.contains("Approve edits automatically"),
            "{modal_screen}"
        );
    }

    #[test]
    fn render_shows_slash_command_popup_above_prompt() {
        use crate::agent::acp::AvailableCommand;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.commands = vec![
            AvailableCommand {
                name: "compact".into(),
                description: "Compact conversation history".into(),
                input_hint: None,
            },
            AvailableCommand {
                name: "web".into(),
                description: "Search the web".into(),
                input_hint: Some("query".into()),
            },
        ];
        app.sessions.push(s);
        app.mode = Mode::Insert;

        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        let mut term = Terminal::new(TestBackend::new(90, 22)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("/ commands (10)"), "{screen}");
        assert!(screen.contains("/model"), "{screen}");
        assert!(screen.contains("local"), "{screen}");
        assert!(screen.contains("/effort"), "{screen}");
        assert!(screen.contains("/mode"), "{screen}");
        assert!(screen.contains("/task"), "{screen}");
        assert!(screen.contains("/history"), "{screen}");
        assert!(screen.contains("/sidebar"), "{screen}");
        assert!(screen.contains("/usage"), "{screen}");
        assert!(screen.contains("/clear"), "{screen}");
        assert!(screen.contains("/compact"), "{screen}");
        assert!(screen.contains("Compact conversation history"), "{screen}");
        assert!(screen.contains("/web"), "{screen}");
        assert!(screen.contains("<query>"), "{screen}");
        assert!(screen.contains("Tab"), "{screen}");

        // Narrow query with no matches renders empty-state message.
        for ch in "zzz".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        term.draw(|f| render(f, &app)).unwrap();
        let empty_screen = dump(&term);
        assert!(empty_screen.contains("/zzz · no matches"), "{empty_screen}");
        assert!(
            empty_screen.contains("no matching commands"),
            "{empty_screen}"
        );
    }

    #[test]
    fn format_tokens_pct_and_cost_handle_boundaries() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_000), "1k");
        assert_eq!(format_tokens(1_240), "1.2k");
        assert_eq!(format_tokens(9_949), "9.9k");
        assert_eq!(format_tokens(9_950), "10k");
        assert_eq!(format_tokens(45_200), "45k");
        assert_eq!(format_tokens(200_000), "200k");
        assert_eq!(format_tokens(999_500), "1M");
        assert_eq!(format_tokens(1_250_000), "1.3M");

        assert_eq!(format_tokens_exact(0), "0");
        assert_eq!(format_tokens_exact(84_210), "84,210");
        assert_eq!(format_tokens_exact(1_000_000), "1,000,000");

        assert_eq!(format_pct(0, 200_000), "0%");
        assert_eq!(format_pct(500, 200_000), "<1%");
        assert_eq!(format_pct(84_000, 200_000), "42%");
        assert_eq!(format_pct(200_000, 200_000), "100%");

        assert_eq!(
            format_cost(&CostInfo {
                amount: 0.004,
                currency: "USD".into()
            }),
            "$0.004"
        );
        assert_eq!(
            format_cost(&CostInfo {
                amount: 0.14,
                currency: "USD".into()
            }),
            "$0.14"
        );
        assert_eq!(
            format_cost(&CostInfo {
                amount: 1.5,
                currency: "EUR".into()
            }),
            "1.50 EUR"
        );
    }

    #[test]
    fn render_shows_context_gauge_on_prompt_switcher_and_usage_modal() {
        use crate::agent::acp::{TokenUsage, UsageUpdate};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        app.sessions.push(s);

        // Before any usage arrives, no context gauge is drawn on the prompt box.
        let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let before = dump(&term);
        assert!(!before.contains("ctx "), "{before}");

        // Empty Usage modal explains that no usage was reported yet.
        app.mode = Mode::Usage;
        term.draw(|f| render(f, &app)).unwrap();
        let empty_modal = dump(&term);
        assert!(empty_modal.contains("USAGE"), "{empty_modal}");
        assert!(empty_modal.contains("usage & context"), "{empty_modal}");
        assert!(
            empty_modal.contains("No context or token usage reported yet."),
            "{empty_modal}"
        );
        app.mode = Mode::Normal;

        // Populate context usage + cost + token breakdown.
        app.sessions[0].usage.apply_update(UsageUpdate {
            used: 84_000,
            size: 200_000,
            cost: Some(CostInfo {
                amount: 0.14,
                currency: "USD".into(),
            }),
        });
        app.sessions[0].usage.apply_tokens(TokenUsage {
            total_tokens: 96_000,
            input_tokens: 12_000,
            output_tokens: 4_000,
            thought_tokens: Some(1_800),
            cached_read_tokens: Some(78_000),
            cached_write_tokens: Some(2_000),
        });

        term.draw(|f| render(f, &app)).unwrap();
        let main_screen = dump(&term);
        assert!(
            main_screen.contains("ctx ███░░░░░ 42% · 84k/200k · $0.14 · uncached 14k"),
            "{main_screen}"
        );

        // Narrow terminal degrades gracefully without panicking or dropping %.
        let mut narrow = Terminal::new(TestBackend::new(26, 16)).unwrap();
        narrow.draw(|f| render(f, &app)).unwrap();
        let narrow_screen = dump(&narrow);
        assert!(narrow_screen.contains("ctx"), "{narrow_screen}");
        assert!(narrow_screen.contains("42%"), "{narrow_screen}");

        // Switcher shows compact `ctx 42%` badge.
        app.mode = Mode::Switcher;
        term.draw(|f| render(f, &app)).unwrap();
        let switcher = dump(&term);
        assert!(switcher.contains("ctx 42%"), "{switcher}");

        // Usage modal shows full breakdown.
        app.mode = Mode::Usage;
        term.draw(|f| render(f, &app)).unwrap();
        let modal_screen = dump(&term);
        assert!(modal_screen.contains("context window"), "{modal_screen}");
        assert!(modal_screen.contains("42.0%"), "{modal_screen}");
        assert!(
            modal_screen.contains("84,000 / 200,000 tokens"),
            "{modal_screen}"
        );
        assert!(
            modal_screen.contains("116,000 tokens (58.0%)"),
            "{modal_screen}"
        );
        assert!(modal_screen.contains("$0.14 USD"), "{modal_screen}");
        assert!(modal_screen.contains("token usage"), "{modal_screen}");
        assert!(modal_screen.contains("96,000"), "{modal_screen}");
        assert!(modal_screen.contains("uncached"), "{modal_screen}");
        assert!(modal_screen.contains("14,000"), "{modal_screen}");
        assert!(
            modal_screen.contains("78,000 (85% cache hit)"),
            "{modal_screen}"
        );
        assert!(modal_screen.contains("1,800"), "{modal_screen}");

        // High context (>= 80%) colors the percentage cell red (ERR).
        app.mode = Mode::Normal;
        app.sessions[0].usage.apply_update(UsageUpdate {
            used: 170_000,
            size: 200_000,
            cost: None,
        });
        term.draw(|f| render(f, &app)).unwrap();
        let buf = term.backend().buffer();
        let high_screen = dump(&term);
        assert!(high_screen.contains("85%"), "{high_screen}");
        let mut found_err_cell = false;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let c = &buf[(x, y)];
                if c.symbol() == "█" && c.fg == ERR {
                    found_err_cell = true;
                }
            }
        }
        assert!(found_err_cell, "expected red filled bar at 85% context");
    }

    #[test]
    fn prompt_usage_title_falls_back_to_tokens_when_window_unknown() {
        use crate::agent::acp::TokenUsage;

        let mut usage = SessionUsage::default();
        usage.apply_tokens(TokenUsage {
            total_tokens: 12_400,
            input_tokens: 10_000,
            output_tokens: 2_400,
            thought_tokens: None,
            cached_read_tokens: None,
            cached_write_tokens: None,
        });
        let line = prompt_usage_title(&usage, 40).expect("should show token fallback");
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, " tok 12k ");
    }

    #[test]
    fn prompt_usage_title_shows_uncached_indicator_warns_on_cold_miss_and_degrades() {
        use crate::agent::acp::{CacheTtl, UsageUpdate};
        use std::time::Instant;

        // Cold Claude miss: 40k cache write + 12 input -> `uncached 40k` in WARN.
        let mut usage = SessionUsage::default();
        usage.apply_update(UsageUpdate {
            used: 40_512,
            size: 200_000,
            cost: Some(CostInfo {
                amount: 0.25,
                currency: "USD".into(),
            }),
        });
        usage.apply_tokens(TokenUsage {
            total_tokens: 40_512,
            input_tokens: 12,
            output_tokens: 500,
            thought_tokens: None,
            cached_read_tokens: Some(0),
            cached_write_tokens: Some(40_000),
        });
        usage.cache.record(Some(CacheTtl::OneHour), Instant::now());

        let wide = prompt_usage_title(&usage, 90).expect("wide border title");
        let wide_text: String = wide.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(wide_text.contains("uncached 40k"), "{wide_text}");
        assert!(wide_text.contains("cache "), "{wide_text}");
        let uncached_span = wide
            .spans
            .iter()
            .find(|s| s.content.as_ref() == "uncached 40k")
            .expect("uncached span");
        assert_eq!(uncached_span.style.fg, Some(WARN));

        // Medium width drops cost first while keeping uncached + cache.
        let med = prompt_usage_title(&usage, 58).expect("medium border title");
        let med_text: String = med.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(!med_text.contains("$0.25"), "{med_text}");
        assert!(med_text.contains("uncached 40k"), "{med_text}");
        assert!(med_text.contains("cache "), "{med_text}");

        // Inclusive-input (OpenAI/Codex) fallback with unknown window shows `uncached 10k` in DIM.
        let mut codex = SessionUsage::default();
        codex.apply_tokens(TokenUsage {
            total_tokens: 51_000,
            input_tokens: 50_000,
            output_tokens: 1_000,
            thought_tokens: None,
            cached_read_tokens: Some(40_000),
            cached_write_tokens: None,
        });
        let fb = prompt_usage_title(&codex, 40).expect("fallback title");
        let fb_text: String = fb.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(fb_text, " tok 51k · uncached 10k ");
        let fb_span = fb
            .spans
            .iter()
            .find(|s| s.content.as_ref() == "uncached 10k")
            .expect("fallback uncached span");
        assert_eq!(fb_span.style, DIM);
    }

    #[test]
    fn render_shows_prompt_cache_countdown_expired_and_model_switch_cold() {
        use crate::agent::acp::{CacheTtl, UsageUpdate};
        use std::time::{Duration, Instant};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.usage.apply_update(UsageUpdate {
            used: 84_000,
            size: 200_000,
            cost: Some(CostInfo {
                amount: 0.14,
                currency: "USD".into(),
            }),
        });
        // Warm 5m cache (just warmed).
        s.usage
            .cache
            .record(Some(CacheTtl::FiveMinutes), Instant::now());
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(96, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let warm_screen = dump(&term);
        assert!(
            warm_screen.contains("cache 4m") || warm_screen.contains("cache 5m"),
            "{warm_screen}"
        );

        // Usage modal shows warm + TTL tier.
        app.mode = Mode::Usage;
        term.draw(|f| render(f, &app)).unwrap();
        let warm_modal = dump(&term);
        assert!(warm_modal.contains("prompt cache"), "{warm_modal}");
        assert!(warm_modal.contains("warm ·"), "{warm_modal}");
        assert!(warm_modal.contains("(5m TTL)"), "{warm_modal}");

        // Expired cache (warmed 6 minutes ago with 5m TTL).
        app.mode = Mode::Normal;
        app.sessions[0].usage.cache.warmed_at =
            Instant::now().checked_sub(Duration::from_secs(360));
        term.draw(|f| render(f, &app)).unwrap();
        let exp_screen = dump(&term);
        assert!(exp_screen.contains("cache expired"), "{exp_screen}");

        app.mode = Mode::Usage;
        term.draw(|f| render(f, &app)).unwrap();
        let exp_modal = dump(&term);
        assert!(
            exp_modal.contains("expired (5m TTL elapsed)"),
            "{exp_modal}"
        );

        // Model-switch invalidation shows `cache cold`.
        app.mode = Mode::Normal;
        app.sessions[0].usage.invalidate_cache_for_model_switch();
        term.draw(|f| render(f, &app)).unwrap();
        let cold_screen = dump(&term);
        assert!(cold_screen.contains("cache cold"), "{cold_screen}");

        app.mode = Mode::Usage;
        term.draw(|f| render(f, &app)).unwrap();
        let cold_modal = dump(&term);
        assert!(
            cold_modal.contains("cold (invalidated by model switch)"),
            "{cold_modal}"
        );
    }

    #[test]
    fn render_usage_shows_quota_status_bars_states_and_scrolling() {
        use crate::agent::quota::{QuotaBucket, QuotaGroup, QuotaReport};
        use crate::app::QuotaCacheEntry;
        use std::time::Instant;

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("antigravity").unwrap());
        s.status = Status::Idle;
        app.sessions.push(s);
        app.mode = Mode::Usage;

        // Loading state shows spinner text.
        app.quotas.insert(
            "antigravity".into(),
            QuotaCacheEntry {
                loading_since: Some(Instant::now()),
                ..Default::default()
            },
        );
        let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let loading = dump(&term);
        assert!(loading.contains("usage & quota"), "{loading}");
        assert!(loading.contains("Fetching account quota…"), "{loading}");

        // Error state surfaces the failure and retry hint.
        app.quotas.insert(
            "antigravity".into(),
            QuotaCacheEntry {
                error: Some("not signed in".into()),
                ..Default::default()
            },
        );
        term.draw(|f| render(f, &app)).unwrap();
        let failed = dump(&term);
        assert!(failed.contains("not signed in"), "{failed}");
        assert!(failed.contains("Press r to retry."), "{failed}");

        // Populated quota report renders model groups, bracketed bars, colors, and scroll indicator.
        app.quotas.insert(
            "antigravity".into(),
            QuotaCacheEntry {
                report: Some(QuotaReport {
                    account: Some("dev@example.com".into()),
                    description: Some("Models share weekly and 5-hour limits.".into()),
                    groups: vec![
                        QuotaGroup {
                            name: "Gemini Models".into(),
                            description: Some(
                                "Models within this group: Gemini Flash, Gemini Pro".into(),
                            ),
                            buckets: vec![
                                QuotaBucket {
                                    id: "gemini-weekly".into(),
                                    name: "Weekly Limit Remaining".into(),
                                    description: Some("Refreshes in 6 days, 7 hours.".into()),
                                    window: Some("weekly".into()),
                                    remaining_fraction: 0.9654,
                                    reset_time: None,
                                },
                                QuotaBucket {
                                    id: "gemini-5h".into(),
                                    name: "Five Hour Limit Remaining".into(),
                                    description: None,
                                    window: Some("5h".into()),
                                    remaining_fraction: 0.25,
                                    reset_time: Some("2026-12-20T21:30:44Z".into()),
                                },
                            ],
                        },
                        QuotaGroup {
                            name: "Claude and GPT models".into(),
                            description: Some(
                                "Models within this group: Claude Opus, Claude Sonnet".into(),
                            ),
                            buckets: vec![
                                QuotaBucket {
                                    id: "3p-weekly".into(),
                                    name: "Weekly Limit Remaining".into(),
                                    description: None,
                                    window: Some("weekly".into()),
                                    remaining_fraction: 1.0,
                                    reset_time: None,
                                },
                                QuotaBucket {
                                    id: "3p-5h".into(),
                                    name: "Five Hour Limit Remaining".into(),
                                    description: None,
                                    window: Some("5h".into()),
                                    remaining_fraction: 0.0,
                                    reset_time: None,
                                },
                            ],
                        },
                    ],
                }),
                fetched_at: Some(Instant::now()),
                loading_since: None,
                error: None,
            },
        );

        // Tall terminal displays full quota groups without scrolling.
        let mut tall = Terminal::new(TestBackend::new(90, 44)).unwrap();
        tall.draw(|f| render(f, &app)).unwrap();
        let full = dump(&tall);
        assert!(full.contains("GEMINI MODELS"), "{full}");
        assert!(
            full.contains("Models within this group: Gemini Flash, Gemini Pro"),
            "{full}"
        );
        assert!(full.contains("Weekly Limit Remaining"), "{full}");
        assert!(full.contains("96.54%"), "{full}");
        assert!(full.contains("Refreshes in 6 days, 7 hours."), "{full}");
        assert!(full.contains("25.00%"), "{full}");
        assert!(full.contains("CLAUDE AND GPT MODELS"), "{full}");
        assert!(full.contains("100.00%"), "{full}");
        assert!(full.contains("Quota available"), "{full}");
        assert!(full.contains("0.00%"), "{full}");
        assert!(full.contains("Quota exhausted"), "{full}");
        assert!(full.contains("[█"), "{full}");
        assert_eq!(app.usage_max_scroll.get(), 0);

        // Verify color thresholds: green bar for 96.54%/100%, yellow bar for 25%.
        let buf = tall.backend().buffer();
        let mut has_ok_bar = false;
        let mut has_warn_bar = false;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let c = &buf[(x, y)];
                if c.symbol() == "█" {
                    if c.fg == OK {
                        has_ok_bar = true;
                    } else if c.fg == WARN {
                        has_warn_bar = true;
                    }
                }
            }
        }
        assert!(has_ok_bar, "expected green filled quota bar");
        assert!(has_warn_bar, "expected yellow filled quota bar at 25%");

        // Short terminal activates scrolling with `(1–N of M lines)` indicator.
        term.draw(|f| render(f, &app)).unwrap();
        let paged = dump(&term);
        assert!(paged.contains("(1–"), "{paged}");
        assert!(paged.contains("lines)"), "{paged}");
        assert!(app.usage_max_scroll.get() > 0);

        // Scrolling to bottom reveals the second group and exhausted bucket.
        app.usage_scroll.set(app.usage_max_scroll.get());
        term.draw(|f| render(f, &app)).unwrap();
        let scrolled = dump(&term);
        assert!(scrolled.contains("Quota exhausted"), "{scrolled}");
    }

    #[test]
    fn format_cwd_abbreviates_home_prefix() {
        let home = Path::new("/Users/alice");
        assert_eq!(format_cwd(Path::new("/Users/alice"), Some(home)), "~");
        assert_eq!(
            format_cwd(Path::new("/Users/alice/dev/mijote"), Some(home)),
            "~/dev/mijote"
        );
        assert_eq!(
            format_cwd(Path::new("/var/tmp/repo"), Some(home)),
            "/var/tmp/repo"
        );
        assert_eq!(
            format_cwd(Path::new("/Users/alice/dev"), None),
            "/Users/alice/dev"
        );
    }

    #[test]
    fn slim_header_omits_idle_and_current_directory_and_never_overlaps() {
        use crate::agent::acp::{EffortState, ModelInfo, ModelState, SelectOptionInfo};

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work/mijote"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.label = Some("very-long-session-label-name".into());
        s.models = ModelState {
            current: Some("sonnet".into()),
            available: vec![ModelInfo {
                id: "sonnet".into(),
                name: "Claude Sonnet 4.6".into(),
            }],
            config_id: Some("model".into()),
        };
        s.effort = EffortState {
            current: Some("high".into()),
            available: vec![SelectOptionInfo {
                id: "high".into(),
                name: "High".into(),
                description: None,
            }],
            config_id: Some("effort".into()),
        };
        app.sessions.push(s);

        // Idle default session: no "current directory", no "idle", no horizontal rule on row 1.
        let mut term = Terminal::new(TestBackend::new(90, 18)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        let rows: Vec<&str> = screen.lines().collect();
        assert!(!rows[0].contains("current directory"), "{}", rows[0]);
        assert!(!rows[0].contains("idle"), "{}", rows[0]);
        assert!(!rows[1].contains('─'), "{}", rows[1]);

        // Narrow terminal with active right status: left truncates cleanly with `…` and right stays intact.
        app.sessions[0].status = Status::Running;
        app.sessions[0].turn_started = Some(std::time::Instant::now());
        app.scroll = 3;
        let mut narrow = Terminal::new(TestBackend::new(48, 16)).unwrap();
        narrow.draw(|f| render(f, &app)).unwrap();
        let narrow_screen = dump(&narrow);
        let header_row = narrow_screen.lines().next().unwrap();
        assert!(header_row.contains('…'), "{header_row}");
        assert!(header_row.contains("↓ scrolled"), "{header_row}");
        assert!(header_row.contains("working 0s"), "{header_row}");
    }

    #[test]
    fn quiet_status_bar_hides_command_hints_and_surfaces_context_badges() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work/mijote"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s0, _) = Session::detached(0, find("claude").unwrap());
        s0.status = Status::Idle;
        app.sessions.push(s0);

        let mut term = Terminal::new(TestBackend::new(100, 18)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        let status_row = screen.lines().last().unwrap();
        assert!(status_row.contains(" NORMAL "), "{status_row}");
        assert!(status_row.contains("/work/mijote"), "{status_row}");
        assert!(status_row.contains("? help"), "{status_row}");
        assert!(!status_row.contains("i insert"), "{status_row}");
        assert!(!status_row.contains("␣ commands"), "{status_row}");
        assert!(!status_row.contains("^U/^D"), "{status_row}");

        // Insert mode also stays quiet (no wall of command hints).
        app.mode = Mode::Insert;
        term.draw(|f| render(f, &app)).unwrap();
        let insert_screen = dump(&term);
        let insert_status = insert_screen.lines().last().unwrap();
        assert!(insert_status.contains(" INSERT "), "{insert_status}");
        assert!(!insert_status.contains("S-Enter"), "{insert_status}");
        assert!(!insert_status.contains("^A commands"), "{insert_status}");

        // Multiple sessions and mouse-off show compact indicators.
        let (mut s1, _) = Session::detached(1, find("codex").unwrap());
        s1.status = Status::Idle;
        app.sessions.push(s1);
        app.selected = 1;
        app.mouse = false;
        term.draw(|f| render(f, &app)).unwrap();
        let multi_screen = dump(&term);
        let multi_status = multi_screen.lines().last().unwrap();
        assert!(multi_status.contains("[2/2 sessions]"), "{multi_status}");
        assert!(multi_status.contains("[mouse off]"), "{multi_status}");
    }

    #[test]
    fn delayed_leader_popup_renders_adaptively_and_suppresses_links_and_cursor() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.entries.push(Entry::Agent(
            "See [docs](https://example.com/docs) for details.".into(),
        ));
        app.sessions.push(s);
        app.mode = Mode::Insert;

        // Immediately after pressing leader, only the LEADER badge changes (no popup flash).
        app.leader = true;
        app.leader_hint = false;
        let mut term = Terminal::new(TestBackend::new(96, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let early = dump(&term);
        assert!(early.contains(" LEADER "), "{early}");
        assert!(!early.contains("new worktree"), "{early}");
        assert!(!app.visible_links.borrow().is_empty());

        // Once leader_hint activates, the floating which-key popup appears and clears links/cursor.
        app.leader_hint = true;
        term.draw(|f| render(f, &app)).unwrap();
        let wide = dump(&term);
        assert!(wide.contains("commands"), "{wide}");
        assert!(wide.contains("session"), "{wide}");
        assert!(wide.contains("agent"), "{wide}");
        assert!(wide.contains("view"), "{wide}");
        assert!(wide.contains("new worktree"), "{wide}");
        assert!(wide.contains("usage & context"), "{wide}");
        assert!(wide.contains("details"), "{wide}");
        assert!(wide.contains("mouse off"), "{wide}");
        assert!(wide.contains("Esc cancel"), "{wide}");
        assert!(app.visible_links.borrow().is_empty());
        assert!(app.cursor_pos.get().is_none());

        // Dynamic labels flip when trace/mouse toggles are active.
        app.show_trace = true;
        app.mouse = false;
        term.draw(|f| render(f, &app)).unwrap();
        let toggled = dump(&term);
        assert!(toggled.contains("compact"), "{toggled}");
        assert!(toggled.contains("mouse on"), "{toggled}");

        // Medium (2-column) and narrow (1-column) widths render cleanly without panicking.
        let mut medium = Terminal::new(TestBackend::new(56, 22)).unwrap();
        medium.draw(|f| render(f, &app)).unwrap();
        let med_screen = dump(&medium);
        assert!(med_screen.contains("commands"), "{med_screen}");
        assert!(med_screen.contains("new worktree"), "{med_screen}");
        assert!(med_screen.contains("quit"), "{med_screen}");

        let mut narrow = Terminal::new(TestBackend::new(34, 24)).unwrap();
        narrow.draw(|f| render(f, &app)).unwrap();
        let nar_screen = dump(&narrow);
        assert!(nar_screen.contains("commands"), "{nar_screen}");
        assert!(nar_screen.contains("new worktree"), "{nar_screen}");
    }

    #[test]
    fn render_shows_queue_tray_overflow_interrupting_paused_and_prompt_hints() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.send_prompt("initial prompt".into());
        s.queue.push_back("first follow-up".into());
        s.queue.push_back("line one\nline two".into());
        s.queue.push_back("third follow-up".into());
        s.queue.push_back("fourth follow-up".into());
        app.sessions.push(s);
        app.mode = Mode::Insert;

        // Running with 4 queued items: shows tray, multi-line preview `↵`, overflow, and prompt hint.
        let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("queued (4)"), "{screen}");
        assert!(screen.contains("first follow-up"), "{screen}");
        assert!(screen.contains("line one ↵ line two"), "{screen}");
        assert!(screen.contains("(+2 more)"), "{screen}");
        assert!(screen.contains("Enter queue"), "{screen}");
        assert!(screen.contains("send now"), "{screen}");

        // `locate` and `transcript_area` account for the queue tray cleanly.
        let qh = queue_height(&app.sessions[0]);
        assert_eq!(qh, 4);
        let area = Rect::new(0, 0, 90, 24);
        let t_area = transcript_area(area, true, 1, qh, 0);
        assert_eq!(
            locate(area, true, 1, qh, 0, 5, t_area.bottom()),
            Region::Other
        );
        assert_eq!(
            locate(area, true, 1, qh, 0, 5, t_area.bottom() + qh),
            Region::Input
        );

        // Interrupting state shows `sending next (interrupting…)` and `»` marker.
        app.sessions[0].send_now("urgent now".into());
        term.draw(|f| render(f, &app)).unwrap();
        let int_screen = dump(&term);
        assert!(
            int_screen.contains("sending next (interrupting…)"),
            "{int_screen}"
        );
        assert!(int_screen.contains("» urgent now"), "{int_screen}");

        // Paused state (Idle with remaining queue) shows `paused` and `Enter resume`.
        app.sessions[0].cancel();
        app.sessions[0].apply(crate::session::UiMsg::TurnDone(
            crate::agent::acp::StopReason::Cancelled,
        ));
        term.draw(|f| render(f, &app)).unwrap();
        let paused = dump(&term);
        assert!(paused.contains("paused"), "{paused}");
        assert!(paused.contains("Enter resume"), "{paused}");

        // Switcher shows queued count for sessions with queued prompts.
        app.mode = Mode::Switcher;
        term.draw(|f| render(f, &app)).unwrap();
        let sw = dump(&term);
        assert!(sw.contains("queued"), "{sw}");

        // Tiny terminal shrinks queue tray without starving transcript or panicking.
        app.mode = Mode::Insert;
        let mut tiny = Terminal::new(TestBackend::new(30, 10)).unwrap();
        tiny.draw(|f| render(f, &app)).unwrap();
    }

    #[test]
    fn render_shows_attached_image_badge_and_help_and_leader_entries() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.set_supports_image(true);
        app.sessions.push(s);
        app.mode = Mode::Insert;
        let png = b"\x89PNG\r\n\x1a\n1234".to_vec();
        app.handle_clipboard_image(Ok(Some(crate::clipboard::ClipboardImage::Bytes {
            data: png.clone(),
            mime_type: "image/png".into(),
        })));

        let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("1 image"), "{screen}");
        assert!(screen.contains("[Image #1]"), "{screen}");

        app.handle_clipboard_image(Ok(Some(crate::clipboard::ClipboardImage::Bytes {
            data: png,
            mime_type: "image/png".into(),
        })));
        term.draw(|f| render(f, &app)).unwrap();
        let screen2 = dump(&term);
        assert!(screen2.contains("2 images"), "{screen2}");

        // Leader popup lists `paste image`.
        app.mode = Mode::Normal;
        app.leader = true;
        app.leader_hint = true;
        term.draw(|f| render(f, &app)).unwrap();
        let leader_screen = dump(&term);
        assert!(leader_screen.contains("paste image"), "{leader_screen}");

        // Help modal documents `C-v / Alt-v`.
        app.leader = false;
        app.leader_hint = false;
        app.mode = Mode::Help;
        term.draw(|f| render(f, &app)).unwrap();
        let help_screen = dump(&term);
        assert!(help_screen.contains("C-v / Alt-v"), "{help_screen}");
    }

    #[test]
    fn render_shows_dormant_standby_status_and_resume_hint() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            dir.path().to_path_buf(),
            dir.path().join("wt"),
            crate::store::Store::new(dir.path().join("sessions")),
            tx,
        );
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Dormant;
        s.acp_session_id = Some("acp-123".into());
        s.entries.push(Entry::User("earlier".into()));
        s.entries.push(Entry::Agent("done".into()));
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("standby"), "{screen}");
        assert!(screen.contains("resume agent context"), "{screen}");
        assert!(screen.contains("resume & send"), "{screen}");

        // Without a saved ACP session id, wording clarifies a fresh agent will start.
        app.sessions[0].acp_session_id = None;
        term.draw(|f| render(f, &app)).unwrap();
        let screen2 = dump(&term);
        assert!(screen2.contains("start a fresh agent"), "{screen2}");
        assert!(screen2.contains("start & send"), "{screen2}");
    }

    #[test]
    fn render_shows_task_groups_in_header_switcher_task_modal_and_history_browser() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        let other = dir.path().join("other-proj");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let store = crate::store::Store::new(dir.path().join("sessions"));
        store
            .save(
                "10-claude",
                &crate::store::Record {
                    agent: "claude".into(),
                    cwd: cwd.clone(),
                    worktree: None,
                    entries: vec![Entry::User("investigate timeout".into())],
                    model: None,
                    effort: None,
                    mode: None,
                    label: Some("timeout".into()),
                    session_id: Some("acp-1".into()),
                    task: Some("auth".into()),
                    closed: true,
                    updated_at: Some(crate::store::now_millis()),
                    pr: None,
                },
            )
            .unwrap();
        store
            .save(
                "20-codex",
                &crate::store::Record {
                    agent: "codex".into(),
                    cwd: other.clone(),
                    worktree: None,
                    entries: vec![Entry::User("add stripe webhook".into())],
                    model: None,
                    effort: None,
                    mode: None,
                    label: None,
                    session_id: None,
                    task: Some("billing".into()),
                    closed: true,
                    updated_at: Some(crate::store::now_millis()),
                    pr: None,
                },
            )
            .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd, dir.path().join("wt"), store, tx);
        let (mut s0, _) = Session::detached(0, find("claude").unwrap());
        s0.status = Status::Idle;
        s0.task = Some("auth".into());
        s0.label = Some("oauth".into());
        let (mut s1, _) = Session::detached(1, find("codex").unwrap());
        s1.status = Status::Idle;
        app.sessions.push(s0);
        app.sessions.push(s1);

        let mut term = Terminal::new(TestBackend::new(96, 24)).unwrap();

        // Header shows [task] badge.
        term.draw(|f| render(f, &app)).unwrap();
        let hdr = dump(&term);
        assert!(hdr.contains("[auth]"), "{hdr}");

        // Switcher groups sessions under task headings.
        app.mode = Mode::Switcher;
        term.draw(|f| render(f, &app)).unwrap();
        let sw = dump(&term);
        assert!(sw.contains("▾ auth"), "{sw}");
        assert!(sw.contains("▾ ungrouped"), "{sw}");
        assert!(sw.contains("t task"), "{sw}");
        assert!(sw.contains("h history"), "{sw}");

        // Task assignment modal renders existing task suggestions.
        app.mode = Mode::Task;
        app.task_buf = "auth".into();
        term.draw(|f| render(f, &app)).unwrap();
        let task_screen = dump(&term);
        assert!(task_screen.contains("assign task"), "{task_screen}");
        assert!(task_screen.contains("existing: auth"), "{task_screen}");

        // History browser renders saved records, search input, resumable icon, and scope toggle.
        app.mode = Mode::Normal;
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(' '),
            crossterm::event::KeyModifiers::NONE,
        ));
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('h'),
            crossterm::event::KeyModifiers::NONE,
        ));
        term.draw(|f| render(f, &app)).unwrap();
        let hist_local = dump(&term);
        assert!(hist_local.contains("history · this dir"), "{hist_local}");
        assert!(hist_local.contains("[auth]"), "{hist_local}");
        assert!(hist_local.contains("investigate timeout"), "{hist_local}");
        assert!(hist_local.contains("↺"), "{hist_local}");
        assert!(hist_local.contains("closed"), "{hist_local}");
        assert!(hist_local.contains("j/k move"), "{hist_local}");
        assert!(hist_local.contains("/ search"), "{hist_local}");
        assert_eq!(app.cursor_pos.get(), None);

        // Pressing `/` focuses the search input and places the cursor there.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('/'),
            crossterm::event::KeyModifiers::NONE,
        ));
        term.draw(|f| render(f, &app)).unwrap();
        let hist_search = dump(&term);
        assert!(hist_search.contains("Esc browse"), "{hist_search}");
        assert!(app.cursor_pos.get().is_some());
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));

        // Tab toggles to all dirs and shows the cross-directory record.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        ));
        term.draw(|f| render(f, &app)).unwrap();
        let hist_all = dump(&term);
        assert!(hist_all.contains("history · all dirs"), "{hist_all}");
        assert!(hist_all.contains("[billing]"), "{hist_all}");
        assert!(hist_all.contains("add stripe webhook"), "{hist_all}");
        assert!(hist_all.contains("other-proj"), "{hist_all}");
    }

    #[test]
    fn render_image_thumbnail_strip_layout_modals_overflow_and_kitty_sync() {
        use image::codecs::png::PngEncoder;
        use image::{ColorType, ImageEncoder, Rgba, RgbaImage};

        let make_png = |r, g, b| {
            let img = RgbaImage::from_pixel(32, 24, Rgba([r, g, b, 255]));
            let mut raw = Vec::new();
            PngEncoder::new(&mut raw)
                .write_image(img.as_raw(), 32, 24, ColorType::Rgba8.into())
                .unwrap();
            raw
        };

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        app.image_previews = true;
        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Idle;
        s.set_supports_image(true);
        app.sessions.push(s);
        app.mode = Mode::Insert;

        // No images yet -> thumb_height is 0 and no visible_thumbs.
        assert_eq!(thumb_height(&app), 0);
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        assert!(app.visible_thumbs.borrow().is_empty());

        // Attach two images -> prompt expands by THUMB_STRIP_ROWS and shows #1 / #2.
        for rgb in [(200, 50, 50), (50, 200, 50)] {
            app.handle_clipboard_image(Ok(Some(crate::clipboard::ClipboardImage::Bytes {
                data: make_png(rgb.0, rgb.1, rgb.2),
                mime_type: "image/png".into(),
            })));
        }
        assert_eq!(thumb_height(&app), THUMB_STRIP_ROWS);
        let completed = term.draw(|f| render(f, &app)).unwrap();
        let cur_buf = completed.buffer.clone();
        let screen = dump(&term);
        assert!(screen.contains("2 images"), "{screen}");
        assert!(screen.contains("#1"), "{screen}");
        assert!(screen.contains("#2"), "{screen}");

        let thumbs = app.visible_thumbs.borrow().clone();
        assert_eq!(thumbs.len(), 2);
        assert_eq!(thumbs[0].rows, THUMB_ROWS);
        assert_eq!(thumbs[0].cols, DEFAULT_THUMB_COLS);
        assert_eq!(thumbs[0].y, thumbs[1].y);
        assert!(thumbs[1].x >= thumbs[0].x + thumbs[0].cols + 2);

        // `locate` and `transcript_area` respect the taller input box.
        let area = Rect::new(0, 0, 80, 24);
        let t_area = transcript_area(area, true, 1, 0, THUMB_STRIP_ROWS);
        assert_eq!(
            locate(area, true, 1, 0, THUMB_STRIP_ROWS, thumbs[0].x, thumbs[0].y),
            Region::Input
        );
        assert_eq!(
            locate(area, true, 1, 0, THUMB_STRIP_ROWS, 5, t_area.bottom() - 1),
            Region::Transcript
        );

        // Sync through KittyGraphics in TmuxPassthrough mode emits wrapped APCs.
        let mut gfx = KittyGraphics::new(GraphicsMode::TmuxPassthrough, (8, 16));
        let mut out = Vec::new();
        gfx.sync(
            &mut out,
            &thumbs,
            |id| app.image_by_id(id),
            &app.retained_image_ids(),
            None,
            &cur_buf,
            app.cursor_pos.get(),
        )
        .unwrap();
        let wire = String::from_utf8(out).unwrap();
        assert!(wire.contains("\x1bPtmux;\x1b\x1b_Ga=t,f=100"));
        assert!(wire.contains(&format!("a=p,i={},p=1", thumbs[0].id)));
        assert!(wire.contains(&format!("a=p,i={},p=1", thumbs[1].id)));

        // Backspace invalidates `[Image #2]` -> thumbnail #2 vanishes immediately.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Backspace,
            crossterm::event::KeyModifiers::NONE,
        ));
        term.draw(|f| render(f, &app)).unwrap();
        let after_bs = app.visible_thumbs.borrow().clone();
        assert_eq!(after_bs.len(), 1);
        assert_eq!(after_bs[0].id, thumbs[0].id);

        // Opening a modal or leader popup hides thumbnails; slash popup above input keeps them.
        app.mode = Mode::Help;
        term.draw(|f| render(f, &app)).unwrap();
        assert!(app.visible_thumbs.borrow().is_empty());

        app.mode = Mode::Normal;
        app.leader = true;
        app.leader_hint = true;
        term.draw(|f| render(f, &app)).unwrap();
        assert!(app.visible_thumbs.borrow().is_empty());
        app.leader = false;
        app.leader_hint = false;

        // Narrow terminal with many images displays a `+N` overflow marker and clips cleanly.
        app.mode = Mode::Insert;
        for i in 0..6u8 {
            app.handle_clipboard_image(Ok(Some(crate::clipboard::ClipboardImage::Bytes {
                data: make_png(i * 30, 100, 200),
                mime_type: "image/png".into(),
            })));
        }
        let mut narrow = Terminal::new(TestBackend::new(34, 24)).unwrap();
        narrow.draw(|f| render(f, &app)).unwrap();
        let narrow_screen = dump(&narrow);
        let narrow_thumbs = app.visible_thumbs.borrow().clone();
        assert!(!narrow_thumbs.is_empty());
        assert!(narrow_thumbs.len() < app.active_image_count());
        assert!(narrow_screen.contains('+'), "{narrow_screen}");
        for t in &narrow_thumbs {
            assert!(t.x + t.cols < 34, "thumb overflows narrow terminal: {t:?}");
        }

        // Very short terminal collapses thumbnail strip to preserve transcript rows.
        let mut short = Terminal::new(TestBackend::new(80, 10)).unwrap();
        short.draw(|f| render(f, &app)).unwrap();
        assert!(app.visible_thumbs.borrow().is_empty());
    }

    #[test]
    fn render_left_sidebar_shows_statuses_prs_scopes_clicks_and_auto_hides_narrow() {
        use crate::git_status::{BranchStatus, ChecksState, PrInfo, PrState, ReviewState};
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo-main");
        let other = dir.path().join("repo-other");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let store = crate::store::Store::new(dir.path().join("sessions"));
        let now = crate::store::now_millis();

        store
            .save(
                "100-claude",
                &crate::store::Record {
                    agent: "claude".into(),
                    cwd: cwd.clone(),
                    worktree: None,
                    entries: vec![Entry::User("ship sidebar".into())],
                    model: None,
                    effort: None,
                    mode: None,
                    label: Some("merged-feat".into()),
                    session_id: Some("acp-1".into()),
                    task: None,
                    closed: true,
                    updated_at: Some(now.saturating_sub(120_000)),
                    pr: Some(PrInfo {
                        number: 38,
                        state: PrState::Merged,
                        review: Some(ReviewState::Approved),
                        checks: Some(ChecksState::Passing),
                        url: Some("https://github.com/org/repo/pull/38".into()),
                        title: Some("Ship sidebar".into()),
                    }),
                },
            )
            .unwrap();
        store
            .save(
                "200-codex",
                &crate::store::Record {
                    agent: "codex".into(),
                    cwd: other.clone(),
                    worktree: None,
                    entries: vec![Entry::User("other repo work".into())],
                    model: None,
                    effort: None,
                    mode: None,
                    label: Some("other-task".into()),
                    session_id: None,
                    task: None,
                    closed: true,
                    updated_at: Some(now.saturating_sub(60_000)),
                    pr: None,
                },
            )
            .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(cwd.clone(), dir.path().join("wt"), store, tx);

        let (mut s0, _) = Session::detached(0, find("claude").unwrap());
        s0.key = "300-claude".into();
        s0.label = Some("fix-retry".into());
        s0.status = Status::AwaitingQuestion;
        let (mut s1, _) = Session::detached(1, find("codex").unwrap());
        s1.key = "301-codex".into();
        s1.label = Some("ci-fix".into());
        s1.status = Status::Idle;
        s1.attention = true;
        app.sessions.push(s0);
        app.sessions.push(s1);
        app.selected = 0;
        app.refresh_sidebar_recent();

        let mut statuses = HashMap::new();
        statuses.insert(
            "300-claude".into(),
            BranchStatus {
                branch: Some("mijote/claude-1".into()),
                merged_locally: false,
                dirty: true,
                commits_ahead: 2,
                pr: Some(PrInfo {
                    number: 42,
                    state: PrState::Open,
                    review: Some(ReviewState::Approved),
                    checks: Some(ChecksState::Passing),
                    url: Some("https://github.com/org/repo/pull/42".into()),
                    title: Some("Fix retry".into()),
                }),
            },
        );
        statuses.insert(
            "301-codex".into(),
            BranchStatus {
                branch: Some("mijote/codex-1".into()),
                merged_locally: false,
                dirty: false,
                commits_ahead: 1,
                pr: Some(PrInfo {
                    number: 43,
                    state: PrState::Open,
                    review: None,
                    checks: Some(ChecksState::Failing),
                    url: Some("https://github.com/org/repo/pull/43".into()),
                    title: Some("CI fix".into()),
                }),
            },
        );
        app.apply_branch_statuses(statuses);

        // Wide terminal (120x24) renders the left sidebar with active, recent, PR, and input badges.
        let area = Rect::new(0, 0, 120, 24);
        assert_eq!(locate(area, true, 1, 0, 0, 4, 5), Region::Sidebar);
        assert_eq!(locate(area, true, 1, 0, 0, 40, 5), Region::Transcript);
        assert_eq!(locate(area, false, 1, 0, 0, 4, 5), Region::Transcript);

        let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("sessions"), "{screen}");
        assert!(screen.contains("[repo]"), "{screen}");
        assert!(screen.contains("ACTIVE (2)"), "{screen}");
        assert!(screen.contains("RECENT (1)"), "{screen}");
        assert!(screen.contains("fix-retry"), "{screen}");
        assert!(screen.contains("input!"), "{screen}");
        assert!(screen.contains("#42 ✓"), "{screen}");
        assert!(screen.contains("#43 ✕"), "{screen}");
        assert!(screen.contains("merged-feat"), "{screen}");
        assert!(screen.contains("#38 merged"), "{screen}");
        assert!(!screen.contains("other-task"), "{screen}");
        // Header PR badge registers a clickable OSC 8 link.
        assert!(
            app.visible_links
                .borrow()
                .iter()
                .any(|l| l.url == "https://github.com/org/repo/pull/42"),
            "{:?}",
            app.visible_links.borrow()
        );

        // Clicking the `[repo]` pill switches to `[all]` and reveals `other-task`.
        let scope_hit = app
            .sidebar_hits
            .borrow()
            .iter()
            .find(|h| h.action == SidebarHitAction::ToggleScope)
            .cloned()
            .expect("scope toggle hit");
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: scope_hit.x_start,
                row: scope_hit.y_start,
                modifiers: KeyModifiers::NONE,
            },
            area,
        );
        assert!(app.sidebar_all_repos);
        term.draw(|f| render(f, &app)).unwrap();
        let all_screen = dump(&term);
        assert!(all_screen.contains("[all]"), "{all_screen}");
        assert!(all_screen.contains("other-task"), "{all_screen}");
        assert!(all_screen.contains("repo-other"), "{all_screen}");

        // Clicking an active session card switches to it.
        let s1_hit = app
            .sidebar_hits
            .borrow()
            .iter()
            .find(|h| h.action == SidebarHitAction::Active(1))
            .cloned()
            .expect("active session hit");
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: s1_hit.x_start,
                row: s1_hit.y_start,
                modifiers: KeyModifiers::NONE,
            },
            area,
        );
        assert_eq!(app.selected, 1);

        // Focusing sidebar shows `SIDEBAR` status badge and focused footer hints.
        app.focus_sidebar();
        term.draw(|f| render(f, &app)).unwrap();
        let focused_screen = dump(&term);
        assert!(focused_screen.contains(" SIDEBAR "), "{focused_screen}");
        assert!(focused_screen.contains("⏎ open"), "{focused_screen}");

        // Narrow terminal (< 96 cols) auto-hides the sidebar cleanly.
        let narrow_area = Rect::new(0, 0, 80, 24);
        assert_eq!(sidebar_width(narrow_area, true), 0);
        assert_eq!(locate(narrow_area, true, 1, 0, 0, 4, 5), Region::Transcript);
        let mut narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
        narrow.draw(|f| render(f, &app)).unwrap();
        let narrow_screen = dump(&narrow);
        assert!(!narrow_screen.contains("ACTIVE (2)"), "{narrow_screen}");
    }

    #[test]
    fn subagent_renders_collapsed_pulse_expanded_tree_activity_and_modal_attribution() {
        use crate::agent::acp::{PermissionOption, PermissionRequest};

        let (mut s, _) = Session::detached(0, find("claude").unwrap());
        s.status = Status::Running;
        s.entries.push(Entry::User("investigate".into()));
        s.entries.push(Entry::Subagent {
            session_id: "sub-1".into(),
            title: "Explore".into(),
            description: Some("Scan ACP handlers".into()),
            state: SubagentState::Running,
            entries: vec![
                Entry::User("Inspect acp.rs".into()),
                Entry::Tool {
                    id: "t1".into(),
                    title: "Read src/agent/acp.rs".into(),
                    kind: "read".into(),
                    status: "in_progress".into(),
                    detail: vec![ToolContent::Text("fn parse_update".into())],
                },
                Entry::Agent("Found the update parser.".into()),
                Entry::Subagent {
                    session_id: "grand-1".into(),
                    title: "Helper".into(),
                    description: None,
                    state: SubagentState::Idle {
                        stop_reason: Some("end_turn".into()),
                        error: None,
                        usage: Some(TokenUsage {
                            total_tokens: 2400,
                            input_tokens: 1800,
                            output_tokens: 600,
                            ..Default::default()
                        }),
                    },
                    entries: vec![Entry::Agent("Nested summary.".into())],
                },
            ],
        });

        // Collapsed view shows subagent header + active pulse without full prompt/detail.
        let collapsed = transcript_lines(&s, 90, false)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(collapsed.contains("▸"), "{collapsed}");
        assert!(collapsed.contains("subagent · Explore"), "{collapsed}");
        assert!(collapsed.contains("Scan ACP handlers"), "{collapsed}");
        assert!(collapsed.contains("1 tool · 1 subagent"), "{collapsed}");
        assert!(
            collapsed.contains("Found the update parser."),
            "{collapsed}"
        );
        assert!(!collapsed.contains("prompt: Inspect acp.rs"), "{collapsed}");

        // Activity line mentions active subagent count while running.
        let act = activity_line(&s).unwrap().to_string();
        assert!(act.contains("1 subagent"), "{act}");

        // Idle session with a running background subagent still shows activity.
        s.status = Status::Idle;
        let bg_act = activity_line(&s).unwrap().to_string();
        assert!(bg_act.contains("1 background subagent running"), "{bg_act}");

        // Expanded view reveals prompt, tool + detail, markdown reply, and nested subagent.
        let expanded = transcript_lines(&s, 90, true)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("▾"), "{expanded}");
        assert!(expanded.contains("prompt: Inspect acp.rs"), "{expanded}");
        assert!(expanded.contains("Read src/agent/acp.rs"), "{expanded}");
        assert!(expanded.contains("fn parse_update"), "{expanded}");
        assert!(expanded.contains("subagent · Helper"), "{expanded}");
        assert!(expanded.contains("2.4k tok"), "{expanded}");
        assert!(expanded.contains("Nested summary."), "{expanded}");

        // Permission modal attributes requests coming from a child subagent.
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            PathBuf::from("/work"),
            PathBuf::from("/wt"),
            crate::store::Store::new(tempfile::tempdir().unwrap().keep()),
            tx,
        );
        s.status = Status::AwaitingPermission;
        s.pending = Some(PermissionRequest {
            session_id: Some("sub-1".into()),
            tool_call_id: "t2".into(),
            title: Some("Run cargo test".into()),
            kind: Some("execute".into()),
            options: vec![PermissionOption {
                id: "ok".into(),
                name: "Allow".into(),
                kind: "allow_once".into(),
            }],
            ..Default::default()
        });
        app.sessions.push(s);

        let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let screen = dump(&term);
        assert!(screen.contains("subagent: Explore"), "{screen}");
        assert!(screen.contains("Run cargo test"), "{screen}");
    }
}
