//! Application state: what we display and how it is refreshed.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};

use crate::github::{Run, Snapshot, Target, cancel_run, snapshot};

/// Number of samples kept for the queue-size sparkline.
const HISTORY_LEN: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Workflows,
    Queued,
    Running,
}

impl Pane {
    pub fn next(self) -> Self {
        match self {
            Self::Workflows => Self::Queued,
            Self::Queued => Self::Running,
            Self::Running => Self::Workflows,
        }
    }

    pub fn previous(self) -> Self {
        self.next().next()
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Workflows => "Workflows",
            Self::Queued => "Queued runs",
            Self::Running => "Running",
        }
    }
}

/// One row of the per-workflow breakdown.
pub struct WorkflowStat {
    pub name: String,
    pub queued: usize,
    pub running: usize,
    pub oldest: TimeDelta,
}

/// A cancellation waiting for the user to confirm it.
pub struct Pending {
    /// The runs to kill, as `(repository, run id)` - a single confirmation may
    /// span several repositories when a whole owner is watched.
    pub runs: Vec<(String, u64)>,
    pub label: String,
    pub force: bool,
}

impl Pending {
    pub fn question(&self) -> String {
        let verb = if self.force { "force-cancel" } else { "cancel" };
        match self.runs.len() {
            1 => format!("{verb} {}?", self.label),
            count => format!("{verb} {count} runs of {}?", self.label),
        }
    }
}

type SnapshotSender = Sender<Result<Snapshot, String>>;

pub struct App {
    pub target: Target,
    pub interval: Duration,
    pub snapshot: Option<Snapshot>,
    pub error: Option<String>,
    pub loading: bool,
    pub paused: bool,
    pub pane: Pane,
    pub selected: usize,
    pub history: VecDeque<u64>,
    pub status: Option<String>,
    pub pending: Option<Pending>,
    last_refresh: Instant,
    results: Receiver<Result<Snapshot, String>>,
    requests: Sender<Target>,
    kills: Receiver<Result<String, String>>,
    kills_done: Sender<Result<String, String>>,
}

impl App {
    pub fn new(target: Target, interval: Duration) -> Self {
        let (mut app, jobs, answers) = Self::idle(target, interval);

        thread::spawn(move || {
            while let Ok(target) = jobs.recv() {
                let result = snapshot(&target).map_err(|error| format!("{error:#}"));
                if answers.send(result).is_err() {
                    break;
                }
            }
        });

        app.refresh();
        app
    }

    /// An app that fetches nothing by itself, with the two ends its refresh
    /// worker needs: where the requests arrive, and where the snapshots go.
    fn idle(target: Target, interval: Duration) -> (Self, Receiver<Target>, SnapshotSender) {
        let (requests, jobs) = channel::<Target>();
        let (answers, results) = channel::<Result<Snapshot, String>>();
        let (kills_done, kills) = channel::<Result<String, String>>();

        let app = Self {
            target,
            interval,
            snapshot: None,
            error: None,
            loading: false,
            paused: false,
            pane: Pane::Workflows,
            selected: 0,
            history: VecDeque::with_capacity(HISTORY_LEN),
            status: None,
            pending: None,
            last_refresh: Instant::now(),
            results,
            requests,
            kills,
            kills_done,
        };
        (app, jobs, answers)
    }

    pub fn refresh(&mut self) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.last_refresh = Instant::now();
        if self.requests.send(self.target.clone()).is_err() {
            self.loading = false;
            self.error = Some("the refresh worker died".into());
        }
    }

    /// Picks up a finished refresh and starts a new one when the interval elapsed.
    pub fn tick(&mut self) {
        while let Ok(result) = self.results.try_recv() {
            self.loading = false;
            match result {
                Ok(snapshot) => {
                    if self.history.len() == HISTORY_LEN {
                        self.history.pop_front();
                    }
                    self.history.push_back(snapshot.queued_total);
                    self.snapshot = Some(snapshot);
                    self.error = None;
                }
                Err(message) => self.error = Some(message),
            }
            self.clamp_selection();
        }

        while let Ok(result) = self.kills.try_recv() {
            match result {
                Ok(message) => {
                    self.status = Some(message);
                    self.refresh();
                }
                Err(message) => self.status = Some(format!("cancel failed: {message}")),
            }
        }

        if !self.paused && !self.loading && self.last_refresh.elapsed() >= self.interval {
            self.refresh();
        }
    }

    pub fn next_refresh_in(&self) -> Duration {
        self.interval.saturating_sub(self.last_refresh.elapsed())
    }

    pub fn workflow_stats(&self) -> Vec<WorkflowStat> {
        self.snapshot.as_ref().map_or_else(Vec::new, |snapshot| {
            workflow_stats(
                &snapshot.queued,
                &snapshot.in_progress,
                Utc::now(),
                self.target.is_owner(),
            )
        })
    }

    /// Queued runs, oldest first - the ones actually blocking the queue.
    pub fn queued_by_age(&self) -> Vec<&Run> {
        let mut runs: Vec<&Run> = self
            .snapshot
            .iter()
            .flat_map(|snapshot| &snapshot.queued)
            .collect();
        runs.sort_by_key(|run| run.created_at);
        runs
    }

    pub fn running_by_age(&self) -> Vec<&Run> {
        let mut runs: Vec<&Run> = self
            .snapshot
            .iter()
            .flat_map(|snapshot| &snapshot.in_progress)
            .collect();
        runs.sort_by_key(|run| run.created_at);
        runs
    }

    pub fn oldest_queued(&self) -> Option<TimeDelta> {
        let now = Utc::now();
        self.queued_by_age().first().map(|run| run.waiting_for(now))
    }

    fn pane_len(&self) -> usize {
        match self.pane {
            Pane::Workflows => self.workflow_stats().len(),
            Pane::Queued => self.queued_by_age().len(),
            Pane::Running => self.running_by_age().len(),
        }
    }

    fn clamp_selection(&mut self) {
        self.selected = self.selected.min(self.pane_len().saturating_sub(1));
    }

    pub fn select_pane(&mut self, pane: Pane) {
        self.pane = pane;
        self.selected = 0;
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.pane_len();
        if len == 0 {
            return;
        }
        let step = delta.unsigned_abs();
        self.selected = if delta >= 0 {
            self.selected.saturating_add(step).min(len - 1)
        } else {
            self.selected.saturating_sub(step)
        };
    }

    pub fn select_edge(&mut self, last: bool) {
        self.selected = if last {
            self.pane_len().saturating_sub(1)
        } else {
            0
        };
    }

    /// URL of the currently highlighted row, if it points at a run.
    pub fn selected_url(&self) -> Option<String> {
        self.selected_run().map(|run| run.html_url.clone())
    }

    /// Asks for confirmation before cancelling what is currently highlighted:
    /// one run in the run panes, every sampled queued run of a workflow otherwise.
    pub fn request_kill(&mut self, force: bool) {
        self.pending = match self.pane {
            Pane::Workflows => {
                let with_repo = self.target.is_owner();
                self.workflow_stats().get(self.selected).map(|stat| {
                    let name = stat.name.clone();
                    Pending {
                        runs: self
                            .snapshot
                            .iter()
                            .flat_map(|snapshot| {
                                snapshot
                                    .queued
                                    .iter()
                                    .filter(|run| run.group_key(with_repo) == name)
                                    .map(|run| (run.repo.clone(), run.id))
                            })
                            .collect(),
                        label: name,
                        force,
                    }
                })
            }
            Pane::Queued | Pane::Running => self.selected_run().map(|run| Pending {
                runs: vec![(run.repo.clone(), run.id)],
                label: format!("{} on {}", run.workflow(), run.branch()),
                force,
            }),
        };

        if self
            .pending
            .as_ref()
            .is_some_and(|kill| kill.runs.is_empty())
        {
            self.pending = None;
            self.status = Some("no queued run to cancel here".into());
        }
    }

    pub fn dismiss_kill(&mut self) {
        self.pending = None;
        self.status = Some("cancelled - nothing was killed".into());
    }

    pub fn confirm_kill(&mut self) {
        let Some(kill) = self.pending.take() else {
            return;
        };
        let done = self.kills_done.clone();
        self.status = Some(format!("cancelling {} run(s)...", kill.runs.len()));

        thread::spawn(move || {
            let total = kill.runs.len();
            let mut failures = Vec::new();
            for (repo, id) in kill.runs {
                if let Err(error) = cancel_run(&repo, id, kill.force) {
                    failures.push(format!("{repo}#{id}: {error:#}"));
                }
            }
            let message = if failures.is_empty() {
                Ok(format!("cancelled {total} run(s) of {}", kill.label))
            } else {
                Err(format!(
                    "{}/{total} failed - {}",
                    failures.len(),
                    failures.join("; ")
                ))
            };
            let _ = done.send(message);
        });
    }

    fn selected_run(&self) -> Option<&Run> {
        let runs = match self.pane {
            Pane::Workflows => return None,
            Pane::Queued => self.queued_by_age(),
            Pane::Running => self.running_by_age(),
        };
        runs.get(self.selected).copied()
    }

    pub fn open_selected(&mut self) {
        let Some(url) = self.selected_url() else {
            self.status = Some("nothing to open in this pane".into());
            return;
        };
        self.status = match open::that_detached(&url) {
            Ok(()) => Some(format!("opened {url}")),
            Err(error) => Some(format!("could not open browser: {error}")),
        };
    }
}

/// Groups runs per workflow, busiest first.
pub fn workflow_stats(
    queued: &[Run],
    running: &[Run],
    now: DateTime<Utc>,
    with_repo: bool,
) -> Vec<WorkflowStat> {
    let mut stats: Vec<WorkflowStat> = Vec::new();

    for (runs, is_queued) in [(queued, true), (running, false)] {
        for run in runs {
            let age = run.waiting_for(now);
            let key = run.group_key(with_repo);
            if let Some(stat) = stats.iter_mut().find(|stat| stat.name == key) {
                if is_queued {
                    stat.queued += 1;
                } else {
                    stat.running += 1;
                }
                stat.oldest = stat.oldest.max(age);
            } else {
                stats.push(WorkflowStat {
                    name: key,
                    queued: usize::from(is_queued),
                    running: usize::from(!is_queued),
                    oldest: age,
                });
            }
        }
    }

    stats.sort_by(|a, b| {
        (b.queued + b.running)
            .cmp(&(a.queued + a.running))
            .then_with(|| a.name.cmp(&b.name))
    });
    stats
}

/// `1d 4h`, `12m 03s`, ... - short enough for a table cell.
pub fn format_age(delta: TimeDelta) -> String {
    let seconds = delta.num_seconds().max(0);
    let (days, hours, minutes) = (
        seconds / 86_400,
        (seconds % 86_400) / 3600,
        (seconds % 3600) / 60,
    );
    if days > 0 {
        format!("{days}d {hours:02}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else {
        format!("{minutes}m {:02}s", seconds % 60)
    }
}

pub fn age_of(created_at: DateTime<Utc>) -> TimeDelta {
    Utc::now() - created_at
}

#[cfg(test)]
pub mod tests {
    use std::time::Duration;

    use super::{App, Pane, Pending, format_age, workflow_stats};
    use crate::github::{Run, Snapshot, Target};
    use chrono::{DateTime, Local, TimeDelta, Utc};

    /// An app showing `result`, that never talks to GitHub.
    pub fn app_with(target: Target, result: Result<Snapshot, String>) -> App {
        let (mut app, _jobs, answers) = App::idle(target, Duration::from_hours(1));
        answers.send(result).unwrap();
        app.tick();
        app
    }

    pub fn snapshot_of(queued: Vec<Run>, in_progress: Vec<Run>) -> Snapshot {
        Snapshot {
            fetched_at: Local::now(),
            queued_total: queued.len() as u64,
            in_progress_total: in_progress.len() as u64,
            queued,
            in_progress,
            runners: Vec::new(),
            queued_truncated: false,
            repos: 1,
            failures: Vec::new(),
        }
    }

    /// A run of `workflow` triggered `minutes_ago` before the actual time.
    pub fn recent_run(id: u64, workflow: &str, minutes_ago: i64) -> Run {
        Run {
            id,
            created_at: Utc::now() - TimeDelta::minutes(minutes_ago),
            ..run(workflow, 0)
        }
    }

    fn run(workflow: &str, minutes_ago: i64) -> Run {
        let created_at: DateTime<Utc> =
            DateTime::from_timestamp(1_700_000_000, 0).unwrap() - TimeDelta::minutes(minutes_ago);
        Run {
            id: 1,
            name: Some(workflow.to_owned()),
            display_title: None,
            head_branch: None,
            event: None,
            html_url: String::new(),
            created_at,
            repo: "uutils/coreutils".to_owned(),
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    #[test]
    fn age_is_rendered_with_the_two_biggest_units() {
        assert_eq!(format_age(TimeDelta::seconds(7)), "0m 07s");
        assert_eq!(format_age(TimeDelta::seconds(754)), "12m 34s");
        assert_eq!(format_age(TimeDelta::minutes(185)), "3h 05m");
        assert_eq!(format_age(TimeDelta::hours(51)), "2d 03h");
        // A clock skew must not produce a negative duration.
        assert_eq!(format_age(TimeDelta::seconds(-42)), "0m 00s");
    }

    #[test]
    fn workflows_are_grouped_and_sorted_by_activity() {
        let queued = vec![run("CICD", 30), run("CICD", 90), run("Fuzzing", 5)];
        let running = vec![run("CICD", 10), run("Docs", 200)];

        let stats = workflow_stats(&queued, &running, now(), false);
        let names: Vec<&str> = stats.iter().map(|stat| stat.name.as_str()).collect();
        assert_eq!(names, ["CICD", "Docs", "Fuzzing"]);

        assert_eq!(stats[0].queued, 2);
        assert_eq!(stats[0].running, 1);
        assert_eq!(stats[0].oldest, TimeDelta::minutes(90));
        assert_eq!(stats[1].queued, 0);
        assert_eq!(stats[1].running, 1);
    }

    #[test]
    fn watching_an_owner_groups_per_repository() {
        let mut other = run("CICD", 20);
        other.repo = "uutils/findutils".into();
        let queued = vec![run("CICD", 30), other];

        let stats = workflow_stats(&queued, &[], now(), true);
        let names: Vec<&str> = stats.iter().map(|stat| stat.name.as_str()).collect();
        assert_eq!(names, ["coreutils / CICD", "findutils / CICD"]);
        assert_eq!(stats[0].queued, 1);
        assert_eq!(stats[1].queued, 1);
    }

    #[test]
    fn a_run_without_a_workflow_name_still_gets_a_row() {
        let mut anonymous = run("x", 1);
        anonymous.name = None;
        let stats = workflow_stats(&[anonymous], &[], now(), false);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].name, "(unnamed workflow)");
    }

    #[test]
    fn the_confirmation_says_what_is_about_to_die() {
        let one = Pending {
            runs: vec![("uutils/coreutils".into(), 42)],
            label: "Fuzzing on topic-branch".into(),
            force: false,
        };
        assert_eq!(one.question(), "cancel Fuzzing on topic-branch?");

        let many = Pending {
            runs: vec![
                ("uutils/coreutils".into(), 1),
                ("uutils/findutils".into(), 2),
                ("uutils/diffutils".into(), 3),
            ],
            label: "Benchmarks".into(),
            force: true,
        };
        assert_eq!(many.question(), "force-cancel 3 runs of Benchmarks?");
    }

    #[test]
    fn panes_cycle_in_both_directions() {
        for pane in [Pane::Workflows, Pane::Queued, Pane::Running] {
            assert_eq!(pane.next().previous(), pane);
            assert_eq!(pane.next().next().next(), pane);
        }
    }
}
