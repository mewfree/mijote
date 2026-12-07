//! Inline image thumbnail rendering via the Kitty Terminal Graphics Protocol.
//!
//! Supports direct Kitty-compatible terminals (Kitty, Ghostty, Rex, WezTerm,
//! Konsole), native Zellij 0.45+ pane graphics, and tmux DCS passthrough
//! (`allow-passthrough on` / `all`).

use std::collections::{HashMap, HashSet};
use std::io::{self, IsTerminal, Write};
use std::process::Command;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::queue;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder, Rgba, RgbaImage};
use ratatui::buffer::Buffer;

use crate::files::ImageAttachment;

/// Number of terminal rows occupied by each pixel thumbnail.
pub const THUMB_ROWS: u16 = 3;
/// Total rows reserved inside the prompt box for the thumbnail strip
/// (1 caption row `#1  #2 ...` + `THUMB_ROWS` pixel rows).
pub const THUMB_STRIP_ROWS: u16 = THUMB_ROWS + 1;
/// Horizontal gap (in terminal columns) between adjacent thumbnails.
pub const THUMB_GAP: u16 = 2;
/// Default thumbnail slot width in terminal columns (for ~1:2 cells).
pub const DEFAULT_THUMB_COLS: u16 = 6;

const DEFAULT_CELL_SIZE: (u16, u16) = (8, 16);
const THUMB_MAX_PX: u32 = 160;
const CHUNK_SIZE: usize = 4096;
const PROBE_IMAGE_ID: u32 = 31;

/// Wire transport used to emit Kitty Graphics Protocol APC commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsMode {
    /// Disabled or unsupported terminal/multiplexer.
    Disabled,
    /// Emit standard APC sequences directly (`\x1b_G...\x1b\\`).
    /// Used for native terminals and Zellij 0.45+.
    Direct,
    /// Wrap each APC sequence in tmux DCS passthrough (`\x1bPtmux;...\x1b\\`)
    /// with doubled ESC bytes.
    TmuxPassthrough,
}

/// Active terminal multiplexer detected from the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Multiplexer {
    None,
    Tmux,
    Zellij,
}

/// A thumbnail slot scheduled on the current screen, in terminal cell coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenThumb {
    /// Process-unique `ImageAttachment::id` (used as Kitty image ID `i=`).
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
}

/// Stateful Kitty graphics thumbnail renderer owned by the TUI event loop.
pub struct KittyGraphics {
    mode: GraphicsMode,
    cell_size: (u16, u16),
    uploaded: HashSet<u32>,
    failed: HashSet<u32>,
    placed: Vec<ScreenThumb>,
}

impl KittyGraphics {
    /// Construct a renderer with an explicit mode and cell pixel dimensions.
    pub fn new(mode: GraphicsMode, cell_size: (u16, u16)) -> Self {
        let cell_size = (cell_size.0.max(1), cell_size.1.max(1));
        Self {
            mode,
            cell_size,
            uploaded: HashSet::new(),
            failed: HashSet::new(),
            placed: Vec::new(),
        }
    }

    /// Probe the terminal (and active multiplexer) for Kitty Graphics Protocol
    /// support. Must be called while raw mode is active (after `ratatui::init`).
    pub fn probe() -> Self {
        let cell_size = query_cell_size();
        let mode = detect_graphics_mode();
        Self::new(mode, cell_size)
    }

    /// True when inline Kitty graphics thumbnails are active.
    pub fn is_enabled(&self) -> bool {
        self.mode != GraphicsMode::Disabled
    }

    /// Visual column width for a square-ish `THUMB_ROWS`-tall thumbnail slot.
    pub fn thumb_cols(&self) -> u16 {
        thumb_cols_for_cell_size(self.cell_size)
    }

    /// Re-query terminal pixel dimensions on resize/font zoom. If cell aspect
    /// ratio changed, clears uploaded thumbnails so they re-encode crisply.
    pub fn refresh_cell_size<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if self.mode == GraphicsMode::Disabled {
            return Ok(());
        }
        let next = query_cell_size();
        if next != self.cell_size {
            self.cell_size = next;
            self.clear_all(out)?;
        }
        Ok(())
    }

    /// Synchronize on-screen Kitty placements with `desired` after a ratatui draw.
    ///
    /// - Uploads each new thumbnail PNG once (`a=t,f=100,t=d,i=<id>,q=2`).
    /// - Leaves untouched thumbnails in place to avoid flicker.
    /// - Deletes placements that disappeared or moved (`a=d,d=i,i=<id>,q=2`).
    /// - Frees terminal image memory (`a=d,d=I,i=<id>,q=2`) for IDs no longer
    ///   present in `retained_ids`.
    #[allow(clippy::too_many_arguments)]
    pub fn sync<'a, W, F>(
        &mut self,
        out: &mut W,
        desired: &[ScreenThumb],
        lookup: F,
        retained_ids: &[u32],
        prev_buf: Option<&Buffer>,
        cur_buf: &Buffer,
        cursor: Option<(u16, u16)>,
    ) -> io::Result<()>
    where
        W: Write,
        F: Fn(u32) -> Option<&'a ImageAttachment>,
    {
        if self.mode == GraphicsMode::Disabled {
            return Ok(());
        }

        let retained: HashSet<u32> = retained_ids.iter().copied().collect();
        let mut stale_ids: Vec<u32> = self
            .uploaded
            .iter()
            .copied()
            .filter(|id| !retained.contains(id))
            .collect();
        stale_ids.sort_unstable();
        self.failed.retain(|id| retained.contains(id));

        let old_by_id: HashMap<u32, ScreenThumb> =
            self.placed.iter().copied().map(|t| (t.id, t)).collect();
        let desired_by_id: HashMap<u32, ScreenThumb> =
            desired.iter().copied().map(|t| (t.id, t)).collect();

        // Placements to remove: no longer desired, moved/resized, or about to be
        // repainted because ratatui modified cells underneath them.
        let mut to_delete: Vec<u32> = Vec::new();
        for old in &self.placed {
            if stale_ids.contains(&old.id) {
                continue;
            }
            match desired_by_id.get(&old.id) {
                None => to_delete.push(old.id),
                Some(new_t) if new_t != old || thumb_cells_changed(*new_t, prev_buf, cur_buf) => {
                    to_delete.push(old.id);
                }
                Some(_) => {}
            }
        }

        let mut to_place: Vec<ScreenThumb> = Vec::new();
        for &thumb in desired {
            if self.failed.contains(&thumb.id) {
                continue;
            }
            let unchanged = old_by_id.get(&thumb.id) == Some(&thumb)
                && !thumb_cells_changed(thumb, prev_buf, cur_buf);
            if !unchanged || !self.uploaded.contains(&thumb.id) {
                to_place.push(thumb);
            }
        }

        if stale_ids.is_empty() && to_delete.is_empty() && to_place.is_empty() {
            return Ok(());
        }

        queue!(out, Hide)?;

        for id in stale_ids {
            write_free_image(out, self.mode, id)?;
            self.uploaded.remove(&id);
        }
        for id in to_delete {
            write_delete_placement(out, self.mode, id)?;
        }

        for thumb in to_place {
            if !self.uploaded.contains(&thumb.id) {
                let Some(att) = lookup(thumb.id) else {
                    continue;
                };
                match encode_thumbnail_png(&att.data, thumb.cols, thumb.rows, self.cell_size) {
                    Some(b64_png) => {
                        write_transmit(out, self.mode, thumb.id, &b64_png)?;
                        self.uploaded.insert(thumb.id);
                    }
                    None => {
                        self.failed.insert(thumb.id);
                        continue;
                    }
                }
            }
            write_place(out, self.mode, thumb)?;
        }

        self.placed = desired
            .iter()
            .copied()
            .filter(|t| self.uploaded.contains(&t.id))
            .collect();

        if let Some((cx, cy)) = cursor {
            queue!(out, MoveTo(cx, cy), Show)?;
        }
        out.flush()
    }

    /// Free every image uploaded during this TUI session (called on exit).
    pub fn clear_all<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if self.mode == GraphicsMode::Disabled || self.uploaded.is_empty() {
            self.placed.clear();
            return Ok(());
        }
        let mut ids: Vec<u32> = self.uploaded.drain().collect();
        ids.sort_unstable();
        for id in ids {
            write_free_image(out, self.mode, id)?;
        }
        self.placed.clear();
        self.failed.clear();
        out.flush()
    }
}

/// Compute a visually square thumbnail column count for `THUMB_ROWS` rows.
pub fn thumb_cols_for_cell_size(cell_size: (u16, u16)) -> u16 {
    let cw = cell_size.0.max(1) as f32;
    let ch = cell_size.1.max(1) as f32;
    let cols = (THUMB_ROWS as f32 * ch / cw).round() as u16;
    cols.clamp(4, 10)
}

fn query_cell_size() -> (u16, u16) {
    if let Ok(ws) = crossterm::terminal::window_size() {
        if ws.width > 0 && ws.height > 0 && ws.columns > 0 && ws.rows > 0 {
            let cw = (ws.width / ws.columns).max(1);
            let ch = (ws.height / ws.rows).max(1);
            return (cw, ch);
        }
    }
    DEFAULT_CELL_SIZE
}

fn detect_multiplexer<F: Fn(&str) -> Option<String>>(env: F) -> Multiplexer {
    let has_tmux = env("TMUX").is_some_and(|v| !v.is_empty());
    let has_zellij = env("ZELLIJ").is_some_and(|v| !v.is_empty())
        || env("ZELLIJ_SESSION_NAME").is_some_and(|v| !v.is_empty());
    match (has_tmux, has_zellij) {
        (true, true) => {
            let term = env("TERM").unwrap_or_default().to_ascii_lowercase();
            if term.starts_with("tmux") || term.starts_with("screen") {
                Multiplexer::Tmux
            } else {
                Multiplexer::Zellij
            }
        }
        (true, false) => Multiplexer::Tmux,
        (false, true) => Multiplexer::Zellij,
        (false, false) => Multiplexer::None,
    }
}

fn detect_graphics_mode() -> GraphicsMode {
    let mux = detect_multiplexer(|k| std::env::var(k).ok());
    if let Ok(override_val) = std::env::var("MIJOTE_IMAGE_PREVIEWS") {
        let v = override_val.trim().to_ascii_lowercase();
        if matches!(v.as_str(), "0" | "false" | "off" | "no") {
            return GraphicsMode::Disabled;
        }
        if matches!(v.as_str(), "1" | "true" | "on" | "yes") {
            return match mux {
                Multiplexer::Tmux => GraphicsMode::TmuxPassthrough,
                Multiplexer::None | Multiplexer::Zellij => GraphicsMode::Direct,
            };
        }
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return GraphicsMode::Disabled;
    }
    match mux {
        Multiplexer::Tmux => {
            if tmux_passthrough_enabled() && tmux_outer_supports_kitty() {
                GraphicsMode::TmuxPassthrough
            } else {
                GraphicsMode::Disabled
            }
        }
        Multiplexer::Zellij | Multiplexer::None => {
            if probe_direct_kitty_graphics() {
                GraphicsMode::Direct
            } else {
                GraphicsMode::Disabled
            }
        }
    }
}

fn tmux_passthrough_enabled() -> bool {
    let pane = std::env::var("TMUX_PANE").ok();
    let mut cmd = Command::new("tmux");
    cmd.args(["show-options", "-pAv"]);
    if let Some(p) = &pane {
        cmd.args(["-t", p]);
    }
    cmd.arg("allow-passthrough");
    if let Ok(out) = cmd.output() {
        if out.status.success() {
            let val = String::from_utf8_lossy(&out.stdout);
            if parse_tmux_passthrough(&val) {
                return true;
            }
            if !val.trim().is_empty() {
                return false;
            }
        }
    }
    // Fallback for older tmux builds without `-pAv` inheritance.
    if let Ok(out) = Command::new("tmux")
        .args(["show-options", "-gv", "allow-passthrough"])
        .output()
    {
        if out.status.success() {
            return parse_tmux_passthrough(&String::from_utf8_lossy(&out.stdout));
        }
    }
    false
}

fn parse_tmux_passthrough(raw: &str) -> bool {
    matches!(raw.trim(), "on" | "all")
}

fn tmux_outer_supports_kitty() -> bool {
    let mut env_map: HashMap<String, String> = HashMap::new();
    for key in [
        "TERM_PROGRAM",
        "KITTY_WINDOW_ID",
        "GHOSTTY_RESOURCES_DIR",
        "WEZTERM_PANE",
        "WEZTERM_EXECUTABLE",
        "KONSOLE_VERSION",
        "LC_TERMINAL",
        "TERM",
    ] {
        if let Ok(val) = std::env::var(key) {
            if !val.is_empty() {
                env_map.insert(key.to_string(), val);
            }
        }
    }
    // Query tmux's session & global environment so reattached clients override
    // stale pane environment variables.
    for args in [
        ["show-environment", "-g"].as_slice(),
        ["show-environment"].as_slice(),
    ] {
        if let Ok(out) = Command::new("tmux").args(args).output() {
            if out.status.success() {
                parse_tmux_env_into(&String::from_utf8_lossy(&out.stdout), &mut env_map);
            }
        }
    }
    let mut client_terms = String::new();
    let mut cmd = Command::new("tmux");
    cmd.arg("display-message");
    if let Ok(p) = std::env::var("TMUX_PANE") {
        cmd.args(["-t", &p]);
    }
    cmd.args(["-p", "#{client_termname}\t#{client_termtype}"]);
    if let Ok(out) = cmd.output() {
        if out.status.success() {
            client_terms = String::from_utf8_lossy(&out.stdout).into_owned();
        }
    }
    outer_terminal_supports_kitty(&env_map, &client_terms)
}

fn parse_tmux_env_into(output: &str, env_map: &mut HashMap<String, String>) {
    for line in output.lines() {
        if let Some(removed) = line.strip_prefix('-') {
            env_map.remove(removed.trim());
        } else if let Some((k, v)) = line.split_once('=') {
            env_map.insert(k.trim().to_string(), v.to_string());
        }
    }
}

fn outer_terminal_supports_kitty(env_map: &HashMap<String, String>, client_terms: &str) -> bool {
    for marker in [
        "KITTY_WINDOW_ID",
        "GHOSTTY_RESOURCES_DIR",
        "WEZTERM_PANE",
        "WEZTERM_EXECUTABLE",
        "KONSOLE_VERSION",
    ] {
        if env_map.get(marker).is_some_and(|v| !v.is_empty()) {
            return true;
        }
    }
    if let Some(tp) = env_map.get("TERM_PROGRAM") {
        let lower = tp.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "kitty" | "ghostty" | "rex" | "wezterm" | "konsole" | "rio"
        ) {
            return true;
        }
    }
    for key in ["LC_TERMINAL", "TERM"] {
        if let Some(v) = env_map.get(key) {
            if term_string_supports_kitty(v) {
                return true;
            }
        }
    }
    term_string_supports_kitty(client_terms)
}

fn term_string_supports_kitty(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    ["kitty", "ghostty", "wezterm", "konsole", "rex"]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Probe direct Kitty Graphics Protocol support (works in native terminals and
/// Zellij 0.45+) using `a=q` followed by a DA1 (`\x1b[c`) sentinel.
#[cfg(unix)]
fn probe_direct_kitty_graphics() -> bool {
    use std::os::unix::io::AsRawFd;
    use std::time::{Duration, Instant};

    let mut out = io::stdout();
    let query = format!("\x1b_Gi={PROBE_IMAGE_ID},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
    if out.write_all(query.as_bytes()).is_err() || out.flush().is_err() {
        return false;
    }

    let fd = io::stdin().as_raw_fd();
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut buf = Vec::with_capacity(128);
    let mut chunk = [0u8; 64];

    while Instant::now() < deadline {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        if rem_ms <= 0 {
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid `pollfd` for 1 descriptor.
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc <= 0 || (pfd.revents & libc::POLLIN) == 0 {
            break;
        }
        // SAFETY: `chunk` is a valid writable byte buffer of length `chunk.len()`.
        let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        if has_da1_response(&buf) {
            break;
        }
    }

    parse_probe_response(&buf)
}

#[cfg(not(unix))]
fn probe_direct_kitty_graphics() -> bool {
    let mut env_map = HashMap::new();
    for key in [
        "TERM_PROGRAM",
        "KITTY_WINDOW_ID",
        "GHOSTTY_RESOURCES_DIR",
        "WEZTERM_PANE",
        "WEZTERM_EXECUTABLE",
        "KONSOLE_VERSION",
        "LC_TERMINAL",
        "TERM",
    ] {
        if let Ok(v) = std::env::var(key) {
            env_map.insert(key.to_string(), v);
        }
    }
    outer_terminal_supports_kitty(&env_map, "")
}

/// True once `buf` contains a complete Primary Device Attributes response (`\x1b[...c`).
fn has_da1_response(buf: &[u8]) -> bool {
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] == 0x1b && buf[i + 1] == b'[' {
            let mut j = i + 2;
            while j < buf.len() && (0x30..=0x3f).contains(&buf[j]) {
                j += 1;
            }
            if j < buf.len() && buf[j] == b'c' {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// True when `buf` contains a Kitty graphics `OK` acknowledgement for `PROBE_IMAGE_ID`.
fn parse_probe_response(buf: &[u8]) -> bool {
    let needle = format!("\x1b_Gi={PROBE_IMAGE_ID};");
    let text = String::from_utf8_lossy(buf);
    let Some(start) = text.find(&needle) else {
        return false;
    };
    let rest = &text[start + needle.len()..];
    let end = rest
        .find("\x1b\\")
        .or_else(|| rest.find('\x07'))
        .unwrap_or(rest.len());
    rest[..end].contains("OK")
}

/// Decode a base64 image attachment, downscale proportionally into a letterboxed
/// RGBA canvas matching the thumbnail cell aspect ratio, and return base64 PNG.
pub fn encode_thumbnail_png(
    b64_data: &str,
    cols: u16,
    rows: u16,
    cell_size: (u16, u16),
) -> Option<String> {
    let raw = crate::clipboard::base64_decode(b64_data)?;
    let img = image::load_from_memory(&raw).ok()?;

    let slot_w = (cols.max(1) as u32) * (cell_size.0.max(1) as u32);
    let slot_h = (rows.max(1) as u32) * (cell_size.1.max(1) as u32);
    let (canvas_w, canvas_h) = if slot_w >= slot_h {
        let h = ((THUMB_MAX_PX as f64) * (slot_h as f64) / (slot_w as f64))
            .round()
            .max(16.0) as u32;
        (THUMB_MAX_PX, h)
    } else {
        let w = ((THUMB_MAX_PX as f64) * (slot_w as f64) / (slot_h as f64))
            .round()
            .max(16.0) as u32;
        (w, THUMB_MAX_PX)
    };

    let inner_w = canvas_w.saturating_sub(2).max(1);
    let inner_h = canvas_h.saturating_sub(2).max(1);
    let resized = img
        .resize(inner_w, inner_h, FilterType::Triangle)
        .to_rgba8();
    let (rw, rh) = resized.dimensions();

    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, Rgba([0, 0, 0, 0]));
    let ox = (canvas_w.saturating_sub(rw)) / 2;
    let oy = (canvas_h.saturating_sub(rh)) / 2;

    for y in 0..rh {
        for x in 0..rw {
            canvas.put_pixel(ox + x, oy + y, *resized.get_pixel(x, y));
        }
    }

    // Subtle 1px translucent border around the fitted image so dark screenshots
    // remain legible on dark terminals and light images on light terminals.
    let border = Rgba([140, 140, 140, 110]);
    let left = ox.saturating_sub(1);
    let top = oy.saturating_sub(1);
    let right = (ox + rw).min(canvas_w - 1);
    let bottom = (oy + rh).min(canvas_h - 1);
    for x in left..=right {
        canvas.put_pixel(x, top, border);
        canvas.put_pixel(x, bottom, border);
    }
    for y in top..=bottom {
        canvas.put_pixel(left, y, border);
        canvas.put_pixel(right, y, border);
    }

    let mut png_bytes = Vec::new();
    let encoder = PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(canvas.as_raw(), canvas_w, canvas_h, ColorType::Rgba8.into())
        .ok()?;
    Some(crate::clipboard::base64(&png_bytes))
}

fn thumb_cells_changed(thumb: ScreenThumb, prev_buf: Option<&Buffer>, cur_buf: &Buffer) -> bool {
    let Some(prev) = prev_buf else {
        return true;
    };
    if prev.area != cur_buf.area {
        return true;
    }
    let x_end = thumb.x.saturating_add(thumb.cols).min(cur_buf.area.right());
    let y_end = thumb
        .y
        .saturating_add(thumb.rows)
        .min(cur_buf.area.bottom());
    for y in thumb.y..y_end {
        for x in thumb.x..x_end {
            if prev[(x, y)] != cur_buf[(x, y)] {
                return true;
            }
        }
    }
    false
}

fn write_apc<W: Write>(
    out: &mut W,
    mode: GraphicsMode,
    control: &str,
    payload: &str,
) -> io::Result<()> {
    match mode {
        GraphicsMode::Disabled => Ok(()),
        GraphicsMode::Direct => {
            if payload.is_empty() {
                write!(out, "\x1b_G{control}\x1b\\")
            } else {
                write!(out, "\x1b_G{control};{payload}\x1b\\")
            }
        }
        GraphicsMode::TmuxPassthrough => {
            if payload.is_empty() {
                write!(out, "\x1bPtmux;\x1b\x1b_G{control}\x1b\x1b\\\x1b\\")
            } else {
                write!(
                    out,
                    "\x1bPtmux;\x1b\x1b_G{control};{payload}\x1b\x1b\\\x1b\\"
                )
            }
        }
    }
}

fn write_transmit<W: Write>(
    out: &mut W,
    mode: GraphicsMode,
    id: u32,
    b64_png: &str,
) -> io::Result<()> {
    if b64_png.len() <= CHUNK_SIZE {
        return write_apc(out, mode, &format!("a=t,f=100,t=d,i={id},q=2"), b64_png);
    }
    let bytes = b64_png.as_bytes();
    let total_chunks = bytes.len().div_ceil(CHUNK_SIZE);
    for (idx, chunk) in bytes.chunks(CHUNK_SIZE).enumerate() {
        let payload = std::str::from_utf8(chunk).unwrap_or("");
        let is_first = idx == 0;
        let is_last = idx + 1 == total_chunks;
        let control = match (is_first, is_last) {
            (true, false) => format!("a=t,f=100,t=d,i={id},q=2,m=1"),
            (false, false) => "m=1".to_string(),
            (false, true) => "m=0".to_string(),
            (true, true) => format!("a=t,f=100,t=d,i={id},q=2"),
        };
        write_apc(out, mode, &control, payload)?;
    }
    Ok(())
}

fn write_place<W: Write>(out: &mut W, mode: GraphicsMode, thumb: ScreenThumb) -> io::Result<()> {
    // Move the pane cursor outside any tmux DCS wrapper so tmux syncs the outer
    // terminal's cursor to the pane's cell before forwarding the placement.
    queue!(out, MoveTo(thumb.x, thumb.y))?;
    write_apc(
        out,
        mode,
        &format!(
            "a=p,i={},p=1,c={},r={},C=1,q=2",
            thumb.id, thumb.cols, thumb.rows
        ),
        "",
    )
}

fn write_delete_placement<W: Write>(out: &mut W, mode: GraphicsMode, id: u32) -> io::Result<()> {
    write_apc(out, mode, &format!("a=d,d=i,i={id},q=2"), "")
}

fn write_free_image<W: Write>(out: &mut W, mode: GraphicsMode, id: u32) -> io::Result<()> {
    write_apc(out, mode, &format!("a=d,d=I,i={id},q=2"), "")
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;

    use super::*;

    fn make_png_attachment(width: u32, height: u32) -> ImageAttachment {
        let img = RgbaImage::from_pixel(width, height, Rgba([220, 80, 40, 255]));
        let mut raw = Vec::new();
        PngEncoder::new(&mut raw)
            .write_image(img.as_raw(), width, height, ColorType::Rgba8.into())
            .unwrap();
        crate::files::load_image_bytes(&raw, Some("image/png"), "test.png".into(), None).unwrap()
    }

    #[test]
    fn detect_multiplexer_handles_direct_tmux_zellij_and_nested() {
        let env_from = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            move |k: &str| map.get(k).cloned()
        };

        assert_eq!(detect_multiplexer(env_from(&[])), Multiplexer::None);
        assert_eq!(
            detect_multiplexer(env_from(&[("TMUX", "/tmp/tmux-501/default,1,0")])),
            Multiplexer::Tmux
        );
        assert_eq!(
            detect_multiplexer(env_from(&[("ZELLIJ", "0")])),
            Multiplexer::Zellij
        );
        assert_eq!(
            detect_multiplexer(env_from(&[("ZELLIJ_SESSION_NAME", "main")])),
            Multiplexer::Zellij
        );
        // Zellij inside tmux (TERM is xterm-256color): Zellij is innermost.
        assert_eq!(
            detect_multiplexer(env_from(&[
                ("TMUX", "/tmp/tmux"),
                ("ZELLIJ", "0"),
                ("TERM", "xterm-256color"),
            ])),
            Multiplexer::Zellij
        );
        // tmux inside Zellij (TERM is tmux-256color): tmux is innermost.
        assert_eq!(
            detect_multiplexer(env_from(&[
                ("TMUX", "/tmp/tmux"),
                ("ZELLIJ", "0"),
                ("TERM", "tmux-256color"),
            ])),
            Multiplexer::Tmux
        );
    }

    #[test]
    fn parse_probe_and_da1_responses() {
        let supported = b"\x1b_Gi=31;OK\x1b\\\x1b[?62;4c";
        assert!(has_da1_response(supported));
        assert!(parse_probe_response(supported));

        let unsupported = b"\x1b[?62;1;2c";
        assert!(has_da1_response(unsupported));
        assert!(!parse_probe_response(unsupported));

        let err_reply = b"\x1b_Gi=31;ENOTSUPPORTED\x1b\\\x1b[?62c";
        assert!(has_da1_response(err_reply));
        assert!(!parse_probe_response(err_reply));

        assert!(!has_da1_response(b"\x1b_Gi=31;OK\x1b\\"));
    }

    #[test]
    fn tmux_passthrough_and_outer_terminal_detection() {
        assert!(parse_tmux_passthrough("on\n"));
        assert!(parse_tmux_passthrough("all\n"));
        assert!(!parse_tmux_passthrough("off\n"));
        assert!(!parse_tmux_passthrough(""));

        let mut env = HashMap::new();
        parse_tmux_env_into(
            "TERM_PROGRAM=ghostty\n-KITTY_WINDOW_ID\nFOO=bar\n",
            &mut env,
        );
        assert!(outer_terminal_supports_kitty(&env, "tmux-256color\t"));

        let empty = HashMap::new();
        assert!(outer_terminal_supports_kitty(&empty, "xterm-kitty\t"));
        assert!(outer_terminal_supports_kitty(&empty, "xterm-ghostty\t"));
        assert!(outer_terminal_supports_kitty(&empty, "\trex"));
        assert!(!outer_terminal_supports_kitty(&empty, "xterm-256color\t"));
    }

    #[test]
    fn write_transmit_chunks_large_payloads_and_wraps_tmux() {
        let payload = "A".repeat(CHUNK_SIZE * 2 + 100);

        let mut direct = Vec::new();
        write_transmit(&mut direct, GraphicsMode::Direct, 101, &payload).unwrap();
        let direct_s = String::from_utf8(direct).unwrap();
        assert!(direct_s.starts_with("\x1b_Ga=t,f=100,t=d,i=101,q=2,m=1;"));
        assert!(direct_s.contains("\x1b\\\x1b_Gm=1;"));
        assert!(direct_s.contains("\x1b\\\x1b_Gm=0;"));
        assert!(direct_s.ends_with("\x1b\\"));

        let mut tmux = Vec::new();
        write_transmit(&mut tmux, GraphicsMode::TmuxPassthrough, 101, "AAAA").unwrap();
        let tmux_s = String::from_utf8(tmux).unwrap();
        assert_eq!(
            tmux_s,
            "\x1bPtmux;\x1b\x1b_Ga=t,f=100,t=d,i=101,q=2;AAAA\x1b\x1b\\\x1b\\"
        );
    }

    #[test]
    fn encode_thumbnail_png_preserves_aspect_ratio_inside_cell_slot() {
        let att = make_png_attachment(320, 80);
        let b64 = encode_thumbnail_png(&att.data, 6, 3, (8, 16)).unwrap();
        let raw = crate::clipboard::base64_decode(&b64).unwrap();
        let decoded = image::load_from_memory(&raw).unwrap();
        // 6*8 = 48, 3*16 = 48 -> square 160x160 canvas.
        assert_eq!(decoded.width(), THUMB_MAX_PX);
        assert_eq!(decoded.height(), THUMB_MAX_PX);
    }

    #[test]
    fn sync_uploads_once_skips_unchanged_and_frees_stale() {
        let att1 = make_png_attachment(64, 64);
        let att2 = make_png_attachment(120, 60);
        let mut gfx = KittyGraphics::new(GraphicsMode::Direct, (8, 16));
        let buf = Buffer::empty(Rect::new(0, 0, 60, 20));

        let t1 = ScreenThumb {
            id: att1.id,
            x: 3,
            y: 15,
            cols: 6,
            rows: 3,
        };
        let lookup = |id| {
            if id == att1.id {
                Some(&att1)
            } else if id == att2.id {
                Some(&att2)
            } else {
                None
            }
        };

        // Frame 1: upload + place att1.
        let mut out = Vec::new();
        gfx.sync(
            &mut out,
            &[t1],
            lookup,
            &[att1.id],
            None,
            &buf,
            Some((10, 14)),
        )
        .unwrap();
        let s1 = String::from_utf8(out).unwrap();
        assert!(s1.contains(&format!("a=t,f=100,t=d,i={},q=2", att1.id)));
        assert!(s1.contains(&format!("a=p,i={},p=1,c=6,r=3,C=1,q=2", att1.id)));

        // Frame 2: identical desired & buffer -> emits nothing.
        let mut out2 = Vec::new();
        gfx.sync(
            &mut out2,
            &[t1],
            lookup,
            &[att1.id],
            Some(&buf),
            &buf,
            Some((11, 14)),
        )
        .unwrap();
        assert!(out2.is_empty());

        // Frame 3: modal opens (desired empty, att1 still retained) -> deletes
        // placement (d=i) without freeing image data (d=I).
        let mut out3 = Vec::new();
        gfx.sync(&mut out3, &[], lookup, &[att1.id], Some(&buf), &buf, None)
            .unwrap();
        let s3 = String::from_utf8(out3).unwrap();
        assert!(s3.contains(&format!("a=d,d=i,i={},q=2", att1.id)));
        assert!(!s3.contains("d=I"));

        // Frame 4: modal closes -> re-places att1 without re-uploading!
        let mut out4 = Vec::new();
        gfx.sync(
            &mut out4,
            &[t1],
            lookup,
            &[att1.id],
            Some(&buf),
            &buf,
            Some((11, 14)),
        )
        .unwrap();
        let s4 = String::from_utf8(out4).unwrap();
        assert!(!s4.contains("a=t,"));
        assert!(s4.contains(&format!("a=p,i={},p=1,c=6,r=3,C=1,q=2", att1.id)));

        // Frame 5: add att2 alongside att1 -> only uploads/places att2.
        let t2 = ScreenThumb {
            id: att2.id,
            x: 11,
            y: 15,
            cols: 6,
            rows: 3,
        };
        let mut out5 = Vec::new();
        gfx.sync(
            &mut out5,
            &[t1, t2],
            lookup,
            &[att1.id, att2.id],
            Some(&buf),
            &buf,
            Some((20, 14)),
        )
        .unwrap();
        let s5 = String::from_utf8(out5).unwrap();
        assert!(!s5.contains(&format!("i={}", att1.id)));
        assert!(s5.contains(&format!("a=t,f=100,t=d,i={},q=2", att2.id)));
        assert!(s5.contains(&format!("a=p,i={},p=1,c=6,r=3,C=1,q=2", att2.id)));

        // Frame 6: prompt submitted (retained empty) -> frees both with d=I.
        let mut out6 = Vec::new();
        gfx.sync(&mut out6, &[], lookup, &[], Some(&buf), &buf, Some((2, 14)))
            .unwrap();
        let s6 = String::from_utf8(out6).unwrap();
        assert!(s6.contains(&format!("a=d,d=I,i={},q=2", att1.id)));
        assert!(s6.contains(&format!("a=d,d=I,i={},q=2", att2.id)));
    }

    #[test]
    fn tmux_place_moves_cursor_outside_dcs_wrapper() {
        let mut out = Vec::new();
        let thumb = ScreenThumb {
            id: 105,
            x: 4,
            y: 12,
            cols: 6,
            rows: 3,
        };
        write_place(&mut out, GraphicsMode::TmuxPassthrough, thumb).unwrap();
        let s = String::from_utf8(out).unwrap();
        // MoveTo(4, 12) is 1-based CSI 13;5H, emitted BEFORE \x1bPtmux;.
        let dcs_idx = s.find("\x1bPtmux;").unwrap();
        let move_idx = s.find("\x1b[13;5H").unwrap();
        assert!(move_idx < dcs_idx, "expected MoveTo before DCS: {s:?}");
        assert!(s.ends_with("\x1b\x1b\\\x1b\\"));
    }
}
