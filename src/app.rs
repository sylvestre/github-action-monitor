//! Application state: what we display and how it is refreshed.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};

use crate::github::{Run, Snapshot, snapshot};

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

pub struct App {
    pub repo: String,
    pub interval: Duration,
    pub snapshot: Option<Snapshot>,
    pub error: Option<String>,
    pub loading: bool,
    pub paused: bool,
    pub pane: Pane,
    pub selected: usize,
    pub history: VecDeque<u64>,
    pub status: Option<String>,
    last_refresh: Instant,
    results: Receiver<Result<Snapshot, String>>,
    requests: Sender<String>,
}

impl App {
    pub fn new(repo: String, interval: Duration) -> Self {
        let (requests, jobs) = channel::<String>();
        let (answers, results) = channel::<Result<Snapshot, String>>();

        thread::spawn(move || {
            while let Ok(repo) = jobs.recv() {
                let result = snapshot(&repo).map_err(|error| format!("{error:#}"));
                if answers.send(result).is_err() {
                    break;
                }
            }
        });

        let mut app = Self {
            repo,
            interval,
            snapshot: None,
            error: None,
            loading: false,
            paused: false,
            pane: Pane::Workflows,
            selected: 0,
            history: VecDeque::with_capacity(HISTORY_LEN),
            status: None,
            last_refresh: Instant::now(),
            results,
            requests,
        };
        app.refresh();
        app
    }

    pub fn refresh(&mut self) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.last_refresh = Instant::now();
        if self.requests.send(self.repo.clone()).is_err() {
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

        if !self.paused && !self.loading && self.last_refresh.elapsed() >= self.interval {
            self.refresh();
        }
    }

    pub fn next_refresh_in(&self) -> Duration {
        self.interval.saturating_sub(self.last_refresh.elapsed())
    }

    pub fn workflow_stats(&self) -> Vec<WorkflowStat> {
        self.snapshot.as_ref().map_or_else(Vec::new, |snapshot| {
            workflow_stats(&snapshot.queued, &snapshot.in_progress, Utc::now())
        })
    }

    /// Queued runs, oldest first - the ones actually blocking the queue.
    pub fn queued_by_age(&self) -> Vec<&Run> {
        let mut runs: Vec<&Run> = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.queued.iter().collect())
            .unwrap_or_default();
        runs.sort_by_key(|run| run.created_at);
        runs
    }

    pub fn running_by_age(&self) -> Vec<&Run> {
        let mut runs: Vec<&Run> = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.in_progress.iter().collect())
            .unwrap_or_default();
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
        match self.pane {
            Pane::Workflows => None,
            Pane::Queued => self
                .queued_by_age()
                .get(self.selected)
                .map(|run| run.html_url.clone()),
            Pane::Running => self
                .running_by_age()
                .get(self.selected)
                .map(|run| run.html_url.clone()),
        }
    }

    pub fn open_selected(&mut self) {
        let Some(url) = self.selected_url() else {
            self.status = Some("nothing to open in this pane".into());
            return;
        };
        self.status = match std::process::Command::new("xdg-open").arg(&url).spawn() {
            Ok(_) => Some(format!("opened {url}")),
            Err(error) => Some(format!("could not open browser: {error}")),
        };
    }
}

/// Groups runs per workflow, busiest first.
pub fn workflow_stats(queued: &[Run], running: &[Run], now: DateTime<Utc>) -> Vec<WorkflowStat> {
    let mut stats: Vec<WorkflowStat> = Vec::new();

    for (runs, is_queued) in [(queued, true), (running, false)] {
        for run in runs {
            let age = run.waiting_for(now);
            if let Some(stat) = stats.iter_mut().find(|stat| stat.name == run.workflow()) {
                if is_queued {
                    stat.queued += 1;
                } else {
                    stat.running += 1;
                }
                stat.oldest = stat.oldest.max(age);
            } else {
                stats.push(WorkflowStat {
                    name: run.workflow().to_owned(),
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
mod tests {
    use super::{Pane, format_age, workflow_stats};
    use crate::github::Run;
    use chrono::{DateTime, TimeDelta, Utc};

    fn run(workflow: &str, minutes_ago: i64) -> Run {
        let created_at: DateTime<Utc> =
            DateTime::from_timestamp(1_700_000_000, 0).unwrap() - TimeDelta::minutes(minutes_ago);
        Run {
            name: Some(workflow.to_owned()),
            display_title: None,
            head_branch: None,
            event: None,
            html_url: String::new(),
            created_at,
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

        let stats = workflow_stats(&queued, &running, now());
        let names: Vec<&str> = stats.iter().map(|stat| stat.name.as_str()).collect();
        assert_eq!(names, ["CICD", "Docs", "Fuzzing"]);

        assert_eq!(stats[0].queued, 2);
        assert_eq!(stats[0].running, 1);
        assert_eq!(stats[0].oldest, TimeDelta::minutes(90));
        assert_eq!(stats[1].queued, 0);
        assert_eq!(stats[1].running, 1);
    }

    #[test]
    fn a_run_without_a_workflow_name_still_gets_a_row() {
        let mut anonymous = run("x", 1);
        anonymous.name = None;
        let stats = workflow_stats(&[anonymous], &[], now());
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].name, "(unnamed workflow)");
    }

    #[test]
    fn panes_cycle_in_both_directions() {
        for pane in [Pane::Workflows, Pane::Queued, Pane::Running] {
            assert_eq!(pane.next().previous(), pane);
            assert_eq!(pane.next().next().next(), pane);
        }
    }
}
