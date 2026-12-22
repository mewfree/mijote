//! On-disk session records: one JSON file per session under the data dir, so
//! transcripts and ACP session ids survive a restart. Never imports from `ui`
//! or `app`.
//!
//! When an agent advertises `session/resume` or `session/load`, restoring a
//! record reconnects to the saved ACP `session_id`; otherwise a fresh agent is
//! started behind the saved transcript.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::git_status::PrInfo;
use crate::session::Entry;
use crate::worktree::Worktree;

fn default_true() -> bool {
    true
}

/// Persisted UI preferences stored outside `*.json` session records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiPrefs {
    /// Whether the left session sidebar is visible (defaults to `true`).
    #[serde(default = "default_true")]
    pub sidebar_visible: bool,
    /// Whether the sidebar shows sessions across all repositories (`true`) or
    /// only the current repository/directory (`false`).
    #[serde(default)]
    pub sidebar_all_repos: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            sidebar_visible: true,
            sidebar_all_repos: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// Agent id (see `agent::KNOWN`).
    pub agent: String,
    /// Directory mijote was started in; records are only restored there.
    pub cwd: PathBuf,
    pub worktree: Option<Worktree>,
    pub entries: Vec<Entry>,
    /// Model id the user last had selected, re-applied on restore.
    #[serde(default)]
    pub model: Option<String>,
    /// Effort level id the user last had selected, re-applied on restore.
    #[serde(default)]
    pub effort: Option<String>,
    /// Session mode id the user last had selected, re-applied on restore.
    #[serde(default)]
    pub mode: Option<String>,
    /// Optional user-assigned session label, restored across `--resume`.
    #[serde(default)]
    pub label: Option<String>,
    /// ACP session id returned by `session/new`, used to resume live agent
    /// context via `session/resume` or `session/load` when supported.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Optional task name grouping related sessions together.
    #[serde(default)]
    pub task: Option<String>,
    /// Whether the user explicitly closed this session (archived in the
    /// history browser).
    #[serde(default)]
    pub closed: bool,
    /// Last-saved unix timestamp in milliseconds (used to sort history).
    #[serde(default)]
    pub updated_at: Option<u64>,
    /// Last-known GitHub PR associated with this session's branch.
    #[serde(default)]
    pub pr: Option<PrInfo>,
}

impl Record {
    /// Sort timestamp in milliseconds: `updated_at` when recorded, falling
    /// back to the leading `<unix millis>` prefix of `key`.
    pub fn effective_updated_at(&self, key: &str) -> u128 {
        self.updated_at
            .map(u128::from)
            .or_else(|| key_millis(key))
            .unwrap_or(0)
    }
}

/// Current unix timestamp in milliseconds.
pub fn now_millis() -> u64 {
    u64::try_from(unix_millis()).unwrap_or(u64::MAX)
}

/// Maximum number of submitted prompts kept in persistent history.
pub const HISTORY_LIMIT: usize = 500;

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    /// Parsed records by key, so listing sessions only reads changed files.
    cache: Arc<Mutex<HashMap<String, CachedRecord>>>,
}

#[derive(Debug)]
struct CachedRecord {
    modified: SystemTime,
    len: u64,
    record: Arc<Record>,
}

/// A fresh, sortable record key: `<unix millis>-<agent>`.
pub fn new_key(agent: &str) -> String {
    format!("{}-{agent}", unix_millis())
}

/// A fresh, sortable record key guaranteed to differ from `previous` even when
/// called within the same millisecond.
pub fn next_key(agent: &str, previous: &str) -> String {
    let now = unix_millis();
    let candidate = format!("{now}-{agent}");
    if candidate != previous {
        return candidate;
    }
    let prev_ts = key_millis(previous).unwrap_or(0);
    format!("{}-{agent}", prev_ts.max(now).saturating_add(1))
}

/// Key ordering for `<unix millis>-<agent>` keys: compares the leading numeric
/// timestamp when present, falling back to lexicographic order.
fn key_order(key: &str) -> (Option<u128>, &str) {
    (key_millis(key), key)
}

/// Canonical identifier for the project containing `cwd`: the main git
/// repository root (shared across subdirectories and linked worktrees), or
/// the canonicalized `cwd` when outside a git repository.
pub fn project_root(cwd: &Path) -> PathBuf {
    if let Some(root) = git_repo_root(cwd) {
        return root;
    }
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.components().collect())
}

fn git_repo_root(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let common = cwd.join(raw);
    let canonical = std::fs::canonicalize(&common).unwrap_or(common);
    if canonical.file_name().is_some_and(|n| n == ".git") {
        if let Some(parent) = canonical.parent() {
            return Some(parent.to_path_buf());
        }
    }
    Some(canonical)
}

fn project_slug(project: &Path) -> String {
    let raw = project
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "project".to_string()
    } else {
        trimmed.chars().take(32).collect()
    }
}

/// Deterministic 64-bit FNV-1a hash (stable across Rust versions and runs).
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Write atomically (temp file + rename), creating the parent directory, so a
/// crash never leaves a half-written file.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// Read a session record; `None` when missing, unreadable, or corrupt.
fn read_record(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Leading `<unix millis>` of a record key.
fn key_millis(key: &str) -> Option<u128> {
    key.split_once('-')?.0.parse().ok()
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            cache: Arc::default(),
        }
    }

    fn cache(&self) -> MutexGuard<'_, HashMap<String, CachedRecord>> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    fn last_agent_path(&self) -> PathBuf {
        self.dir.join("last-agent")
    }

    fn ui_prefs_path(&self) -> PathBuf {
        self.dir.join("prefs").join("ui.json")
    }

    fn history_path(&self, project: &Path) -> PathBuf {
        let slug = project_slug(project);
        let hash = fnv1a_64(project.as_os_str().as_encoded_bytes());
        self.dir
            .join("history")
            .join(format!("{slug}-{hash:016x}.json"))
    }

    /// Write one session record.
    pub fn save(&self, key: &str, record: &Record) -> std::io::Result<()> {
        let result = write_atomic(&self.path(key), &serde_json::to_vec_pretty(record)?);
        // Two saves can share a timestamp and length, so never trust those here.
        self.cache().remove(key);
        result
    }

    pub fn remove(&self, key: &str) {
        let _ = std::fs::remove_file(self.path(key));
    }

    /// Clear the saved worktree metadata on an existing record (e.g. after the
    /// user deletes the worktree on exit) while keeping the transcript.
    pub fn clear_worktree(&self, key: &str) {
        let Some(mut rec) = read_record(&self.path(key)) else {
            return;
        };
        if rec.worktree.take().is_some() {
            let _ = self.save(key, &rec);
        }
    }

    /// Update the cached GitHub PR metadata on an existing record without
    /// changing its `updated_at` timestamp.
    pub fn update_pr(&self, key: &str, pr: &PrInfo) {
        let Some(mut rec) = read_record(&self.path(key)) else {
            return;
        };
        if rec.pr.as_ref() != Some(pr) {
            rec.pr = Some(pr.clone());
            let _ = self.save(key, &rec);
        }
    }

    /// Persist UI preferences atomically under `prefs/ui.json`.
    pub fn save_ui_prefs(&self, prefs: &UiPrefs) -> std::io::Result<()> {
        write_atomic(&self.ui_prefs_path(), &serde_json::to_vec_pretty(prefs)?)
    }

    /// Load persisted UI preferences, falling back to `UiPrefs::default()` when
    /// absent or corrupt.
    pub fn load_ui_prefs(&self) -> UiPrefs {
        let Ok(bytes) = std::fs::read(self.ui_prefs_path()) else {
            return UiPrefs::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    /// Record the agent id used in the most recent conversation.
    pub fn save_last_agent(&self, agent: &str) -> std::io::Result<()> {
        write_atomic(&self.last_agent_path(), agent.as_bytes())
    }

    /// Agent id from the most recent conversation: the explicitly recorded
    /// last agent, or (if none is recorded yet) the newest saved session record
    /// across all directories.
    pub fn last_agent(&self) -> Option<String> {
        if let Ok(raw) = std::fs::read_to_string(self.last_agent_path()) {
            let id = raw.trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
        // Keys sort by creation time, so only the newest readable record is parsed.
        let mut files = self.record_files();
        files.sort_by(|(a, _), (b, _)| key_order(b).cmp(&key_order(a)));
        files
            .iter()
            .find_map(|(_, path)| read_record(path))
            .map(|rec| rec.agent)
    }

    /// Persist submitted prompt history for `project` atomically, keeping at
    /// most `HISTORY_LIMIT` most recent entries. Stored under `history/` so
    /// concurrent instances in different projects never overwrite each other
    /// and top-level session loading ignores them.
    pub fn save_history(&self, project: &Path, entries: &[String]) -> std::io::Result<()> {
        let start = entries.len().saturating_sub(HISTORY_LIMIT);
        write_atomic(
            &self.history_path(project),
            &serde_json::to_vec(&entries[start..])?,
        )
    }

    /// Load persisted prompt history for `project`, oldest first. Missing or
    /// corrupt files return an empty list.
    pub fn load_history(&self, project: &Path) -> Vec<String> {
        let Ok(bytes) = std::fs::read(self.history_path(project)) else {
            return Vec::new();
        };
        let Ok(mut entries) = serde_json::from_slice::<Vec<String>>(&bytes) else {
            return Vec::new();
        };
        entries.retain(|s| !s.trim().is_empty());
        if entries.len() > HISTORY_LIMIT {
            let excess = entries.len() - HISTORY_LIMIT;
            entries.drain(..excess);
        }
        entries
    }

    /// `(key, path)` of every record file, in no particular order.
    fn record_files(&self) -> Vec<(String, PathBuf)> {
        let Ok(dir) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|e| {
                let path = e.path();
                if path.extension()? != "json" {
                    return None;
                }
                let key = path.file_stem()?.to_string_lossy().into_owned();
                Some((key, path))
            })
            .collect()
    }

    /// Valid session records saved for `cwd` (both open and closed), sorted
    /// newest first by last-updated timestamp. Unreadable or corrupt files are
    /// skipped rather than blocking startup.
    pub fn load(&self, cwd: &Path) -> Vec<(String, Arc<Record>)> {
        self.load_all()
            .into_iter()
            .filter(|(_, record)| record.cwd == cwd)
            .collect()
    }

    /// All valid session records across every directory (both open and closed),
    /// sorted newest first by last-updated timestamp.
    pub fn load_all(&self) -> Vec<(String, Arc<Record>)> {
        let mut cache = self.cache();
        let mut fresh = HashMap::new();
        for (key, path) in self.record_files() {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let (len, modified) = (meta.len(), meta.modified().unwrap_or(UNIX_EPOCH));
            let cached = cache
                .remove(&key)
                .filter(|c| c.len == len && c.modified == modified);
            let Some(record) = cached
                .map(|c| c.record)
                .or_else(|| read_record(&path).map(Arc::new))
            else {
                continue;
            };
            fresh.insert(
                key,
                CachedRecord {
                    modified,
                    len,
                    record,
                },
            );
        }
        // Replacing the map also forgets records whose files are gone.
        *cache = fresh;
        let mut out: Vec<(String, Arc<Record>)> = cache
            .iter()
            .map(|(key, c)| (key.clone(), Arc::clone(&c.record)))
            .collect();
        drop(cache);
        out.sort_by(|a, b| {
            let ta = a.1.effective_updated_at(&a.0);
            let tb = b.1.effective_updated_at(&b.0);
            tb.cmp(&ta).then_with(|| b.0.cmp(&a.0))
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_all_reuses_unchanged_records_and_sees_every_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        store.save("1-claude", &record("/a")).unwrap();
        store.save("2-claude", &record("/b")).unwrap();
        let find = |key: &str| {
            let all = store.load_all();
            all.into_iter().find(|(k, _)| k == key).map(|(_, r)| r)
        };
        let first = find("1-claude").unwrap();
        assert!(Arc::ptr_eq(&first, &find("1-claude").unwrap()));

        // Our own save, even with an identical length, is picked up.
        store.save("1-claude", &record("/c")).unwrap();
        assert_eq!(find("1-claude").unwrap().cwd, Path::new("/c"));

        // So are another process's write, corruption, and removal.
        let other = Store::new(dir.path().to_path_buf());
        other.save("2-claude", &record("/longer")).unwrap();
        assert_eq!(find("2-claude").unwrap().cwd, Path::new("/longer"));
        std::fs::write(dir.path().join("2-claude.json"), "{").unwrap();
        assert!(find("2-claude").is_none());
        store.remove("1-claude");
        assert!(store.load_all().is_empty());
    }

    fn record(cwd: &str) -> Record {
        Record {
            agent: "claude".into(),
            cwd: PathBuf::from(cwd),
            worktree: None,
            entries: vec![Entry::User("hi".into()), Entry::Agent("hello".into())],
            model: None,
            effort: None,
            mode: None,
            label: None,
            session_id: None,
            task: None,
            closed: false,
            updated_at: None,
            pr: None,
        }
    }

    #[test]
    fn save_load_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        store.save("1-claude", &record("/p")).unwrap();
        store.save("2-claude", &record("/other")).unwrap();

        let loaded = store.load(Path::new("/p"));
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, "1-claude");
        assert_eq!(loaded[0].1.entries, record("/p").entries);

        store.remove("1-claude");
        assert!(store.load(Path::new("/p")).is_empty());
    }

    #[test]
    fn corrupt_and_missing_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        assert!(store.load(Path::new("/p")).is_empty());
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        std::fs::write(dir.path().join("sessions/bad.json"), "{nope").unwrap();
        store.save("1-claude", &record("/p")).unwrap();
        assert_eq!(store.load(Path::new("/p")).len(), 1);
    }

    #[test]
    fn last_agent_prefers_explicit_and_falls_back_to_newest_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        assert_eq!(store.last_agent(), None);

        let mut antigravity = record("/other");
        antigravity.agent = "antigravity".into();
        store.save("2-claude", &record("/p")).unwrap();
        store.save("10-antigravity", &antigravity).unwrap();
        assert_eq!(store.last_agent().as_deref(), Some("antigravity"));

        // Explicit last-agent takes precedence and survives removing records.
        store.save_last_agent("codex").unwrap();
        assert_eq!(store.last_agent().as_deref(), Some("codex"));
        store.remove("10-antigravity");
        assert_eq!(store.last_agent().as_deref(), Some("codex"));
        // The last-agent file must not interfere with loading session records.
        assert_eq!(store.load(Path::new("/p")).len(), 1);
    }

    #[test]
    fn label_persists_and_old_records_without_label_deserialize() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));

        let mut labeled = record("/p");
        labeled.label = Some("fix-retry".into());
        labeled.effort = Some("high".into());
        labeled.mode = Some("acceptEdits".into());
        store.save("1-claude", &labeled).unwrap();

        // Simulate an older on-disk JSON record that lacks `label`, `effort`, and `mode`.
        let legacy_json = r#"{
            "agent": "codex",
            "cwd": "/p",
            "worktree": null,
            "entries": [{ "User": "old" }],
            "model": null
        }"#;
        std::fs::write(dir.path().join("sessions/2-codex.json"), legacy_json).unwrap();

        let loaded = store.load(Path::new("/p"));
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].0, "2-codex");
        assert_eq!(loaded[0].1.label, None);
        assert_eq!(loaded[0].1.effort, None);
        assert_eq!(loaded[0].1.mode, None);
        assert_eq!(loaded[1].0, "1-claude");
        assert_eq!(loaded[1].1.label.as_deref(), Some("fix-retry"));
        assert_eq!(loaded[1].1.effort.as_deref(), Some("high"));
        assert_eq!(loaded[1].1.mode.as_deref(), Some("acceptEdits"));
    }

    #[test]
    fn prompt_history_is_scoped_by_project_caps_and_ignores_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let proj_a = Path::new("/work/a/app");
        let proj_b = Path::new("/work/b/app");
        assert!(store.load_history(proj_a).is_empty());

        // An old global prompt-history file is ignored so prompts never leak across projects.
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        std::fs::write(
            dir.path().join("sessions/prompt-history"),
            r#"["legacy global"]"#,
        )
        .unwrap();
        assert!(store.load_history(proj_a).is_empty());

        // Two projects with the same directory name stay isolated.
        let prompts_a = vec!["first".to_string(), "multi\nline".to_string()];
        let prompts_b = vec!["other repo".to_string()];
        store.save_history(proj_a, &prompts_a).unwrap();
        store.save_history(proj_b, &prompts_b).unwrap();
        assert_eq!(store.load_history(proj_a), prompts_a);
        assert_eq!(store.load_history(proj_b), prompts_b);

        // Must not interfere with session records or last_agent.
        assert!(store.load(proj_a).is_empty());
        assert_eq!(store.last_agent(), None);

        // Caps at HISTORY_LIMIT, keeping the newest entries.
        let many: Vec<String> = (0..(HISTORY_LIMIT + 10)).map(|i| format!("p{i}")).collect();
        store.save_history(proj_a, &many).unwrap();
        let loaded = store.load_history(proj_a);
        assert_eq!(loaded.len(), HISTORY_LIMIT);
        assert_eq!(loaded.first().map(String::as_str), Some("p10"));
        assert_eq!(
            loaded.last().map(String::as_str),
            Some(format!("p{}", HISTORY_LIMIT + 9).as_str())
        );

        // Corrupt history file returns empty instead of failing.
        std::fs::write(store.history_path(proj_a), "{bad").unwrap();
        assert!(store.load_history(proj_a).is_empty());
        assert_eq!(store.load_history(proj_b), prompts_b);
    }

    #[test]
    fn project_root_groups_git_subdirs_and_worktrees_and_separates_other_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let sub = repo.join("src/nested");
        let other = dir.path().join("other");
        let wt = dir.path().join("wt-feature");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);
        run_git(
            &repo,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        );

        let root_from_repo = project_root(&repo);
        let root_from_sub = project_root(&sub);
        let root_from_wt = project_root(&wt);
        let root_from_other = project_root(&other);

        assert_eq!(root_from_repo, std::fs::canonicalize(&repo).unwrap());
        assert_eq!(root_from_sub, root_from_repo);
        assert_eq!(root_from_wt, root_from_repo);
        assert_ne!(root_from_other, root_from_repo);
        assert_eq!(root_from_other, std::fs::canonicalize(&other).unwrap());
    }

    #[test]
    fn clear_worktree_drops_worktree_while_preserving_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |cwd: &Path, args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        let wt = Worktree::create(&repo, &dir.path().join("wts"), "claude").unwrap();
        let rec = Record {
            agent: "claude".into(),
            cwd: repo.clone(),
            worktree: Some(wt),
            entries: vec![Entry::User("hi".into())],
            model: None,
            effort: None,
            mode: None,
            label: Some("feat".into()),
            session_id: Some("acp-123".into()),
            task: None,
            closed: false,
            updated_at: None,
            pr: None,
        };
        store.save("100-claude", &rec).unwrap();
        store.clear_worktree("100-claude");
        // Missing key is a no-op.
        store.clear_worktree("does-not-exist");

        let loaded = store.load(&repo);
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].1.worktree.is_none());
        assert_eq!(loaded[0].1.label.as_deref(), Some("feat"));
        assert_eq!(loaded[0].1.session_id.as_deref(), Some("acp-123"));
        assert_eq!(loaded[0].1.entries.len(), 1);
    }

    #[test]
    fn load_returns_dir_records_newest_first_including_closed_and_load_all_spans_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));

        let mut active = record("/repo-a");
        active.task = Some("auth".into());
        active.updated_at = Some(1_000);
        store.save("1000-claude", &active).unwrap();

        let mut closed = record("/repo-a");
        closed.closed = true;
        closed.label = Some("archived".into());
        closed.updated_at = Some(3_000);
        store.save("500-claude", &closed).unwrap();

        let mut other = record("/repo-b");
        other.task = Some("billing".into());
        other.updated_at = Some(2_000);
        store.save("2000-codex", &other).unwrap();

        // `load` returns all records for the requested directory, newest first by `updated_at`.
        let local = store.load(Path::new("/repo-a"));
        assert_eq!(
            local.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            vec!["500-claude", "1000-claude"]
        );
        assert!(local[0].1.closed);
        assert_eq!(local[1].1.task.as_deref(), Some("auth"));

        // `load_all` returns every record across directories, newest first by `updated_at`.
        let all = store.load_all();
        assert_eq!(
            all.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            vec!["500-claude", "2000-codex", "1000-claude"]
        );
        assert!(all[0].1.closed);
        assert_eq!(all[1].1.cwd, PathBuf::from("/repo-b"));
    }

    #[test]
    fn ui_prefs_default_round_trip_and_do_not_interfere_with_records() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));

        // Defaults: sidebar visible, scoped to current repo.
        let def = store.load_ui_prefs();
        assert!(def.sidebar_visible);
        assert!(!def.sidebar_all_repos);

        let custom = UiPrefs {
            sidebar_visible: false,
            sidebar_all_repos: true,
        };
        store.save_ui_prefs(&custom).unwrap();
        assert_eq!(store.load_ui_prefs(), custom);

        // Prefs must not show up as session records or affect last_agent.
        assert!(store.load_all().is_empty());
        assert_eq!(store.last_agent(), None);

        // Corrupt prefs fall back cleanly to defaults.
        std::fs::write(store.ui_prefs_path(), "{bad").unwrap();
        assert_eq!(store.load_ui_prefs(), UiPrefs::default());
    }

    #[test]
    fn update_pr_persists_without_altering_updated_at() {
        use crate::git_status::{ChecksState, PrState, ReviewState};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        let mut rec = record("/repo");
        rec.updated_at = Some(12_345);
        store.save("100-claude", &rec).unwrap();

        let pr = PrInfo {
            number: 42,
            state: PrState::Merged,
            review: Some(ReviewState::Approved),
            checks: Some(ChecksState::Passing),
            url: Some("https://github.com/org/repo/pull/42".into()),
            title: Some("Add sidebar".into()),
        };
        store.update_pr("100-claude", &pr);
        store.update_pr("missing-key", &pr);

        let loaded = store.load(Path::new("/repo"));
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].1.pr.as_ref(), Some(&pr));
        assert_eq!(loaded[0].1.updated_at, Some(12_345));
    }

    #[test]
    fn next_key_is_distinct_even_within_same_millisecond() {
        let first = new_key("claude");
        let second = next_key("claude", &first);
        let third = next_key("claude", &second);
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert!(second.ends_with("-claude"));
        assert!(third.ends_with("-claude"));
        assert!(key_order(&second) > key_order(&first));
    }
}
