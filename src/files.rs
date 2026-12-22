//! Workspace file listing, fuzzy `@` mention matching, and ACP prompt block expansion.
//! No UI dependencies; used by both `app` (completion) and `session` (prompt dispatch).

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::agent::acp::PromptBlock;

/// Maximum number of files collected for `@` autocomplete.
const MAX_LISTED_FILES: usize = 10_000;
/// Maximum file size (in bytes) to inline as an ACP `resource` when the agent
/// advertises `embeddedContext`; larger or binary files use `resource_link`.
const MAX_EMBED_BYTES: u64 = 64 * 1024;
/// Maximum raw image size (in bytes) accepted for ACP `image` prompt blocks.
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// Monotonic ID generator for attached images (starts above probe ID 31).
static NEXT_IMAGE_ID: AtomicU32 = AtomicU32::new(100);

fn next_image_id() -> u32 {
    loop {
        let id = NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 && id != 31 {
            return id;
        }
    }
}

/// A base64-encoded image ready to attach to an ACP `session/prompt` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAttachment {
    /// Process-unique non-zero ID (used as Kitty graphics image ID).
    pub id: u32,
    /// Base64-encoded image bytes.
    pub data: String,
    /// MIME type (`image/png`, `image/jpeg`, `image/gif`, or `image/webp`).
    pub mime_type: String,
    /// Optional `file://` URI if loaded from a local file on disk.
    pub uri: Option<String>,
    /// Short human label for status notices (filename or `"clipboard"`).
    pub label: String,
    /// Decoded byte length (for display).
    pub byte_len: usize,
}

impl ImageAttachment {
    /// Short format tag (e.g. `"PNG"`, `"JPEG"`).
    pub fn format_label(&self) -> &str {
        match self.mime_type.as_str() {
            "image/png" => "PNG",
            "image/jpeg" => "JPEG",
            "image/gif" => "GIF",
            "image/webp" => "WebP",
            _ => "image",
        }
    }
}

/// Sniff a widely supported LLM image MIME type from magic bytes.
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// True when `path` has a recognized raster image filename extension.
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "heif"
            )
        })
}

/// Human-friendly byte count (e.g. `840 B`, `42 KB`, `1.4 MB`).
pub fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", (bytes + 512) / 1024)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Validate and base64-encode raw image bytes into an `ImageAttachment`.
pub fn load_image_bytes(
    bytes: &[u8],
    mime_hint: Option<&str>,
    label: String,
    uri: Option<String>,
) -> Result<ImageAttachment, String> {
    if bytes.is_empty() {
        return Err("image is empty".to_string());
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image too large ({}, max {})",
            format_byte_size(bytes.len()),
            format_byte_size(MAX_IMAGE_BYTES)
        ));
    }
    let mime = detect_image_mime(bytes)
        .or_else(|| {
            mime_hint
                .filter(|m| matches!(*m, "image/png" | "image/jpeg" | "image/gif" | "image/webp"))
        })
        .ok_or_else(|| "unsupported image format (expected PNG, JPEG, GIF, or WebP)".to_string())?;
    Ok(ImageAttachment {
        id: next_image_id(),
        data: crate::clipboard::base64(bytes),
        mime_type: mime.to_string(),
        uri,
        label,
        byte_len: bytes.len(),
    })
}

/// Read an image file from disk into an `ImageAttachment`, converting macOS
/// formats like TIFF/BMP/HEIC to PNG when `sips` is available.
pub fn load_image_file(path: &Path) -> Result<ImageAttachment, String> {
    let meta = fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a file: {}", path.display()));
    }
    if meta.len() > MAX_IMAGE_BYTES as u64 {
        return Err(format!(
            "image too large ({}, max {})",
            format_byte_size(meta.len() as usize),
            format_byte_size(MAX_IMAGE_BYTES)
        ));
    }
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let label = abs
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();
    let uri = Some(file_uri(&abs));
    let bytes = fs::read(&abs).map_err(|e| format!("cannot read {}: {e}", abs.display()))?;
    if detect_image_mime(&bytes).is_some() {
        return load_image_bytes(&bytes, None, label, uri);
    }
    #[cfg(target_os = "macos")]
    if is_image_path(&abs) {
        if let Some(png) = convert_to_png_macos(&abs) {
            return load_image_bytes(&png, Some("image/png"), label, uri);
        }
    }
    Err(format!(
        "unsupported image format: {}",
        abs.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ))
}

#[cfg(target_os = "macos")]
fn convert_to_png_macos(path: &Path) -> Option<Vec<u8>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "mijote-sips-{}-{nanos}-{seq}.png",
        std::process::id()
    ));
    let status = Command::new("sips")
        .args(["-s", "format", "png"])
        .arg(path)
        .arg("--out")
        .arg(&tmp)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    let bytes = if status.success() {
        fs::read(&tmp).ok()
    } else {
        None
    };
    let _ = fs::remove_file(&tmp);
    bytes
}

/// If a bracketed paste consists exclusively of one or more existing local
/// image file paths (as sent by drag-and-drop or Finder copy-paste), return
/// those resolved paths. Normal text or non-existent paths return `None`.
pub fn parse_pasted_image_paths(text: &str, cwd: &Path) -> Option<Vec<PathBuf>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(single) = resolve_single_image_path(trimmed, cwd) {
        return Some(vec![single]);
    }
    let tokens = split_shell_paths(trimmed);
    if tokens.is_empty() {
        return None;
    }
    let mut paths = Vec::with_capacity(tokens.len());
    for tok in tokens {
        paths.push(resolve_single_image_path(&tok, cwd)?);
    }
    Some(paths)
}

fn resolve_single_image_path(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let unquoted = strip_matching_quotes(raw);
    let decoded = if let Some(uri_path) = decode_file_uri(unquoted) {
        uri_path
    } else {
        unescape_shell_path(unquoted)
    };
    for candidate_str in [decoded.as_str(), unquoted] {
        let expanded = expand_tilde(candidate_str);
        let path = if expanded.is_absolute() {
            expanded
        } else {
            cwd.join(&expanded)
        };
        if is_image_path(&path) && fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            return Some(path);
        }
    }
    None
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')))
    {
        return &s[1..s.len() - 1];
    }
    s
}

fn decode_file_uri(s: &str) -> Option<String> {
    let rest = s.strip_prefix("file://")?;
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path_part.starts_with('/') {
        return None;
    }
    String::from_utf8(percent_decode(path_part)).ok()
}

/// Bytes of `s` with every valid `%XX` escape decoded.
pub fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn unescape_shell_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn expand_tilde(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(s)
}

fn split_shell_paths(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
            }
            Some('"') if c == '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            Some(_) => cur.push(c),
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(c),
            },
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatch {
    pub path: String,
    /// Character indices in `path` that matched the query (for highlighting).
    pub positions: Vec<usize>,
    pub score: i64,
}

/// List workspace files relative to `root` using forward slashes.
/// Prefers `git ls-files` (fast and respects `.gitignore`), falling back to a
/// bounded directory walk outside git repos.
pub fn list_files(root: &Path) -> Vec<String> {
    if let Some(files) = git_list_files(root) {
        return files;
    }
    walk_list_files(root)
}

fn git_list_files(root: &Path) -> Option<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut files: Vec<String> = out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .filter_map(|s| std::str::from_utf8(s).ok())
        .map(str::to_string)
        .collect();
    files.sort();
    files.dedup();
    files.truncate(MAX_LISTED_FILES);
    Some(files)
}

fn walk_list_files(root: &Path) -> Vec<String> {
    const SKIP_DIRS: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        ".hg",
        ".svn",
        "dist",
        "build",
    ];
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if files.len() >= MAX_LISTED_FILES {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            if files.len() >= MAX_LISTED_FILES {
                break;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if name_str.starts_with('.') || SKIP_DIRS.contains(&name_str.as_ref()) {
                    continue;
                }
                stack.push(path);
            } else if ft.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    let s = rel
                        .components()
                        .filter_map(|c| match c {
                            Component::Normal(p) => Some(p.to_string_lossy()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("/");
                    if !s.is_empty() {
                        files.push(s);
                    }
                }
            }
        }
    }
    files.sort();
    files
}

/// Fuzzy-filter `files` against `query`, returning up to `limit` ranked matches.
pub fn fuzzy_filter(files: &[String], query: &str, limit: usize) -> Vec<FileMatch> {
    if limit == 0 {
        return Vec::new();
    }
    let query = query.trim();
    if query.is_empty() {
        return files
            .iter()
            .take(limit)
            .map(|p| FileMatch {
                path: p.clone(),
                positions: Vec::new(),
                score: 0,
            })
            .collect();
    }
    let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let mut scored: Vec<FileMatch> = files
        .iter()
        .filter_map(|path| score_match(path, &needle))
        .collect();
    scored.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
    scored.truncate(limit);
    scored
}

fn score_match(path: &str, needle: &[char]) -> Option<FileMatch> {
    if needle.is_empty() {
        return Some(FileMatch {
            path: path.to_string(),
            positions: Vec::new(),
            score: 0,
        });
    }
    let chars: Vec<char> = path.chars().collect();
    let lowered: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let basename_start = path.rfind('/').map_or(0, |b| path[..=b].chars().count());

    // Try matching starting inside the basename first; if that succeeds it
    // produces a tighter, higher-scoring highlight than scattering across dirs.
    let positions = find_subsequence(&lowered, needle, basename_start)
        .or_else(|| find_subsequence(&lowered, needle, 0))?;

    let mut score: i64 = 0;
    let mut prev: Option<usize> = None;
    let all_in_basename = positions.first().is_some_and(|&p| p >= basename_start);
    if all_in_basename {
        score += 40;
    }
    for &idx in &positions {
        score += 10;
        if idx == 0 || idx == basename_start {
            score += 25;
        } else if matches!(chars[idx - 1], '/' | '_' | '-' | '.') {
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
    // Prefer shorter paths when match quality ties.
    score -= (chars.len() as i64).min(200) / 4;

    Some(FileMatch {
        path: path.to_string(),
        positions,
        score,
    })
}

fn find_subsequence(haystack: &[char], needle: &[char], from: usize) -> Option<Vec<usize>> {
    let mut positions = Vec::with_capacity(needle.len());
    let mut ni = 0;
    for (hi, &ch) in haystack.iter().enumerate().skip(from) {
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

/// If the cursor sits inside an `@query` token on the current line, returns
/// `(at_char_index, query)`.
pub fn active_mention(chars: &[char], cursor: usize) -> Option<(usize, String)> {
    let cursor = cursor.min(chars.len());
    let mut i = cursor;
    while i > 0 {
        let ch = chars[i - 1];
        if ch.is_whitespace() {
            return None;
        }
        if ch == '@' {
            let at = i - 1;
            if at == 0 || chars[at - 1].is_whitespace() {
                let query: String = chars[at + 1..cursor].iter().collect();
                return Some((at, query));
            }
            return None;
        }
        i -= 1;
    }
    None
}

/// Format a completed mention to insert into the prompt editor.
pub fn format_mention(path: &str) -> String {
    if path.chars().any(char::is_whitespace) {
        format!("@\"{path}\" ")
    } else {
        format!("@{path} ")
    }
}

/// Expand `@path` (and `@"path with spaces"`) mentions in `text` into ACP
/// prompt content blocks. Existing files become `Resource` (when `embed` is
/// true and the file is small valid UTF-8) or `ResourceLink`; unknown tokens
/// stay untouched as plain text.
#[cfg(test)]
pub fn expand_mentions(text: &str, cwd: &Path, embed: bool) -> Vec<PromptBlock> {
    expand_mentions_inner(text, cwd, embed, false)
}

/// Expand `@` mentions in `text` and attach explicit `images` into ACP prompt
/// content blocks. Returns `(blocks, omitted_clipboard_images)` where
/// `omitted_clipboard_images` counts clipboard-only images that had no file URI
/// fallback when `supports_image` is `false`.
pub fn expand_prompt(
    text: &str,
    images: &[ImageAttachment],
    cwd: &Path,
    embed_context: bool,
    supports_image: bool,
) -> (Vec<PromptBlock>, usize) {
    let mut blocks = expand_mentions_inner(text, cwd, embed_context, supports_image);
    let mut omitted = 0usize;
    for img in images {
        if supports_image {
            blocks.push(PromptBlock::Image {
                data: img.data.clone(),
                mime_type: img.mime_type.clone(),
                uri: img.uri.clone(),
            });
        } else if let Some(uri) = &img.uri {
            blocks.push(PromptBlock::ResourceLink {
                uri: uri.clone(),
                name: img.label.clone(),
                mime_type: Some(img.mime_type.clone()),
            });
        } else {
            omitted += 1;
        }
    }
    (blocks, omitted)
}

fn expand_mentions_inner(
    text: &str,
    cwd: &Path,
    embed: bool,
    supports_image: bool,
) -> Vec<PromptBlock> {
    let mut blocks: Vec<PromptBlock> = Vec::new();
    let mut text_buf = String::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < text.len() {
        let at_boundary = i == 0
            || text[..i]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        if at_boundary && bytes[i] == b'@' {
            if let Some((raw_path, consumed)) = parse_mention_token(&text[i..]) {
                if let Some((block, extra_tail)) =
                    resolve_mention(raw_path, cwd, embed, supports_image)
                {
                    if !text_buf.is_empty() {
                        blocks.push(PromptBlock::Text(std::mem::take(&mut text_buf)));
                    }
                    blocks.push(block);
                    text_buf.push_str(extra_tail);
                    i += consumed;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        text_buf.push(ch);
        i += ch.len_utf8();
    }

    if !text_buf.is_empty() || blocks.is_empty() {
        blocks.push(PromptBlock::Text(text_buf));
    }
    blocks
}

/// Parse `@"path with spaces"` or `@path` at the start of `s`.
/// Returns `(candidate_path, bytes_consumed)`.
fn parse_mention_token(s: &str) -> Option<(&str, usize)> {
    let rest = s.strip_prefix('@')?;
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"')?;
        let path = &after_quote[..end];
        if path.is_empty() {
            return None;
        }
        // `@` + `"` + path + `"`
        return Some((path, 2 + end + 1));
    }
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some((&rest[..end], 1 + end))
}

fn resolve_mention<'a>(
    raw: &'a str,
    cwd: &Path,
    embed: bool,
    supports_image: bool,
) -> Option<(PromptBlock, &'a str)> {
    // Try exact path first; if absent, strip trailing sentence punctuation
    // (e.g. `look at @src/main.rs.`).
    let mut split = raw.len();
    loop {
        let candidate = &raw[..split];
        if !candidate.is_empty() {
            if let Some(block) = build_file_block(candidate, cwd, embed, supports_image) {
                return Some((block, &raw[split..]));
            }
        }
        let last = candidate.chars().next_back()?;
        if matches!(last, '.' | ',' | ';' | ':' | ')' | ']' | '!' | '?') {
            split -= last.len_utf8();
        } else {
            return None;
        }
    }
}

fn build_file_block(
    rel: &str,
    cwd: &Path,
    embed: bool,
    supports_image: bool,
) -> Option<PromptBlock> {
    let joined = cwd.join(rel);
    let meta = fs::metadata(&joined).ok()?;
    if !meta.is_file() {
        return None;
    }
    let abs = fs::canonicalize(&joined).unwrap_or(joined);
    if supports_image && is_image_path(&abs) && meta.len() <= MAX_IMAGE_BYTES as u64 {
        if let Ok(img) = load_image_file(&abs) {
            return Some(PromptBlock::Image {
                data: img.data,
                mime_type: img.mime_type,
                uri: img.uri,
            });
        }
    }
    let uri = file_uri(&abs);
    let mime_type = guess_mime(rel).map(str::to_string);
    if embed && meta.len() <= MAX_EMBED_BYTES {
        if let Ok(content) = fs::read_to_string(&abs) {
            return Some(PromptBlock::Resource {
                uri,
                text: content,
                mime_type,
            });
        }
    }
    Some(PromptBlock::ResourceLink {
        uri,
        name: rel.to_string(),
        mime_type,
    })
}

/// Encode a filesystem path as a `file://` URI, percent-encoding reserved bytes.
pub fn file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::from("file://");
    if !raw.starts_with('/') {
        out.push('/');
    }
    for &b in raw.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn guess_mime(path: &str) -> Option<&'static str> {
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => "text/x-rust",
        "ts" | "tsx" => "text/typescript",
        "js" | "jsx" | "mjs" | "cjs" => "text/javascript",
        "py" => "text/x-python",
        "go" => "text/x-go",
        "c" | "h" => "text/x-c",
        "cpp" | "cc" | "hpp" => "text/x-c++",
        "java" => "text/x-java",
        "json" => "application/json",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "md" | "markdown" => "text/markdown",
        "org" | "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "sh" | "bash" | "zsh" => "text/x-shellscript",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "heic" | "heif" => "image/heic",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_mention_detects_at_token_at_cursor() {
        let buf: Vec<char> = "check @src/ma".chars().collect();
        assert_eq!(active_mention(&buf, buf.len()), Some((6, "src/ma".into())));

        let buf: Vec<char> = "@".chars().collect();
        assert_eq!(active_mention(&buf, 1), Some((0, String::new())));

        // Email-like `@` inside a word must not trigger.
        let buf: Vec<char> = "foo@bar".chars().collect();
        assert_eq!(active_mention(&buf, buf.len()), None);

        // Space after mention closes it.
        let buf: Vec<char> = "@src/main.rs ".chars().collect();
        assert_eq!(active_mention(&buf, buf.len()), None);
    }

    #[test]
    fn fuzzy_filter_prefers_basename_and_exact_prefix() {
        let files: Vec<String> = vec![
            "docs/main_guide.md".into(),
            "src/ui/markdown.rs".into(),
            "src/main.rs".into(),
            "Cargo.toml".into(),
        ];
        let m = fuzzy_filter(&files, "main", 10);
        assert_eq!(m[0].path, "src/main.rs");
        assert!(m.iter().any(|x| x.path == "docs/main_guide.md"));
        assert!(!m.iter().any(|x| x.path == "Cargo.toml"));

        let m = fuzzy_filter(&files, "md", 10);
        assert!(m.iter().any(|x| x.path == "src/ui/markdown.rs"));
    }

    #[test]
    fn expand_mentions_resolves_resource_and_resource_link_and_keeps_punctuation() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.path().join("my file.txt"), "hello\n").unwrap();

        // Embedded context on: small UTF-8 files become `Resource`, trailing `.` stays text.
        let blocks = expand_mentions(
            "Explain @src/main.rs. Also @\"my file.txt\" and @missing.rs",
            dir.path(),
            true,
        );
        assert_eq!(blocks.len(), 5);
        assert_eq!(blocks[0], PromptBlock::Text("Explain ".into()));
        match &blocks[1] {
            PromptBlock::Resource {
                uri,
                text,
                mime_type,
            } => {
                assert!(uri.ends_with("/src/main.rs"), "{uri}");
                assert_eq!(text, "fn main() {}\n");
                assert_eq!(mime_type.as_deref(), Some("text/x-rust"));
            }
            other => panic!("expected Resource, got {other:?}"),
        }
        assert_eq!(blocks[2], PromptBlock::Text(". Also ".into()));
        match &blocks[3] {
            PromptBlock::Resource { uri, text, .. } => {
                assert!(uri.ends_with("/my%20file.txt"), "{uri}");
                assert_eq!(text, "hello\n");
            }
            other => panic!("expected Resource, got {other:?}"),
        }
        assert_eq!(blocks[4], PromptBlock::Text(" and @missing.rs".into()));

        // Embedded context off: uses `ResourceLink`.
        let blocks = expand_mentions("See @src/main.rs", dir.path(), false);
        assert_eq!(blocks.len(), 2);
        match &blocks[1] {
            PromptBlock::ResourceLink {
                uri,
                name,
                mime_type,
            } => {
                assert!(uri.ends_with("/src/main.rs"), "{uri}");
                assert_eq!(name, "src/main.rs");
                assert_eq!(mime_type.as_deref(), Some("text/x-rust"));
            }
            other => panic!("expected ResourceLink, got {other:?}"),
        }
    }

    #[test]
    fn list_files_works_in_plain_directory_and_skips_ignored_dirs() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), "").unwrap();
        fs::write(dir.path().join("target/out.bin"), "").unwrap();

        let files = list_files(dir.path());
        assert_eq!(files, vec!["src/lib.rs"]);
    }

    #[test]
    fn detect_image_mime_and_load_image_bytes_validate_formats() {
        let png = b"\x89PNG\r\n\x1a\nfake-png-body";
        assert_eq!(detect_image_mime(png), Some("image/png"));
        let jpg = b"\xFF\xD8\xFF\xE0fake-jpg";
        assert_eq!(detect_image_mime(jpg), Some("image/jpeg"));
        let gif = b"GIF89a\x01\x00";
        assert_eq!(detect_image_mime(gif), Some("image/gif"));
        let webp = b"RIFF\x00\x00\x00\x00WEBPbody";
        assert_eq!(detect_image_mime(webp), Some("image/webp"));
        assert_eq!(detect_image_mime(b"plain text"), None);

        let att = load_image_bytes(png, None, "clipboard".into(), None).unwrap();
        assert_eq!(att.mime_type, "image/png");
        assert_eq!(att.format_label(), "PNG");
        assert_eq!(att.byte_len, png.len());
        assert_eq!(att.data, crate::clipboard::base64(png));
        assert!(load_image_bytes(b"", None, "clipboard".into(), None).is_err());
        assert!(load_image_bytes(b"not an image", None, "clipboard".into(), None).is_err());
    }

    #[test]
    fn parse_pasted_image_paths_handles_quotes_escapes_file_uris_and_multiple_files() {
        let dir = tempfile::tempdir().unwrap();
        let png = b"\x89PNG\r\n\x1a\n1234";
        let shot = dir.path().join("My Shot.png");
        let second = dir.path().join("second.jpg");
        let text_file = dir.path().join("notes.txt");
        fs::write(&shot, png).unwrap();
        fs::write(&second, b"\xFF\xD8\xFF\xE0abcd").unwrap();
        fs::write(&text_file, "hello").unwrap();

        // Single path with backslash-escaped space (Terminal.app / iTerm2).
        let escaped = shot.to_string_lossy().replace(' ', "\\ ");
        assert_eq!(
            parse_pasted_image_paths(&escaped, dir.path()),
            Some(vec![shot.clone()])
        );

        // Single-quoted path (Ghostty / shell drag-and-drop).
        let single_quoted = format!("'{}'", shot.display());
        assert_eq!(
            parse_pasted_image_paths(&single_quoted, dir.path()),
            Some(vec![shot.clone()])
        );

        // Unescaped single path with spaces.
        assert_eq!(
            parse_pasted_image_paths(&shot.to_string_lossy(), dir.path()),
            Some(vec![shot.clone()])
        );

        // file:// URI with percent-encoded space.
        let uri = file_uri(&shot);
        assert_eq!(
            parse_pasted_image_paths(&uri, dir.path()),
            Some(vec![shot.clone()])
        );

        // Multiple dropped image paths.
        let multi = format!("'{}' {}", shot.display(), second.display());
        assert_eq!(
            parse_pasted_image_paths(&multi, dir.path()),
            Some(vec![shot.clone(), second.clone()])
        );

        // Non-image files and prose mentioning paths must not trigger image paste.
        assert_eq!(
            parse_pasted_image_paths(&text_file.to_string_lossy(), dir.path()),
            None
        );
        assert_eq!(
            parse_pasted_image_paths(&format!("please inspect {}", second.display()), dir.path()),
            None
        );
        assert_eq!(
            parse_pasted_image_paths("/no/such/file.png", dir.path()),
            None
        );
    }

    #[test]
    fn expand_prompt_emits_image_blocks_and_respects_capability_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let png = b"\x89PNG\r\n\x1a\n1234";
        let shot_path = dir.path().join("shot.png");
        fs::write(&shot_path, png).unwrap();

        let clip = load_image_bytes(png, None, "clipboard".into(), None).unwrap();
        let file_img = load_image_file(&shot_path).unwrap();

        // Agent supports images: both @-mentioned image and attached images emit PromptBlock::Image.
        let (blocks, omitted) = expand_prompt(
            "check @shot.png and [Image #1]",
            std::slice::from_ref(&clip),
            dir.path(),
            true,
            true,
        );
        assert_eq!(omitted, 0);
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0], PromptBlock::Text("check ".into()));
        assert!(matches!(
            &blocks[1],
            PromptBlock::Image { mime_type, uri: Some(_), .. } if mime_type == "image/png"
        ));
        assert_eq!(blocks[2], PromptBlock::Text(" and [Image #1]".into()));
        assert!(matches!(
            &blocks[3],
            PromptBlock::Image { mime_type, uri: None, .. } if mime_type == "image/png"
        ));

        // Agent lacks image capability: file-backed image becomes ResourceLink, clipboard image is counted omitted.
        let (blocks, omitted) = expand_prompt(
            "check [Image #1] [Image #2]",
            &[file_img, clip],
            dir.path(),
            true,
            false,
        );
        assert_eq!(omitted, 1);
        assert_eq!(blocks.len(), 2);
        assert!(matches!(
            &blocks[1],
            PromptBlock::ResourceLink { name, mime_type, .. }
                if name == "shot.png" && mime_type.as_deref() == Some("image/png")
        ));
    }
}
