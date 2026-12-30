//! Talks to the GitHub REST API through the `gh` CLI, so we reuse its auth.

use std::fmt;
use std::process::Command;
use std::thread;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, Utc};
use serde::Deserialize;

/// How many pages of 100 runs we pull to build the per-workflow breakdown.
const MAX_SAMPLED_PAGES: u32 = 4;
/// Same, per repository, when watching a whole owner - one call each keeps the
/// rate limit usable with a few dozen repositories.
const MAX_SAMPLED_PAGES_PER_REPO: u32 = 1;
const PAGE_SIZE: u32 = 100;
/// Pages of the repository listing we walk when watching an owner.
const MAX_REPO_PAGES: u32 = 5;
/// Repositories queried at the same time when watching an owner.
const PARALLEL_REPOS: usize = 8;

/// What the dashboard watches: a single repository, or every repository of an
/// organisation (or user). GitHub has no owner-wide runs endpoint, so an owner
/// is expanded into its repositories and the results are merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Repo(String),
    Owner(String),
}

impl Target {
    /// True when several repositories are merged into one view.
    pub fn is_owner(&self) -> bool {
        matches!(self, Self::Owner(_))
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repo(repo) => write!(f, "{repo}"),
            Self::Owner(owner) => write!(f, "{owner}/*"),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Run {
    pub id: u64,
    pub name: Option<String>,
    pub display_title: Option<String>,
    pub head_branch: Option<String>,
    pub event: Option<String>,
    pub html_url: String,
    pub created_at: DateTime<Utc>,
    /// Start of the latest attempt: later than `created_at` for a re-run.
    #[serde(rename = "run_started_at")]
    pub started_at: Option<DateTime<Utc>>,
    /// The repository the run belongs to; filled in from the query, not the payload.
    #[serde(skip)]
    pub repo: String,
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

    /// Short repository name, without the owner - the owner is the same for all
    /// of them anyway when watching an organisation.
    pub fn short_repo(&self) -> &str {
        self.repo
            .split_once('/')
            .map_or(&*self.repo, |(_, name)| name)
    }

    /// How rows are grouped in the workflow pane: per repository when a whole
    /// owner is watched, since two repositories often share a workflow name.
    pub fn group_key(&self, with_repo: bool) -> String {
        if with_repo {
            format!("{} / {}", self.short_repo(), self.workflow())
        } else {
            self.workflow().to_owned()
        }
    }

    /// When the current attempt was triggered.
    pub fn since(&self) -> DateTime<Utc> {
        self.started_at.unwrap_or(self.created_at)
    }

    pub fn waiting_for(&self, now: DateTime<Utc>) -> chrono::TimeDelta {
        now - self.since()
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

#[derive(Debug, Deserialize)]
struct RepoEntry {
    full_name: String,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    fork: bool,
    #[serde(default)]
    disabled: bool,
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
    /// Number of repositories behind this snapshot (1 for a single repository).
    pub repos: usize,
    /// Repositories that could not be read; the rest of the snapshot is still valid.
    pub failures: Vec<String>,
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
    let mut response: RunsResponse =
        serde_json::from_slice(&body).with_context(|| format!("unexpected JSON from {path}"))?;
    for run in &mut response.workflow_runs {
        repo.clone_into(&mut run.repo);
    }
    Ok(response)
}

fn fetch_runners(target: &Target) -> Vec<Runner> {
    // Requires admin rights on the repo/org; a failure here is not fatal.
    let path = match target {
        Target::Repo(repo) => format!("repos/{repo}/actions/runners?per_page=100"),
        Target::Owner(owner) => format!("orgs/{owner}/actions/runners?per_page=100"),
    };
    gh_api(&path)
        .ok()
        .and_then(|body| serde_json::from_slice::<RunnersResponse>(&body).ok())
        .map_or_else(Vec::new, |response| response.runners)
}

/// Every repository of an organisation - or of a user, when the name is not an
/// organisation. Archived, disabled and forked repositories are left out: they
/// never have anything in the queue.
pub fn owner_repos(owner: &str) -> Result<Vec<String>> {
    let mut last_error = None;

    for scope in ["orgs", "users"] {
        let mut repos = Vec::new();
        let mut failed = false;

        for page in 1..=MAX_REPO_PAGES {
            let path =
                format!("{scope}/{owner}/repos?per_page={PAGE_SIZE}&sort=pushed&page={page}");
            match gh_api(&path) {
                Ok(body) => {
                    let entries: Vec<RepoEntry> = serde_json::from_slice(&body)
                        .with_context(|| format!("unexpected JSON from {path}"))?;
                    let count = entries.len();
                    repos.extend(
                        entries
                            .into_iter()
                            .filter(|entry| !entry.archived && !entry.fork && !entry.disabled)
                            .map(|entry| entry.full_name),
                    );
                    if count < PAGE_SIZE as usize {
                        break;
                    }
                }
                Err(error) => {
                    last_error = Some(error);
                    failed = true;
                    break;
                }
            }
        }

        if !failed {
            return Ok(repos);
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no repository found for {owner}")))
        .with_context(|| format!("could not list the repositories of {owner}"))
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

/// Queued and running runs of one repository.
struct RepoQueue {
    queued_total: u64,
    in_progress_total: u64,
    queued: Vec<Run>,
    in_progress: Vec<Run>,
}

fn repo_queue(repo: &str, max_pages: u32) -> Result<RepoQueue> {
    let (queued_total, queued) = collect(repo, "queued", max_pages)?;
    let (in_progress_total, in_progress) = collect(repo, "in_progress", max_pages.min(1))?;
    Ok(RepoQueue {
        queued_total,
        in_progress_total,
        queued,
        in_progress,
    })
}

pub fn snapshot(target: &Target) -> Result<Snapshot> {
    let (repos, max_pages) = match target {
        Target::Repo(repo) => (vec![repo.clone()], MAX_SAMPLED_PAGES),
        Target::Owner(owner) => (owner_repos(owner)?, MAX_SAMPLED_PAGES_PER_REPO),
    };
    if repos.is_empty() {
        bail!("{target} has no repository to watch");
    }

    let mut snapshot = Snapshot {
        fetched_at: Local::now(),
        queued_total: 0,
        in_progress_total: 0,
        queued: Vec::new(),
        in_progress: Vec::new(),
        runners: fetch_runners(target),
        queued_truncated: false,
        repos: repos.len(),
        failures: Vec::new(),
    };

    // A few repositories at a time: a whole organisation is otherwise slow, and
    // all at once would hammer the API.
    for chunk in repos.chunks(PARALLEL_REPOS) {
        let results: Vec<(String, Result<RepoQueue>)> = thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|repo| scope.spawn(move || (repo.clone(), repo_queue(repo, max_pages))))
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok())
                .collect()
        });

        for (repo, result) in results {
            match result {
                Ok(queue) => {
                    snapshot.queued_total += queue.queued_total;
                    snapshot.in_progress_total += queue.in_progress_total;
                    snapshot.queued_truncated |= (queue.queued.len() as u64) < queue.queued_total;
                    snapshot.queued.extend(queue.queued);
                    snapshot.in_progress.extend(queue.in_progress);
                }
                Err(error) => snapshot.failures.push(format!("{repo}: {error:#}")),
            }
        }
    }

    if snapshot.failures.len() == repos.len() {
        bail!("{}", snapshot.failures.join("; "));
    }
    Ok(snapshot)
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

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::Run;

    /// Run number `id`, created `id` seconds after the epoch.
    fn run(id: u64) -> Run {
        let created_at = DateTime::from_timestamp(i64::try_from(id).unwrap(), 0).unwrap();
        Run {
            id,
            name: None,
            display_title: None,
            head_branch: None,
            event: None,
            html_url: String::new(),
            created_at,
            started_at: None,
            repo: "uutils/coreutils".to_owned(),
        }
    }

    #[test]
    fn a_rerun_waits_since_its_latest_attempt() {
        let mut rerun = run(10);
        assert_eq!(rerun.since(), rerun.created_at);
        rerun.started_at = DateTime::from_timestamp(500, 0);
        assert_eq!(rerun.since().timestamp(), 500);
    }
}
