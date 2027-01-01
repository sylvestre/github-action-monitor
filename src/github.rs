//! Talks to the GitHub REST API through the `gh` CLI, so we reuse its auth.

use std::collections::HashSet;
use std::fmt;
use std::process::Command;
use std::thread;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, SecondsFormat, Utc};
use serde::Deserialize;

/// How many pages of 100 runs we pull to build the per-workflow breakdown.
const MAX_SAMPLED_PAGES: u32 = 4;
/// Same, per repository, when watching a whole owner. The second page (the oldest
/// runs) is only requested when the first one is full, so the usual cost is still
/// one call.
const MAX_SAMPLED_PAGES_PER_REPO: u32 = 2;
const PAGE_SIZE: u32 = 100;
/// GitHub returns nothing past the 1000th result of a filtered listing.
const MAX_REACHABLE_PAGES: u32 = 10;
/// How many times we move past that limit to find the oldest runs.
const MAX_WINDOWS: u32 = 5;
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
pub struct Account {
    pub login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HeadRepository {
    pub full_name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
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
    #[serde(rename = "run_attempt")]
    pub attempt: Option<u64>,
    pub head_sha: Option<String>,
    /// Where the branch is: a fork for most pull requests, gone if it was deleted.
    pub head_repository: Option<HeadRepository>,
    pub actor: Option<Account>,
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
struct RunStatus {
    status: String,
}

#[derive(Debug, Deserialize)]
struct JobsResponse {
    total_count: u64,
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
    /// The newest and the oldest queued runs; the middle is missing when there are too many.
    pub queued: Vec<Run>,
    pub in_progress: Vec<Run>,
    /// Empty when the token cannot read self-hosted runners (needs admin).
    pub runners: Vec<Runner>,
    /// True when `queued` holds fewer runs than `queued_total`.
    pub queued_truncated: bool,
    /// False when the queue is so long that its oldest runs could not be reached.
    pub oldest_known: bool,
    /// Number of repositories behind this snapshot (1 for a single repository).
    pub repos: usize,
    /// Repositories that could not be read; the rest of the snapshot is still valid.
    pub failures: Vec<String>,
}

impl Snapshot {
    /// The names of the repositories in `failures`.
    pub fn unreadable_repos(&self) -> Vec<String> {
        self.failures
            .iter()
            .map(|failure| failure.split(':').next().unwrap_or_default().to_owned())
            .collect()
    }
}

pub fn gh_api(path: &str) -> Result<Vec<u8>> {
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

/// One page of runs, newest first; `before` leaves out the runs created after it.
fn fetch_runs(
    repo: &str,
    status: &str,
    before: Option<DateTime<Utc>>,
    page: u32,
) -> Result<RunsResponse> {
    let mut path =
        format!("repos/{repo}/actions/runs?status={status}&per_page={PAGE_SIZE}&page={page}");
    if let Some(before) = before {
        // `created=<=...`, percent-encoded.
        path.push_str("&created=%3C%3D");
        path.push_str(&before.to_rfc3339_opts(SecondsFormat::Secs, true));
    }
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

/// Runs sampled from a listing that may be too long to read entirely.
struct Sample {
    total: u64,
    runs: Vec<Run>,
    /// False when the oldest runs were out of reach.
    oldest_known: bool,
}

/// Reads the first page (the newest runs), then up to `max_pages - 1` pages from
/// the end: the runs waiting for the longest time are the ones that matter.
///
/// `fetch` returns one page, given the `before` limit and the page number.
fn collect<F>(max_pages: u32, fetch: F) -> Result<Sample>
where
    F: Fn(Option<DateTime<Utc>>, u32) -> Result<RunsResponse>,
{
    let page_count = |total: u64| total.div_ceil(u64::from(PAGE_SIZE));

    let first = fetch(None, 1)?;
    let total = first.total_count;
    let mut runs = first.workflow_runs;
    let mut pages = page_count(total);
    let mut before = None;

    // The end of a long listing is not reachable by page number: restart from the
    // last run we can see until what remains fits.
    for _ in 0..MAX_WINDOWS {
        if pages <= u64::from(MAX_REACHABLE_PAGES) {
            break;
        }
        let tail = fetch(before, MAX_REACHABLE_PAGES)?.workflow_runs;
        let Some(last) = tail.last() else {
            break;
        };
        before = Some(last.created_at);
        runs.extend(tail);
        let window = fetch(before, 1)?;
        pages = page_count(window.total_count);
        runs.extend(window.workflow_runs);
    }

    let oldest_known = pages <= u64::from(MAX_REACHABLE_PAGES);
    let last_page =
        u32::try_from(pages).map_or(MAX_REACHABLE_PAGES, |pages| pages.min(MAX_REACHABLE_PAGES));
    let first_page = last_page.saturating_sub(max_pages.saturating_sub(2)).max(2);
    for page in first_page..=last_page {
        runs.extend(fetch(before, page)?.workflow_runs);
    }

    // Windows overlap, and the queue moves between two calls.
    let mut seen = HashSet::new();
    runs.retain(|run| seen.insert(run.id));
    Ok(Sample {
        total,
        runs,
        oldest_known,
    })
}

/// Queued and running runs of one repository.
struct RepoQueue {
    queued_total: u64,
    in_progress_total: u64,
    queued: Vec<Run>,
    in_progress: Vec<Run>,
    oldest_known: bool,
}

fn repo_queue(repo: &str, max_pages: u32) -> Result<RepoQueue> {
    let queued = collect(max_pages, |before, page| {
        fetch_runs(repo, "queued", before, page)
    })?;
    let in_progress = collect(max_pages.min(2), |before, page| {
        fetch_runs(repo, "in_progress", before, page)
    })?;
    Ok(RepoQueue {
        queued_total: queued.total,
        in_progress_total: in_progress.total,
        queued: queued.runs,
        in_progress: in_progress.runs,
        oldest_known: queued.oldest_known,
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
        oldest_known: true,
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
                    snapshot.oldest_known &= queue.oldest_known;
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

/// Cancels a run. `force` uses the force-cancel endpoint, for the runs
/// that do not react to a normal cancellation.
pub fn cancel_run(repo: &str, id: u64, force: bool) -> Result<()> {
    let endpoint = if force { "force-cancel" } else { "cancel" };
    gh_api_method(
        "POST",
        &format!("repos/{repo}/actions/runs/{id}/{endpoint}"),
    )?;
    Ok(())
}

/// True when GitHub refused to cancel a run because of its own inconsistent state,
/// which leaves it in the queue forever: either its jobs were never created, or
/// the run went back to queued while they were running.
pub fn is_stuck_error(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}");
    [
        "Cannot cancel a workflow run that has not been queued yet",
        "Cannot cancel a workflow run that is not in progress",
    ]
    .iter()
    .any(|reason| message.contains(reason))
}

/// True when GitHub refused to delete a run, without giving any reason.
pub fn is_undeletable_error(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("Could not delete the workflow run")
}

/// Number of jobs of a run, over all of its attempts.
pub fn count_jobs(repo: &str, id: u64) -> Result<u64> {
    let path = format!("repos/{repo}/actions/runs/{id}/jobs?filter=all&per_page=1");
    let jobs: JobsResponse = serde_json::from_slice(&gh_api(&path)?)
        .with_context(|| format!("unexpected JSON from {path}"))?;
    Ok(jobs.total_count)
}

/// Deletes a run that cannot be cancelled. The logs of its jobs are lost, so it
/// refuses when there are more than the `known_jobs` the user was told about.
pub fn delete_stuck_run(repo: &str, id: u64, known_jobs: u64) -> Result<()> {
    let path = format!("repos/{repo}/actions/runs/{id}");
    let run: RunStatus = serde_json::from_slice(&gh_api(&path)?)
        .with_context(|| format!("unexpected JSON from {path}"))?;
    if run.status != "queued" {
        bail!("it is not queued any more ({})", run.status);
    }
    let jobs = count_jobs(repo, id)?;
    if jobs > known_jobs {
        bail!("it has {jobs} job(s), try K first");
    }
    gh_api_method("DELETE", &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use chrono::{DateTime, Utc};

    use super::{PAGE_SIZE, Run, RunsResponse, Sample, collect, is_stuck_error};

    /// Run number `id`, created `id` seconds after the epoch.
    fn run(id: u64) -> Run {
        let created_at = DateTime::from_timestamp(i64::try_from(id).unwrap(), 0).unwrap();
        Run {
            id,
            created_at,
            repo: "uutils/coreutils".to_owned(),
            ..Run::default()
        }
    }

    /// Collects from a fake GitHub holding the runs `1..=total`, with its
    /// 1000-result limit. Returns the sample and the number of calls.
    fn collect_from(total: u64, max_pages: u32) -> (Sample, usize) {
        let calls = RefCell::new(0);
        let sample = collect(max_pages, |before: Option<DateTime<Utc>>, page| {
            *calls.borrow_mut() += 1;
            let newest = before.map_or(total, |before| {
                total.min(u64::try_from(before.timestamp()).unwrap())
            });
            let skipped = u64::from((page - 1) * PAGE_SIZE);
            let workflow_runs = if page > 10 {
                Vec::new()
            } else {
                (1..=newest)
                    .rev()
                    .skip(usize::try_from(skipped).unwrap())
                    .take(PAGE_SIZE as usize)
                    .map(run)
                    .collect()
            };
            Ok(RunsResponse {
                total_count: newest,
                workflow_runs,
            })
        })
        .unwrap();
        (sample, calls.into_inner())
    }

    fn has(sample: &Sample, id: u64) -> bool {
        sample.runs.iter().any(|run| run.id == id)
    }

    #[test]
    fn a_short_queue_is_read_entirely_with_as_few_calls_as_possible() {
        for (total, calls) in [(0, 1), (42, 1), (100, 1), (101, 2), (400, 4)] {
            let (sample, used) = collect_from(total, 4);
            assert_eq!(sample.runs.len() as u64, total);
            assert_eq!(used, calls, "{total} runs");
            assert!(sample.oldest_known);
        }
    }

    #[test]
    fn a_long_queue_keeps_its_newest_and_oldest_runs() {
        for max_pages in [2, 4] {
            let (sample, calls) = collect_from(950, max_pages);
            assert_eq!(sample.total, 950);
            assert_eq!(calls, max_pages as usize);
            assert!(has(&sample, 1) && has(&sample, 950));
        }
    }

    #[test]
    fn the_oldest_run_is_found_past_the_1000_results_limit() {
        for total in [1001, 1725, 4000] {
            let (sample, _) = collect_from(total, 4);
            assert_eq!(sample.total, total);
            assert!(sample.oldest_known);
            assert!(has(&sample, 1) && has(&sample, total), "{total} runs");

            let mut ids: Vec<u64> = sample.runs.iter().map(|run| run.id).collect();
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), sample.runs.len(), "a run is listed twice");
        }
    }

    #[test]
    fn an_endless_queue_is_given_up_on_and_says_so() {
        let (sample, calls) = collect_from(20_000, 4);
        assert!(!sample.oldest_known);
        assert!(calls < 20);
    }

    #[test]
    fn stuck_runs_are_recognised_from_the_cancel_error() {
        for (reason, stuck) in [
            ("that has not been queued yet", true),
            ("that is not in progress", true),
            ("that is completed", false),
        ] {
            let error = anyhow::anyhow!("gh: Cannot cancel a workflow run {reason}. (HTTP 409)");
            assert_eq!(is_stuck_error(&error), stuck, "{reason}");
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
