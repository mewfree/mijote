//! Background git & GitHub PR status polling for sessions.
//!
//! Never imports from `ui` or `app`. Wraps the official `git` and `gh` CLIs
//! without touching credentials directly; degrades quietly when `gh` is
//! absent, unauthenticated, or the repository has no GitHub remote.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How often to re-query `gh pr list` per repository during background polls.
pub const GH_POLL_INTERVAL: Duration = Duration::from_secs(45);
/// Backoff after a failed `gh pr list` for a repository (e.g. non-GitHub remote
/// or unauthenticated `gh`), unless the user triggers a manual refresh.
const GH_ERROR_BACKOFF: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Draft,
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    Pending,
    Passing,
    Failing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrInfo {
    pub number: u64,
    pub state: PrState,
    #[serde(default)]
    pub review: Option<ReviewState>,
    #[serde(default)]
    pub checks: Option<ChecksState>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

/// Combined local git + GitHub PR status for one session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchStatus {
    /// Branch associated with the session (worktree branch, or checked-out
    /// non-default branch when running directly in a repository).
    pub branch: Option<String>,
    /// True when the session's branch advanced past its base commit and is now
    /// an ancestor of the repository's default branch.
    pub merged_locally: bool,
    /// Uncommitted changes in the session's worktree (when on disk).
    pub dirty: bool,
    /// Commits ahead of the worktree's base commit (when on disk).
    pub commits_ahead: usize,
    /// Matched GitHub PR (live from `gh` or preserved from a cached record).
    pub pr: Option<PrInfo>,
}

/// One session's git/worktree coordinates submitted to the background poller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchTarget {
    pub session_key: String,
    /// Session directory (`cwd`), used to locate the repo when there is no worktree.
    pub cwd: PathBuf,
    /// Known repository root (from `Worktree::repo()` or cached `project_root`).
    pub repo_root: Option<PathBuf>,
    /// Worktree directory on disk, if the session uses an isolated worktree.
    pub worktree_path: Option<PathBuf>,
    /// Worktree branch name, if the session uses an isolated worktree.
    pub branch: Option<String>,
    /// Base commit SHA when the worktree was created (used to distinguish
    /// untouched branches from branches whose commits were actually merged).
    pub base: Option<String>,
    /// Previously discovered PR metadata (preserved if branch was deleted or offline).
    pub cached_pr: Option<PrInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct StatusSnapshot {
    pub statuses: HashMap<String, BranchStatus>,
}

struct PollCmd {
    targets: Vec<BranchTarget>,
    force_gh: bool,
}

/// Owns a single background worker thread that batches `git` and `gh` queries
/// without blocking the TUI event loop.
pub struct StatusPoller {
    req_tx: Option<Sender<PollCmd>>,
    res_rx: Receiver<StatusSnapshot>,
    _handle: Option<JoinHandle<()>>,
}

impl StatusPoller {
    pub fn spawn() -> Self {
        let (req_tx, req_rx) = mpsc::channel();
        let (res_tx, res_rx) = mpsc::channel();
        let handle = thread::spawn(move || worker_loop(req_rx, res_tx));
        Self {
            req_tx: Some(req_tx),
            res_rx,
            _handle: Some(handle),
        }
    }

    /// Enqueue a background refresh for `targets`. When `force_gh` is true,
    /// bypasses the per-repo `gh` cache TTL.
    pub fn request(&self, targets: Vec<BranchTarget>, force_gh: bool) {
        if let Some(tx) = &self.req_tx {
            let _ = tx.send(PollCmd { targets, force_gh });
        }
    }

    /// Drain all completed snapshots and return the latest, if any.
    pub fn try_recv_latest(&self) -> Option<StatusSnapshot> {
        let mut latest = None;
        while let Ok(snap) = self.res_rx.try_recv() {
            latest = Some(snap);
        }
        latest
    }
}

impl Drop for StatusPoller {
    fn drop(&mut self) {
        // Closing `req_tx` signals the worker loop to exit cleanly.
        self.req_tx.take();
    }
}

enum GhRepoCache {
    Ok {
        fetched_at: Instant,
        prs: HashMap<String, PrInfo>,
    },
    Failed {
        retry_after: Instant,
    },
}

fn worker_loop(req_rx: Receiver<PollCmd>, res_tx: Sender<StatusSnapshot>) {
    let mut gh_missing = false;
    let mut gh_cache: HashMap<PathBuf, GhRepoCache> = HashMap::new();

    while let Ok(mut cmd) = req_rx.recv() {
        // Coalesce queued poll requests, preserving `force_gh` if any asked for it.
        let mut force_gh = cmd.force_gh;
        while let Ok(next) = req_rx.try_recv() {
            force_gh |= next.force_gh;
            cmd = next;
        }
        let snapshot = poll_targets(&cmd.targets, force_gh, &mut gh_missing, &mut gh_cache);
        if res_tx.send(snapshot).is_err() {
            break;
        }
    }
}

fn poll_targets(
    targets: &[BranchTarget],
    force_gh: bool,
    gh_missing: &mut bool,
    gh_cache: &mut HashMap<PathBuf, GhRepoCache>,
) -> StatusSnapshot {
    let mut resolved_repos: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut default_branches: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut repos_needing_gh: HashSet<PathBuf> = HashSet::new();
    let mut statuses: HashMap<String, BranchStatus> = HashMap::with_capacity(targets.len());

    // Pass 1: inspect local git state and identify which repos have branches to match against PRs.
    let mut target_meta: Vec<(&BranchTarget, Option<PathBuf>, BranchStatus)> =
        Vec::with_capacity(targets.len());

    for target in targets {
        let repo = if let Some(r) = &target.repo_root {
            if r.is_dir() {
                Some(r.clone())
            } else {
                None
            }
        } else if target.cwd.is_dir() {
            resolved_repos
                .entry(target.cwd.clone())
                .or_insert_with(|| git_toplevel(&target.cwd))
                .clone()
        } else {
            None
        };

        let mut status = BranchStatus {
            pr: target.cached_pr.clone(),
            ..BranchStatus::default()
        };

        if let Some(repo_dir) = &repo {
            let default_br = default_branches
                .entry(repo_dir.clone())
                .or_insert_with(|| detect_default_branch(repo_dir))
                .clone();

            let branch = if let Some(b) = &target.branch {
                Some(b.clone())
            } else if target.cwd.is_dir() {
                current_branch(&target.cwd).filter(|b| default_br.as_deref() != Some(b.as_str()))
            } else {
                None
            };

            if let (Some(wt_path), Some(br)) = (&target.worktree_path, &target.branch) {
                if wt_path.is_dir() {
                    if let Ok(porcelain) = git_cmd(wt_path, &["status", "--porcelain"]) {
                        status.dirty = !porcelain.is_empty();
                    }
                    if let Some(base) = &target.base {
                        let range = format!("{base}..{br}");
                        if let Ok(count) = git_cmd(wt_path, &["rev-list", "--count", &range]) {
                            status.commits_ahead = count.parse().unwrap_or(0);
                        }
                    }
                }
            }

            if let Some(br) = &branch {
                if let Some(def) = &default_br {
                    status.merged_locally =
                        is_branch_merged_locally(repo_dir, br, target.base.as_deref(), def);
                }
                repos_needing_gh.insert(repo_dir.clone());
            } else if target.cached_pr.is_some() {
                repos_needing_gh.insert(repo_dir.clone());
            }
            status.branch = branch;
        }

        target_meta.push((target, repo, status));
    }

    // Pass 2: run at most one batched `gh pr list` per active repository.
    if !*gh_missing {
        let now = Instant::now();
        for repo_dir in repos_needing_gh {
            let should_fetch = match gh_cache.get(&repo_dir) {
                None => true,
                Some(GhRepoCache::Ok { fetched_at, .. }) => {
                    force_gh || now.duration_since(*fetched_at) >= GH_POLL_INTERVAL
                }
                Some(GhRepoCache::Failed { retry_after }) => force_gh || now >= *retry_after,
            };
            if !should_fetch {
                continue;
            }
            if !has_git_remote(&repo_dir) {
                gh_cache.insert(
                    repo_dir,
                    GhRepoCache::Failed {
                        retry_after: now + GH_ERROR_BACKOFF,
                    },
                );
                continue;
            }
            match fetch_gh_prs(&repo_dir) {
                GhFetchResult::Ok(prs) => {
                    gh_cache.insert(
                        repo_dir,
                        GhRepoCache::Ok {
                            fetched_at: Instant::now(),
                            prs,
                        },
                    );
                }
                GhFetchResult::NotInstalled => {
                    *gh_missing = true;
                    break;
                }
                GhFetchResult::Failed => {
                    gh_cache.insert(
                        repo_dir,
                        GhRepoCache::Failed {
                            retry_after: Instant::now() + GH_ERROR_BACKOFF,
                        },
                    );
                }
            }
        }
    }

    // Pass 3: attach matched GitHub PR info to each session status.
    for (target, repo, mut status) in target_meta {
        if let Some(repo_dir) = &repo {
            if let Some(GhRepoCache::Ok { prs, .. }) = gh_cache.get(repo_dir) {
                if let Some(br) = &status.branch {
                    if let Some(pr) = prs.get(br) {
                        status.pr = Some(pr.clone());
                    }
                } else if let Some(cached) = &status.pr {
                    // If the worktree/branch was deleted after a PR was opened,
                    // update the cached PR by number when it still appears in the repo list.
                    if let Some(updated) = prs.values().find(|p| p.number == cached.number) {
                        status.pr = Some(updated.clone());
                    }
                }
            }
        }
        statuses.insert(target.session_key.clone(), status);
    }

    StatusSnapshot { statuses }
}

fn git_cmd(dir: &Path, args: &[&str]) -> Result<String, ()> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|_| ())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(())
    }
}

fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let raw = git_cmd(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

fn has_git_remote(repo: &Path) -> bool {
    git_cmd(repo, &["remote"]).is_ok_and(|out| !out.trim().is_empty())
}

/// Detect the repository's default branch (`origin/HEAD` target, or `main` / `master`).
pub fn detect_default_branch(repo: &Path) -> Option<String> {
    if let Ok(sym) = git_cmd(
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        let stripped = sym.strip_prefix("origin/").unwrap_or(&sym);
        if !stripped.is_empty() {
            return Some(stripped.to_string());
        }
    }
    for candidate in ["main", "master"] {
        let ref_name = format!("refs/heads/{candidate}");
        if git_cmd(repo, &["rev-parse", "--verify", "--quiet", &ref_name]).is_ok() {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Currently checked-out branch name for `dir`, or `None` if detached `HEAD`.
pub fn current_branch(dir: &Path) -> Option<String> {
    let br = git_cmd(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    if br.is_empty() || br == "HEAD" {
        None
    } else {
        Some(br)
    }
}

/// True when `branch` has moved beyond `base` (when known) and its tip is an
/// ancestor of `default_branch` (or `origin/<default_branch>`).
pub fn is_branch_merged_locally(
    repo: &Path,
    branch: &str,
    base: Option<&str>,
    default_branch: &str,
) -> bool {
    if branch == default_branch {
        return false;
    }
    let branch_ref = format!("refs/heads/{branch}");
    let Ok(branch_sha) = git_cmd(repo, &["rev-parse", "--verify", "--quiet", &branch_ref]) else {
        return false;
    };
    if branch_sha.is_empty() {
        return false;
    }
    if let Some(base_sha) = base {
        if branch_sha == base_sha {
            // Fresh worktree with zero commits beyond its creation point is not "merged".
            return false;
        }
    }
    for target in [
        format!("refs/heads/{default_branch}"),
        format!("refs/remotes/origin/{default_branch}"),
    ] {
        if git_cmd(repo, &["rev-parse", "--verify", "--quiet", &target]).is_err() {
            continue;
        }
        if let Ok(status) = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["merge-base", "--is-ancestor", &branch_sha, &target])
            .status()
        {
            if status.success() {
                return true;
            }
        }
    }
    false
}

enum GhFetchResult {
    Ok(HashMap<String, PrInfo>),
    NotInstalled,
    Failed,
}

fn fetch_gh_prs(repo: &Path) -> GhFetchResult {
    let out = match Command::new("gh")
        .current_dir(repo)
        .args([
            "pr",
            "list",
            "--state",
            "all",
            "--limit",
            "100",
            "--json",
            "headRefName,number,state,isDraft,reviewDecision,statusCheckRollup,url,title",
        ])
        .output()
    {
        Ok(o) => o,
        Err(e) if e.kind() == ErrorKind::NotFound => return GhFetchResult::NotInstalled,
        Err(_) => return GhFetchResult::Failed,
    };
    if !out.status.success() {
        return GhFetchResult::Failed;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    match parse_gh_pr_list(&text) {
        Ok(map) => GhFetchResult::Ok(map),
        Err(_) => GhFetchResult::Failed,
    }
}

#[derive(Debug, Deserialize)]
struct RawGhPr {
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    number: u64,
    state: String,
    #[serde(rename = "isDraft", default)]
    is_draft: bool,
    #[serde(rename = "reviewDecision", default)]
    review_decision: Option<String>,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Option<Vec<RawCheckItem>>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCheckItem {
    /// Present on GitHub Actions `CheckRun` objects (e.g. COMPLETED, IN_PROGRESS).
    #[serde(default)]
    status: Option<String>,
    /// Present on GitHub Actions `CheckRun` objects (e.g. SUCCESS, FAILURE).
    #[serde(default)]
    conclusion: Option<String>,
    /// Present on legacy commit `StatusContext` objects (e.g. SUCCESS, PENDING, FAILURE).
    #[serde(default)]
    state: Option<String>,
}

fn pr_priority(state: PrState) -> u8 {
    match state {
        PrState::Open => 3,
        PrState::Draft => 2,
        PrState::Merged => 1,
        PrState::Closed => 0,
    }
}

/// Parse the JSON array returned by `gh pr list --json ...` into a map keyed by
/// `headRefName`. If multiple PRs share the same branch name, prefers active or
/// merged PRs over closed ones, breaking ties by highest PR number.
pub fn parse_gh_pr_list(json: &str) -> Result<HashMap<String, PrInfo>, serde_json::Error> {
    let raw: Vec<RawGhPr> = serde_json::from_str(json)?;
    let mut out: HashMap<String, PrInfo> = HashMap::new();
    for item in raw {
        if item.head_ref_name.is_empty() {
            continue;
        }
        let state = match item.state.to_ascii_uppercase().as_str() {
            "MERGED" => PrState::Merged,
            "CLOSED" => PrState::Closed,
            "OPEN" if item.is_draft => PrState::Draft,
            _ => PrState::Open,
        };
        let review = item
            .review_decision
            .as_deref()
            .and_then(parse_review_decision);
        let checks = item
            .status_check_rollup
            .as_deref()
            .and_then(summarize_checks);
        let info = PrInfo {
            number: item.number,
            state,
            review,
            checks,
            url: item.url.filter(|u| !u.trim().is_empty()),
            title: item.title.filter(|t| !t.trim().is_empty()),
        };
        let replace = match out.get(&item.head_ref_name) {
            None => true,
            Some(prev) => {
                (pr_priority(info.state), info.number) > (pr_priority(prev.state), prev.number)
            }
        };
        if replace {
            out.insert(item.head_ref_name, info);
        }
    }
    Ok(out)
}

fn parse_review_decision(raw: &str) -> Option<ReviewState> {
    match raw.to_ascii_uppercase().as_str() {
        "APPROVED" => Some(ReviewState::Approved),
        "CHANGES_REQUESTED" => Some(ReviewState::ChangesRequested),
        "REVIEW_REQUIRED" => Some(ReviewState::ReviewRequired),
        _ => None,
    }
}

fn summarize_checks(items: &[RawCheckItem]) -> Option<ChecksState> {
    if items.is_empty() {
        return None;
    }
    let mut saw_pending = false;
    let mut saw_passing = false;
    for item in items {
        // Legacy StatusContext uses `state`.
        if let Some(st) = item.state.as_deref() {
            match st.to_ascii_uppercase().as_str() {
                "FAILURE" | "ERROR" => return Some(ChecksState::Failing),
                "PENDING" | "EXPECTED" => saw_pending = true,
                "SUCCESS" => saw_passing = true,
                _ => {}
            }
            continue;
        }
        // CheckRun uses `status` + `conclusion`.
        let status_up = item
            .status
            .as_deref()
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        if matches!(
            status_up.as_str(),
            "QUEUED" | "IN_PROGRESS" | "PENDING" | "WAITING" | "REQUESTED"
        ) {
            saw_pending = true;
            continue;
        }
        if let Some(conc) = item.conclusion.as_deref() {
            match conc.to_ascii_uppercase().as_str() {
                "FAILURE" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
                | "STALE" => return Some(ChecksState::Failing),
                "SUCCESS" | "NEUTRAL" | "SKIPPED" => saw_passing = true,
                "" => saw_pending = true,
                _ => {}
            }
        }
    }
    if saw_pending {
        Some(ChecksState::Pending)
    } else if saw_passing {
        Some(ChecksState::Passing)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::Worktree;

    fn run_git(dir: &Path, args: &[&str]) {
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
    }

    fn init_repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        run_git(d.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(d.path().join("a.txt"), "a\n").unwrap();
        run_git(d.path(), &["add", "."]);
        run_git(d.path(), &["commit", "-q", "-m", "init"]);
        d
    }

    #[test]
    fn parse_gh_pr_list_handles_states_reviews_checks_and_duplicates() {
        let json = r#"[
            {
                "headRefName": "mijote/claude-1",
                "number": 10,
                "state": "CLOSED",
                "isDraft": false,
                "reviewDecision": "",
                "statusCheckRollup": [],
                "url": "https://github.com/org/repo/pull/10",
                "title": "old attempt"
            },
            {
                "headRefName": "mijote/claude-1",
                "number": 14,
                "state": "OPEN",
                "isDraft": false,
                "reviewDecision": "APPROVED",
                "statusCheckRollup": [
                    {"status": "COMPLETED", "conclusion": "SUCCESS"},
                    {"state": "SUCCESS"}
                ],
                "url": "https://github.com/org/repo/pull/14",
                "title": "Fix retry loop"
            },
            {
                "headRefName": "mijote/codex-1",
                "number": 15,
                "state": "OPEN",
                "isDraft": true,
                "reviewDecision": "REVIEW_REQUIRED",
                "statusCheckRollup": [
                    {"status": "COMPLETED", "conclusion": "SUCCESS"},
                    {"status": "IN_PROGRESS", "conclusion": ""}
                ],
                "url": "https://github.com/org/repo/pull/15",
                "title": "WIP refactor"
            },
            {
                "headRefName": "mijote/agy-1",
                "number": 16,
                "state": "MERGED",
                "isDraft": false,
                "reviewDecision": "APPROVED",
                "statusCheckRollup": [],
                "url": "https://github.com/org/repo/pull/16",
                "title": "Add sidebar"
            },
            {
                "headRefName": "feat/failing",
                "number": 17,
                "state": "OPEN",
                "isDraft": false,
                "reviewDecision": "CHANGES_REQUESTED",
                "statusCheckRollup": [
                    {"status": "COMPLETED", "conclusion": "SUCCESS"},
                    {"status": "COMPLETED", "conclusion": "FAILURE"}
                ],
                "url": "https://github.com/org/repo/pull/17",
                "title": "Broken CI"
            }
        ]"#;

        let map = parse_gh_pr_list(json).unwrap();
        assert_eq!(map.len(), 4);

        // Open #14 wins over earlier closed #10 on the same branch.
        let p1 = &map["mijote/claude-1"];
        assert_eq!(p1.number, 14);
        assert_eq!(p1.state, PrState::Open);
        assert_eq!(p1.review, Some(ReviewState::Approved));
        assert_eq!(p1.checks, Some(ChecksState::Passing));
        assert_eq!(
            p1.url.as_deref(),
            Some("https://github.com/org/repo/pull/14")
        );

        let p2 = &map["mijote/codex-1"];
        assert_eq!(p2.state, PrState::Draft);
        assert_eq!(p2.review, Some(ReviewState::ReviewRequired));
        assert_eq!(p2.checks, Some(ChecksState::Pending));

        let p3 = &map["mijote/agy-1"];
        assert_eq!(p3.state, PrState::Merged);
        assert_eq!(p3.checks, None);

        let p4 = &map["feat/failing"];
        assert_eq!(p4.state, PrState::Open);
        assert_eq!(p4.review, Some(ReviewState::ChangesRequested));
        assert_eq!(p4.checks, Some(ChecksState::Failing));
    }

    #[test]
    fn local_merge_detection_distinguishes_untouched_unmerged_and_merged_worktrees() {
        let repo = init_repo();
        let wt_root = tempfile::tempdir().unwrap();

        // Untouched worktree (0 commits beyond base) must NOT be reported as merged.
        let untouched = Worktree::create(repo.path(), wt_root.path(), "claude").unwrap();
        assert_eq!(detect_default_branch(repo.path()).as_deref(), Some("main"));
        assert!(!is_branch_merged_locally(
            repo.path(),
            &untouched.branch,
            Some(untouched.base()),
            "main",
        ));

        // Worktree with a commit not yet merged into main is NOT merged.
        let wt = Worktree::create(repo.path(), wt_root.path(), "codex").unwrap();
        std::fs::write(wt.path.join("feat.txt"), "hello\n").unwrap();
        run_git(&wt.path, &["add", "."]);
        run_git(&wt.path, &["commit", "-q", "-m", "feat"]);
        assert!(!is_branch_merged_locally(
            repo.path(),
            &wt.branch,
            Some(wt.base()),
            "main",
        ));

        // After merging the worktree branch into main, it IS reported as merged locally.
        run_git(
            repo.path(),
            &["merge", "--no-ff", "-q", "-m", "merge", &wt.branch],
        );
        assert!(is_branch_merged_locally(
            repo.path(),
            &wt.branch,
            Some(wt.base()),
            "main",
        ));
    }

    #[test]
    fn poll_targets_reports_local_worktree_state_and_non_worktree_feature_branch() {
        let repo = init_repo();
        let wt_root = tempfile::tempdir().unwrap();
        let wt = Worktree::create(repo.path(), wt_root.path(), "claude").unwrap();
        std::fs::write(wt.path.join("work.txt"), "w\n").unwrap();
        run_git(&wt.path, &["add", "."]);
        run_git(&wt.path, &["commit", "-q", "-m", "work"]);
        std::fs::write(wt.path.join("dirty.txt"), "d\n").unwrap();

        // Checkout a feature branch in the main repo too.
        run_git(repo.path(), &["checkout", "-q", "-b", "feat/sidebar"]);

        let targets = vec![
            BranchTarget {
                session_key: "1-claude".into(),
                cwd: repo.path().to_path_buf(),
                repo_root: Some(wt.repo().to_path_buf()),
                worktree_path: Some(wt.path.clone()),
                branch: Some(wt.branch.clone()),
                base: Some(wt.base().to_string()),
                cached_pr: None,
            },
            BranchTarget {
                session_key: "2-codex".into(),
                cwd: repo.path().to_path_buf(),
                repo_root: None,
                worktree_path: None,
                branch: None,
                base: None,
                cached_pr: None,
            },
        ];

        let mut gh_missing = true; // skip shelling out to `gh` in unit test
        let mut gh_cache = HashMap::new();
        let snap = poll_targets(&targets, false, &mut gh_missing, &mut gh_cache);

        let s1 = &snap.statuses["1-claude"];
        assert_eq!(s1.branch.as_deref(), Some(wt.branch.as_str()));
        assert!(s1.dirty);
        assert_eq!(s1.commits_ahead, 1);
        assert!(!s1.merged_locally);

        let s2 = &snap.statuses["2-codex"];
        assert_eq!(s2.branch.as_deref(), Some("feat/sidebar"));
    }
}
