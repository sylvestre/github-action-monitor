//! Talks to the GitHub REST API through the `gh` CLI, so we reuse its auth.

use std::process::Command;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, Utc};
use serde::Deserialize;

/// How many pages of 100 runs we pull to build the per-workflow breakdown.
const MAX_SAMPLED_PAGES: u32 = 4;
const PAGE_SIZE: u32 = 100;

#[derive(Debug, Clone, Deserialize)]
pub struct Run {
    pub id: u64,
    pub name: Option<String>,
    pub display_title: Option<String>,
    pub head_branch: Option<String>,
    pub event: Option<String>,
    pub html_url: String,
    pub created_at: DateTime<Utc>,
}

impl Run {
    pub fn workflow(&self) -> &str {
        self.name.as_deref().unwrap_or("(unnamed workflow)")
    }

    pub fn title(&self) -> &str {
        self.display_title.as_deref().unwrap_or("")
    }

    pub fn branch(&self) -> &str {
        self.head_branch.as_deref().unwrap_or("-")
    }

    pub fn event(&self) -> &str {
        self.event.as_deref().unwrap_or("-")
    }

    pub fn waiting_for(&self, now: DateTime<Utc>) -> chrono::TimeDelta {
        now - self.created_at
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Runner {
    pub status: String,
    pub busy: bool,
}

impl Runner {
    pub fn online(&self) -> bool {
        self.status == "online"
    }
}

#[derive(Debug, Deserialize)]
struct RunsResponse {
    total_count: u64,
    workflow_runs: Vec<Run>,
}

#[derive(Debug, Deserialize)]
struct RunnersResponse {
    runners: Vec<Runner>,
}

/// One complete view of the queue, as of `fetched_at`.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub fetched_at: DateTime<Local>,
    pub queued_total: u64,
    pub in_progress_total: u64,
    /// Up to `MAX_SAMPLED_PAGES * PAGE_SIZE` queued runs, newest first as GitHub returns them.
    pub queued: Vec<Run>,
    pub in_progress: Vec<Run>,
    /// Empty when the token cannot read self-hosted runners (needs admin).
    pub runners: Vec<Runner>,
    /// True when `queued` holds fewer runs than `queued_total`.
    pub queued_truncated: bool,
}

fn gh_api(path: &str) -> Result<Vec<u8>> {
    gh_api_method("GET", path)
}

fn gh_api_method(method: &str, path: &str) -> Result<Vec<u8>> {
    let output = Command::new("gh")
        .args([
            "api",
            "-X",
            method,
            "-H",
            "Accept: application/vnd.github+json",
            path,
        ])
        .output()
        .context("failed to run `gh` - is the GitHub CLI installed and in PATH?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("gh api {path} failed: {}", stderr.trim());
    }
    Ok(output.stdout)
}

fn fetch_runs(repo: &str, status: &str, page: u32) -> Result<RunsResponse> {
    let path =
        format!("repos/{repo}/actions/runs?status={status}&per_page={PAGE_SIZE}&page={page}");
    let body = gh_api(&path)?;
    serde_json::from_slice(&body).with_context(|| format!("unexpected JSON from {path}"))
}

fn fetch_runners(repo: &str) -> Vec<Runner> {
    // Requires admin rights on the repo; a failure here is not fatal.
    gh_api(&format!("repos/{repo}/actions/runners?per_page=100"))
        .ok()
        .and_then(|body| serde_json::from_slice::<RunnersResponse>(&body).ok())
        .map_or_else(Vec::new, |response| response.runners)
}

fn collect(repo: &str, status: &str, max_pages: u32) -> Result<(u64, Vec<Run>)> {
    let first = fetch_runs(repo, status, 1)?;
    let total = first.total_count;
    let mut runs = first.workflow_runs;

    let pages_available = total.div_ceil(u64::from(PAGE_SIZE));
    let pages = pages_available.min(u64::from(max_pages));
    for page in 2..=pages {
        let page = u32::try_from(page).unwrap_or(u32::MAX);
        runs.extend(fetch_runs(repo, status, page)?.workflow_runs);
    }
    Ok((total, runs))
}

pub fn snapshot(repo: &str) -> Result<Snapshot> {
    let (queued_total, queued) = collect(repo, "queued", MAX_SAMPLED_PAGES)?;
    let (in_progress_total, in_progress) = collect(repo, "in_progress", 1)?;

    Ok(Snapshot {
        fetched_at: Local::now(),
        queued_total,
        queued_truncated: (queued.len() as u64) < queued_total,
        queued,
        in_progress_total,
        in_progress,
        runners: fetch_runners(repo),
    })
}

/// Cancels a run. `force` uses the force-cancel endpoint, which also gets rid of
/// runs GitHub refuses to cancel normally (the ones stuck in `queued` forever).
pub fn cancel_run(repo: &str, id: u64, force: bool) -> Result<()> {
    let endpoint = if force { "force-cancel" } else { "cancel" };
    gh_api_method(
        "POST",
        &format!("repos/{repo}/actions/runs/{id}/{endpoint}"),
    )?;
    Ok(())
}
