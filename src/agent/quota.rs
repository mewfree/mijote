//! Account quota fetching via official agent CLIs.
//!
//! Never imports from `ui` or `app`. Wraps official CLIs (e.g. `agy usage
//! --json`) without touching or proxying subscription credentials.

use std::collections::VecDeque;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use serde_json::Value;
use thiserror::Error;

use crate::agent::{find, install};

/// Structured account quota report returned by an agent CLI.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaReport {
    pub account: Option<String>,
    pub description: Option<String>,
    pub groups: Vec<QuotaGroup>,
}

/// A model group sharing quota buckets (e.g. "Gemini Models").
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaGroup {
    pub name: String,
    pub description: Option<String>,
    pub buckets: Vec<QuotaBucket>,
}

/// One rate-limit or quota window inside a `QuotaGroup`.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBucket {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub window: Option<String>,
    /// Remaining quota fraction clamped to `0.0..=1.0`.
    pub remaining_fraction: f64,
    pub reset_time: Option<String>,
}

#[derive(Debug, Error)]
pub enum QuotaError {
    #[error("account quota is not supported for {0}")]
    Unsupported(String),
    #[error("failed to run quota command: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("{0}")]
    CommandFailed(String),
    #[error("failed to parse quota response: {0}")]
    Parse(String),
}

/// Whether mijote knows how to fetch structured account quota for `agent_id`.
pub fn supports_quota(agent_id: &str) -> bool {
    agent_id == "antigravity"
}

/// Synchronously fetch the current account quota report for `agent_id`.
pub fn fetch(agent_id: &str) -> Result<QuotaReport, QuotaError> {
    match agent_id {
        "antigravity" => fetch_antigravity(),
        other => Err(QuotaError::Unsupported(other.to_string())),
    }
}

fn fetch_antigravity() -> Result<QuotaReport, QuotaError> {
    let bin = find("antigravity")
        .and_then(install::locate)
        .unwrap_or_else(|| std::path::PathBuf::from("agy"));
    let output = Command::new(bin)
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let detail = first_non_empty_line(&stderr)
            .or_else(|| first_non_empty_line(&stdout))
            .map(str::to_string)
            .unwrap_or_else(|| format!("agy usage exited with {}", output.status));
        return Err(QuotaError::CommandFailed(detail));
    }
    parse_antigravity_usage_json(&stdout)
}

fn first_non_empty_line(s: &str) -> Option<&str> {
    s.lines().map(str::trim).find(|l| !l.is_empty())
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parse the JSON payload produced by `agy usage --json`.
pub fn parse_antigravity_usage_json(raw: &str) -> Result<QuotaReport, QuotaError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(QuotaError::Parse("empty output".into()));
    }
    let root: Value = serde_json::from_str(trimmed)
        .or_else(|first_err| {
            // Tolerate any stray terminal spinner bytes printed before `{`.
            if let Some(idx) = trimmed.find('{') {
                serde_json::from_str(&trimmed[idx..])
            } else {
                Err(first_err)
            }
        })
        .map_err(|e| QuotaError::Parse(e.to_string()))?;

    if let Some(status) = root.get("status").and_then(Value::as_str) {
        if !status.eq_ignore_ascii_case("SUCCESS") {
            let msg = non_empty_str(root.get("error"))
                .or_else(|| non_empty_str(root.get("message")))
                .or_else(|| non_empty_str(root.get("response")))
                .unwrap_or_else(|| format!("status {status}"));
            return Err(QuotaError::CommandFailed(msg));
        }
    }

    let data = root
        .pointer("/command/data")
        .or_else(|| root.get("data"))
        .unwrap_or(&root);

    let account = non_empty_str(data.get("account"))
        .or_else(|| non_empty_str(data.get("email")))
        .or_else(|| non_empty_str(root.get("account")))
        .or_else(|| non_empty_str(root.get("email")));
    let description = non_empty_str(data.get("description"));

    let raw_groups = data
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| QuotaError::Parse("missing quota groups".into()))?;

    let mut groups = Vec::with_capacity(raw_groups.len());
    for g in raw_groups {
        let Some(name) = non_empty_str(g.get("name")) else {
            continue;
        };
        let group_desc = non_empty_str(g.get("description"));
        let mut buckets = Vec::new();
        if let Some(raw_buckets) = g.get("buckets").and_then(Value::as_array) {
            for b in raw_buckets {
                let id = non_empty_str(b.get("id")).unwrap_or_default();
                let window = non_empty_str(b.get("window"));
                let bucket_name = non_empty_str(b.get("name"))
                    .or_else(|| window.clone())
                    .or_else(|| (!id.is_empty()).then(|| id.clone()))
                    .unwrap_or_else(|| "Quota".to_string());
                let raw_frac = b
                    .get("remaining_fraction")
                    .and_then(Value::as_f64)
                    .or_else(|| {
                        b.get("remaining_percentage")
                            .and_then(Value::as_f64)
                            .map(|p| p / 100.0)
                    })
                    .unwrap_or(0.0);
                let remaining_fraction = if raw_frac.is_finite() {
                    raw_frac.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                buckets.push(QuotaBucket {
                    id,
                    name: bucket_name,
                    description: non_empty_str(b.get("description")),
                    window,
                    remaining_fraction,
                    reset_time: non_empty_str(b.get("reset_time")),
                });
            }
        }
        groups.push(QuotaGroup {
            name,
            description: group_desc,
            buckets,
        });
    }

    Ok(QuotaReport {
        account,
        description,
        groups,
    })
}

/// Completed background quota fetch result.
#[derive(Debug, Clone)]
pub struct QuotaFetchResult {
    pub agent_id: String,
    pub outcome: Result<QuotaReport, String>,
}

/// Single background worker thread that fetches account quota on demand
/// without blocking the TUI event loop.
pub struct QuotaFetcher {
    req_tx: Option<Sender<String>>,
    res_rx: Receiver<QuotaFetchResult>,
    _handle: Option<JoinHandle<()>>,
}

impl QuotaFetcher {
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

    /// Queue an asynchronous quota fetch for `agent_id`.
    pub fn request(&self, agent_id: impl Into<String>) {
        if let Some(tx) = &self.req_tx {
            let _ = tx.send(agent_id.into());
        }
    }

    /// Drain all completed fetch results.
    pub fn try_recv_all(&self) -> Vec<QuotaFetchResult> {
        let mut out = Vec::new();
        while let Ok(res) = self.res_rx.try_recv() {
            out.push(res);
        }
        out
    }
}

impl Drop for QuotaFetcher {
    fn drop(&mut self) {
        self.req_tx.take();
    }
}

fn worker_loop(req_rx: Receiver<String>, res_tx: Sender<QuotaFetchResult>) {
    while let Ok(first) = req_rx.recv() {
        // Coalesce duplicate queued agent IDs while preserving order.
        let mut batch = VecDeque::new();
        batch.push_back(first);
        while let Ok(next) = req_rx.try_recv() {
            if !batch.iter().any(|existing| existing == &next) {
                batch.push_back(next);
            }
        }
        while let Some(agent_id) = batch.pop_front() {
            let outcome = fetch(&agent_id).map_err(|e| e.to_string());
            if res_tx.send(QuotaFetchResult { agent_id, outcome }).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_AGY_JSON: &str = r#"{
        "conversation_id": "",
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "description": "Within each group, models share a weekly limit and a 5-hour limit.",
                "groups": [
                    {
                        "name": "Gemini Models",
                        "description": "Models within this group: Gemini Flash, Gemini Pro",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 7 hours.",
                                "window": "weekly",
                                "remaining_fraction": 0.9654,
                                "reset_time": "2026-12-27T01:15:48Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "description": "You have used some of your 5-hour limit, it will fully refresh in 4 hours, 13 minutes.",
                                "window": "5h",
                                "remaining_fraction": 0.8617,
                                "reset_time": "2026-12-20T21:30:44Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "description": "Models within this group: Claude Opus, Claude Sonnet",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 1
                            },
                            {
                                "id": "3p-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0
                            }
                        ]
                    }
                ]
            }
        }
    }"#;

    #[test]
    fn parses_real_antigravity_usage_json() {
        let report = parse_antigravity_usage_json(SAMPLE_AGY_JSON).expect("valid agy usage JSON");
        assert_eq!(report.account, None);
        assert!(report
            .description
            .as_deref()
            .unwrap()
            .contains("weekly limit"));
        assert_eq!(report.groups.len(), 2);

        let g0 = &report.groups[0];
        assert_eq!(g0.name, "Gemini Models");
        assert_eq!(
            g0.description.as_deref(),
            Some("Models within this group: Gemini Flash, Gemini Pro")
        );
        assert_eq!(g0.buckets.len(), 2);
        assert_eq!(g0.buckets[0].id, "gemini-weekly");
        assert_eq!(g0.buckets[0].name, "Weekly Limit Remaining");
        assert!((g0.buckets[0].remaining_fraction - 0.9654).abs() < 1e-6);
        assert_eq!(
            g0.buckets[0].reset_time.as_deref(),
            Some("2026-12-27T01:15:48Z")
        );
        assert_eq!(g0.buckets[1].window.as_deref(), Some("5h"));

        let g1 = &report.groups[1];
        assert_eq!(g1.name, "Claude and GPT models");
        assert_eq!(g1.buckets[0].remaining_fraction, 1.0);
        assert_eq!(g1.buckets[0].description, None);
        assert_eq!(g1.buckets[1].remaining_fraction, 0.0);
    }

    #[test]
    fn tolerates_leading_spinner_noise_and_clamps_fraction() {
        let noisy = "\r⠋ Fetching usage...\r{\"status\":\"SUCCESS\",\"command\":{\"data\":{\"account\":\"dev@example.com\",\"groups\":[{\"name\":\"G\",\"buckets\":[{\"id\":\"b\",\"name\":\"Limit\",\"remaining_fraction\":1.4},{\"id\":\"b2\",\"name\":\"Low\",\"remaining_fraction\":-0.2}]}]}}}";
        let report = parse_antigravity_usage_json(noisy).expect("tolerates prefix");
        assert_eq!(report.account.as_deref(), Some("dev@example.com"));
        assert_eq!(report.groups[0].buckets[0].remaining_fraction, 1.0);
        assert_eq!(report.groups[0].buckets[1].remaining_fraction, 0.0);
    }

    #[test]
    fn reports_non_success_status_and_invalid_json() {
        let failed = r#"{"status":"ERROR","error":"not signed in"}"#;
        let err = parse_antigravity_usage_json(failed).unwrap_err();
        assert!(err.to_string().contains("not signed in"), "{err}");

        assert!(parse_antigravity_usage_json("").is_err());
        assert!(parse_antigravity_usage_json("not json").is_err());
        assert!(parse_antigravity_usage_json("{}").is_err());
    }

    #[test]
    fn supports_quota_identifies_antigravity_only() {
        assert!(supports_quota("antigravity"));
        assert!(!supports_quota("claude"));
        assert!(!supports_quota("codex"));
        assert!(!supports_quota("vibe"));
    }
}
