//! What the list of runs does not say about one of them: its pull request and
//! its jobs. Fetched on demand, as it takes a few calls.

use std::fmt::Write;
use std::thread;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::github::{Account, Run, gh_api};

#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub html_url: String,
    state: String,
    #[serde(default)]
    draft: bool,
    merged_at: Option<String>,
    user: Option<Account>,
    head: Head,
}

#[derive(Debug, Clone, Deserialize)]
struct Head {
    sha: String,
}

impl PullRequest {
    /// `open, by someone`, ...
    pub fn state(&self) -> String {
        let state = if self.merged_at.is_some() {
            "merged"
        } else if self.draft && self.state == "open" {
            "draft"
        } else {
            &self.state
        };
        self.user.as_ref().map_or_else(
            || state.to_owned(),
            |user| format!("{state}, by {}", user.login),
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Job {
    pub name: String,
    status: String,
    conclusion: Option<String>,
    /// The kind of runner it needs.
    #[serde(default)]
    pub labels: Vec<String>,
}

impl Job {
    /// The conclusion of a finished job, or else its status.
    pub fn state(&self) -> &str {
        self.conclusion.as_deref().unwrap_or(&self.status)
    }

    pub fn finished(&self) -> bool {
        self.status == "completed"
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Jobs {
    pub total_count: u64,
    pub jobs: Vec<Job>,
}

impl Jobs {
    /// `3: 2 queued, 1 skipped`
    pub fn summary(&self) -> String {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for job in &self.jobs {
            match counts.iter_mut().find(|(state, _)| *state == job.state()) {
                Some((_, count)) => *count += 1,
                None => counts.push((job.state(), 1)),
            }
        }
        let counts: Vec<String> = counts
            .iter()
            .map(|(state, count)| format!("{count} {state}"))
            .collect();
        format!("{}: {}", self.total_count, counts.join(", "))
    }
}

/// Each part may fail on its own.
#[derive(Debug, Clone)]
pub struct Details {
    pub pull_request: Result<Option<PullRequest>, String>,
    pub jobs: Result<Jobs, String>,
}

pub fn fetch(run: &Run) -> Details {
    thread::scope(|scope| {
        let pull_request = scope.spawn(|| pull_request_of(run));
        let jobs = get(&format!(
            "repos/{}/actions/runs/{}/jobs?per_page=100",
            run.repo, run.id
        ));
        Details {
            pull_request: pull_request
                .join()
                .unwrap_or_else(|_| Ok(None))
                .map_err(|error| format!("{error:#}")),
            jobs: jobs.map_err(|error| format!("{error:#}")),
        }
    })
}

fn get<T: DeserializeOwned>(path: &str) -> Result<T> {
    serde_json::from_slice(&gh_api(path)?).with_context(|| format!("unexpected JSON from {path}"))
}

/// The pull request a run belongs to. The `pull_requests` of a run cannot be used:
/// it is empty when the branch is in a fork, and it lists unrelated pull requests
/// of other forks when it is not.
fn pull_request_of(run: &Run) -> Result<Option<PullRequest>> {
    let Some(path) = pull_request_query(run) else {
        return Ok(None);
    };
    let candidates = get(&path)?;
    Ok(pick(
        candidates,
        run.head_sha.as_deref().unwrap_or_default(),
    ))
}

fn pull_request_query(run: &Run) -> Option<String> {
    let repo = &run.repo;
    if run.event().starts_with("pull_request") {
        let (owner, _) = run.head_repository.as_ref()?.full_name.split_once('/')?;
        let head = percent_encode(&format!("{owner}:{}", run.head_branch.as_deref()?));
        Some(format!("repos/{repo}/pulls?state=all&head={head}"))
    } else if run.event() == "push" {
        let sha = run.head_sha.as_deref()?;
        Some(format!("repos/{repo}/commits/{sha}/pulls"))
    } else {
        // `workflow_run` too: its branch and its commit are those of the default
        // branch, whatever the pull request behind it is.
        None
    }
}

/// A branch may have had several pull requests, listed newest first: prefer the one
/// at this very commit, then the open one.
fn pick(mut candidates: Vec<PullRequest>, sha: &str) -> Option<PullRequest> {
    candidates.sort_by_key(|candidate| (candidate.head.sha != sha, candidate.state != "open"));
    candidates.into_iter().next()
}

/// Branch names may hold characters that mean something in a URL.
fn percent_encode(text: &str) -> String {
    text.bytes().fold(String::new(), |mut encoded, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            encoded.push(byte.into());
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
        encoded
    })
}

#[cfg(test)]
pub mod tests {
    use super::{Details, Jobs, PullRequest, pick, pull_request_query};
    use crate::github::{HeadRepository, Run};

    pub fn sample() -> Details {
        let jobs = r#"{"total_count": 3, "jobs": [
            {"name": "Tests", "status": "queued", "conclusion": null, "labels": ["ubuntu-latest"]},
            {"name": "Lint", "status": "completed", "conclusion": "success", "labels": []},
            {"name": "Docs", "status": "queued", "conclusion": null, "labels": []}]}"#;
        Details {
            pull_request: Ok(Some(pull_request(12210, "open", "abc"))),
            jobs: Ok(serde_json::from_str(jobs).unwrap()),
        }
    }

    fn pull_request(number: u64, state: &str, sha: &str) -> PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": number,
            "title": "dd: fix stdin",
            "html_url": format!("https://github.com/uutils/coreutils/pull/{number}"),
            "state": state,
            "merged_at": null,
            "user": {"login": "someone"},
            "head": {"sha": sha},
        }))
        .unwrap()
    }

    fn run(event: &str) -> Run {
        Run {
            repo: "uutils/coreutils".into(),
            event: Some(event.into()),
            head_branch: Some("fix/a&b#1".into()),
            head_sha: Some("abc".into()),
            head_repository: Some(HeadRepository {
                full_name: "someone/coreutils".into(),
            }),
            ..Run::default()
        }
    }

    #[test]
    fn the_pull_request_is_searched_by_branch_even_from_a_fork() {
        for (event, expected) in [
            (
                "pull_request",
                Some("repos/uutils/coreutils/pulls?state=all&head=someone:fix/a%26b%231"),
            ),
            ("push", Some("repos/uutils/coreutils/commits/abc/pulls")),
            ("workflow_run", None),
            ("schedule", None),
        ] {
            assert_eq!(pull_request_query(&run(event)).as_deref(), expected);
        }
        // The fork was deleted.
        let mut orphan = run("pull_request");
        orphan.head_repository = None;
        assert_eq!(pull_request_query(&orphan), None);
    }

    #[test]
    fn the_pull_request_at_the_same_commit_wins_then_the_open_one() {
        let candidates = || {
            vec![
                pull_request(3, "closed", "ccc"),
                pull_request(2, "open", "bbb"),
                pull_request(1, "closed", "aaa"),
            ]
        };
        assert_eq!(pick(candidates(), "aaa").unwrap().number, 1);
        assert_eq!(pick(candidates(), "zzz").unwrap().number, 2);
        assert!(pick(vec![], "aaa").is_none());
    }

    #[test]
    fn jobs_are_counted_per_state() {
        let jobs: Jobs = sample().jobs.unwrap();
        assert_eq!(jobs.summary(), "3: 2 queued, 1 success");
    }
}
