//! Application state: what we display and how it is refreshed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeDelta, Utc};

use crate::details::{self, Details};
use crate::github::{
    Run, Snapshot, Target, cancel_run, count_jobs, delete_stuck_run, is_stuck_error,
    is_undeletable_error, snapshot,
};
use crate::hidden::Hidden;
use crate::trend::{Samples, Trend};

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

/// What a row stands for, to find it again once a refresh moved it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RowId {
    Workflow(String),
    Run(String, u64),
}

/// A run may have no job yet because it was just triggered: only those queued for
/// longer than this can be deleted.
const MIN_GHOST_AGE: TimeDelta = TimeDelta::days(1);

/// What to do with the selected runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Cancel,
    ForceCancel,
    /// Removes a run stuck in the queue, which GitHub refuses to cancel, along
    /// with the logs of its jobs.
    Delete,
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::ForceCancel => "force-cancel",
            Self::Delete => "permanently delete",
        }
    }

    /// `known_jobs` is the number of jobs the user accepted to delete with the run.
    fn apply(self, repo: &str, id: u64, known_jobs: u64) -> Result<(), Failure> {
        let result = match self {
            Self::Cancel => cancel_run(repo, id, false),
            Self::ForceCancel => cancel_run(repo, id, true),
            Self::Delete => delete_stuck_run(repo, id, known_jobs),
        };
        result.map_err(|error| {
            if is_undeletable_error(&error) {
                return Failure::Undeletable;
            }
            if !is_stuck_error(&error) {
                return Failure::Other(format!("{error:#}"));
            }
            // Only a refused force-cancel proves that nothing else is left to try.
            let jobs = (self == Self::ForceCancel)
                .then(|| count_jobs(repo, id).ok())
                .flatten();
            Failure::Stuck { jobs }
        })
    }
}

/// Why an action failed on a run.
enum Failure {
    /// GitHub will never cancel it. `jobs` is set when it can be deleted with them.
    Stuck {
        jobs: Option<u64>,
    },
    /// GitHub refuses to delete it too.
    Undeletable,
    Other(String),
}

/// How a confirmed action ended.
struct Outcome {
    message: String,
    /// Number of runs successfully cancelled or deleted.
    done: usize,
    /// When it started, if it was about queued runs.
    queue_changed_since: Option<DateTime<Local>>,
    /// Runs that no longer exist, to drop without waiting for a refresh.
    deleted: Vec<(String, u64)>,
    /// Runs that even a force-cancel cannot stop, with their number of jobs.
    stuck: Vec<((String, u64), u64)>,
    /// False when nothing was changed on GitHub.
    refresh: bool,
}

/// A cancellation waiting for the user to confirm it.
pub struct Pending {
    /// The runs to kill, as `(repository, run id)` - a single confirmation may
    /// span several repositories when a whole owner is watched.
    pub runs: Vec<(String, u64)>,
    pub label: String,
    pub action: Action,
    /// For a deletion, how many jobs each run is known to have, if any.
    jobs: HashMap<(String, u64), u64>,
    /// Selected runs that are too recent to be deleted.
    too_recent: usize,
}

impl Pending {
    pub fn question(&self) -> String {
        let verb = self.action.verb();
        let what = match self.runs.len() {
            1 => self.label.clone(),
            count => format!("{count} runs of {}", self.label),
        };
        let logs = match self.jobs.values().sum::<u64>() {
            0 => String::new(),
            jobs => format!(" and the logs of {jobs} job(s)"),
        };
        let left_out = match self.too_recent {
            0 => String::new(),
            count => format!(" ({count} queued for less than a day left out)"),
        };
        format!("{verb} {what}{logs}?{left_out}")
    }
}

/// The window about a single run.
pub struct Inspected {
    pub run: Run,
    /// `None` until GitHub answered.
    pub details: Option<Details>,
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
    /// The rows selected together with shift, if any. They are remembered by what
    /// they stand for: a refresh must not bring another run into the selection.
    marked: HashSet<RowId>,
    /// Where that selection started.
    anchor: Option<RowId>,
    pub history: VecDeque<u64>,
    samples: Samples,
    pub status: Option<String>,
    pub pending: Option<Pending>,
    pub inspected: Option<Inspected>,
    last_refresh: Instant,
    results: Receiver<Result<Snapshot, String>>,
    requests: Sender<Target>,
    hidden: Hidden,
    /// The hidden runs of the current snapshot, taken out of its queue.
    pub hidden_runs: Vec<Run>,
    /// Runs GitHub refused to force-cancel, with their number of jobs.
    stuck: HashMap<(String, u64), u64>,
    kills: Receiver<Outcome>,
    kills_done: Sender<Outcome>,
    details: Receiver<(u64, Details)>,
    details_done: Sender<(u64, Details)>,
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

        match Hidden::load() {
            Ok(hidden) => app.hidden = hidden,
            Err(error) => app.status = Some(format!("{error:#}")),
        }
        app.refresh();
        app
    }

    /// An app that fetches nothing by itself, with the two ends its refresh
    /// worker needs: where the requests arrive, and where the snapshots go.
    fn idle(target: Target, interval: Duration) -> (Self, Receiver<Target>, SnapshotSender) {
        let (requests, jobs) = channel::<Target>();
        let (answers, results) = channel::<Result<Snapshot, String>>();
        let (kills_done, kills) = channel::<Outcome>();
        let (details_done, details) = channel();

        let app = Self {
            target,
            interval,
            snapshot: None,
            error: None,
            loading: false,
            paused: false,
            pane: Pane::Workflows,
            selected: 0,
            marked: HashSet::new(),
            anchor: None,
            history: VecDeque::with_capacity(HISTORY_LEN),
            samples: Samples::default(),
            status: None,
            pending: None,
            inspected: None,
            last_refresh: Instant::now(),
            results,
            requests,
            hidden: Hidden::default(),
            hidden_runs: Vec::new(),
            stuck: HashMap::new(),
            kills,
            kills_done,
            details,
            details_done,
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
                Ok(mut snapshot) => {
                    // Hidden runs count here: hiding one does not drain the queue.
                    self.samples.push(
                        snapshot.fetched_at,
                        snapshot.queued_total,
                        snapshot.unreadable_repos(),
                    );
                    let hidden_runs = self.hidden.take_from(&mut snapshot);
                    if self.history.len() == HISTORY_LEN {
                        self.history.pop_front();
                    }
                    self.history.push_back(snapshot.queued_total);
                    let selected = self.selected_row();
                    self.hidden_runs = hidden_runs;
                    self.snapshot = Some(snapshot);
                    self.error = None;
                    self.reselect(selected);
                }
                Err(message) => self.error = Some(message),
            }
        }

        while let Ok(outcome) = self.kills.try_recv() {
            self.status = Some(outcome.message);
            self.forget(&outcome.deleted);
            if let Some(since) = outcome.queue_changed_since
                && outcome.done > 0
            {
                self.samples.removed(outcome.done, since);
            }
            self.stuck.extend(outcome.stuck);
            if outcome.refresh {
                self.refresh();
            }
        }

        while let Ok((id, details)) = self.details.try_recv() {
            // The window may have been closed, or be about another run by now.
            if let Some(inspected) = &mut self.inspected
                && inspected.run.id == id
            {
                inspected.details = Some(details);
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
        runs.sort_by_key(|run| run.since());
        runs
    }

    pub fn running_by_age(&self) -> Vec<&Run> {
        let mut runs: Vec<&Run> = self
            .snapshot
            .iter()
            .flat_map(|snapshot| &snapshot.in_progress)
            .collect();
        runs.sort_by_key(|run| run.since());
        runs
    }

    /// Where the queue is going, once it was watched for long enough.
    pub fn trend(&self) -> Option<Trend> {
        self.samples.trend(self.snapshot.as_ref()?.queued_total)
    }

    pub fn oldest_queued(&self) -> Option<TimeDelta> {
        let now = Utc::now();
        self.queued_by_age().first().map(|run| run.waiting_for(now))
    }

    /// Drops deleted runs from the current snapshot.
    fn forget(&mut self, deleted: &[(String, u64)]) {
        let selected = self.selected_row();
        if let Some(snapshot) = &mut self.snapshot {
            let before = snapshot.queued.len();
            snapshot.queued.retain(|run| {
                !deleted
                    .iter()
                    .any(|(repo, id)| *id == run.id && *repo == run.repo)
            });
            let dropped = (before - snapshot.queued.len()) as u64;
            snapshot.queued_total = snapshot.queued_total.saturating_sub(dropped);
        }
        self.reselect(selected);
    }

    /// What the rows of the current pane stand for, in display order.
    fn rows(&self) -> Vec<RowId> {
        if self.pane == Pane::Workflows {
            self.workflow_stats()
                .into_iter()
                .map(|stat| RowId::Workflow(stat.name))
                .collect()
        } else {
            self.pane_runs()
                .into_iter()
                .map(|run| RowId::Run(run.repo.clone(), run.id))
                .collect()
        }
    }

    fn selected_row(&self) -> Option<RowId> {
        self.rows().into_iter().nth(self.selected)
    }

    /// Keeps the highlight on the same workflow or run after a refresh, or as
    /// close as possible when that row is gone.
    fn reselect(&mut self, row: Option<RowId>) {
        let rows = self.rows();
        self.selected = row
            .and_then(|row| rows.iter().position(|other| *other == row))
            .unwrap_or(self.selected)
            .min(rows.len().saturating_sub(1));

        if !self.marked.is_empty() {
            self.marked.retain(|row| rows.contains(row));
            // The highlight must not end up on a row the next key would not touch.
            if !rows
                .get(self.selected)
                .is_some_and(|row| self.marked.contains(row))
                && let Some(first) = rows.iter().position(|row| self.marked.contains(row))
            {
                self.selected = first;
            }
        }
    }

    pub fn select_pane(&mut self, pane: Pane) {
        self.pane = pane;
        self.selected = 0;
        self.clear_marks();
    }

    /// Back to a single selected row. Returns false if it was already the case.
    pub fn clear_marks(&mut self) -> bool {
        self.anchor = None;
        let had_marks = !self.marked.is_empty();
        self.marked.clear();
        had_marks
    }

    /// Positions of the rows selected with shift.
    pub fn marked_rows(&self) -> HashSet<usize> {
        if self.marked.is_empty() {
            return HashSet::new();
        }
        self.rows()
            .iter()
            .enumerate()
            .filter(|(_, row)| self.marked.contains(row))
            .map(|(index, _)| index)
            .collect()
    }

    /// Moves the highlight by `delta` rows; `extend` selects all the rows on the way.
    pub fn move_selection(&mut self, delta: isize, extend: bool) {
        let step = delta.unsigned_abs();
        let target = if delta >= 0 {
            self.selected.saturating_add(step)
        } else {
            self.selected.saturating_sub(step)
        };
        self.go_to(target, extend);
    }

    pub fn select_edge(&mut self, last: bool, extend: bool) {
        self.go_to(if last { usize::MAX } else { 0 }, extend);
    }

    fn go_to(&mut self, target: usize, extend: bool) {
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let from = self.selected;
        self.selected = target.min(rows.len() - 1);
        if !extend {
            self.clear_marks();
            return;
        }

        let anchor = self
            .anchor
            .as_ref()
            .and_then(|anchor| rows.iter().position(|row| row == anchor))
            .unwrap_or(from);
        self.anchor = rows.get(anchor).cloned();
        let range = anchor.min(self.selected)..=anchor.max(self.selected);
        self.marked = rows[range].iter().cloned().collect();
    }

    /// The runs of the current pane to act on: those selected with shift, or else
    /// the highlighted one.
    fn target_runs(&self) -> Vec<&Run> {
        let marked = self.marked_rows();
        self.pane_runs()
            .into_iter()
            .enumerate()
            .filter(|(index, _)| {
                if marked.is_empty() {
                    *index == self.selected
                } else {
                    marked.contains(index)
                }
            })
            .map(|(_, run)| run)
            .collect()
    }

    /// URL of the run in the window, or else of the highlighted row if it points at a run.
    pub fn selected_url(&self) -> Option<String> {
        self.inspected
            .as_ref()
            .map(|inspected| &inspected.run)
            .or_else(|| self.selected_run())
            .map(|run| run.html_url.clone())
    }

    /// Asks for confirmation before cancelling what is currently selected: runs in
    /// the run panes, every sampled queued run of the workflows otherwise.
    pub fn request_kill(&mut self, action: Action) {
        let (runs, label) = if self.pane == Pane::Workflows {
            let marked = self.marked_rows();
            let names: Vec<String> = self
                .workflow_stats()
                .into_iter()
                .enumerate()
                .filter(|(index, _)| {
                    if marked.is_empty() {
                        *index == self.selected
                    } else {
                        marked.contains(index)
                    }
                })
                .map(|(_, stat)| stat.name)
                .collect();
            let with_repo = self.target.is_owner();
            let runs = self
                .snapshot
                .iter()
                .flat_map(|snapshot| &snapshot.queued)
                .filter(|run| names.contains(&run.group_key(with_repo)))
                .collect();
            let label = match names.as_slice() {
                [name] => name.clone(),
                names => format!("{} workflows", names.len()),
            };
            (runs, label)
        } else {
            let runs = self.target_runs();
            let label = label_of(&runs);
            (runs, label)
        };

        if runs.is_empty() {
            self.status = Some("no queued run to cancel here".into());
            return;
        }
        self.pending = Some(Pending {
            runs: keys_of(&runs),
            label,
            action,
            jobs: HashMap::new(),
            too_recent: 0,
        });
    }

    /// Asks for confirmation before deleting the selected runs. Only from the
    /// queue, and never a whole workflow: there is no way back.
    pub fn request_delete(&mut self) {
        if self.pane != Pane::Queued || self.selected_run().is_none() {
            self.status = Some("select a run in the Queued pane to delete it".into());
            return;
        }
        let now = Utc::now();
        let (old, recent): (Vec<&Run>, Vec<&Run>) = self
            .target_runs()
            .into_iter()
            .partition(|run| run.waiting_for(now) >= MIN_GHOST_AGE);
        if old.is_empty() {
            self.status = Some("only runs queued for over a day can be deleted".into());
            return;
        }

        let runs = keys_of(&old);
        let jobs = runs
            .iter()
            .filter_map(|key| Some((key.clone(), *self.stuck.get(key)?)))
            .collect();
        self.pending = Some(Pending {
            label: label_of(&old),
            runs,
            action: Action::Delete,
            jobs,
            too_recent: recent.len(),
        });
    }

    /// Hides the selected queued runs, in the next sessions too.
    pub fn hide_selected(&mut self) {
        if self.pane != Pane::Queued || self.selected_run().is_none() {
            self.status = Some("select a run in the Queued pane to hide it".into());
            return;
        }
        let runs: Vec<Run> = self.target_runs().into_iter().cloned().collect();
        self.status = Some(match (self.hidden.hide(&runs), runs.as_slice()) {
            (Err(error), _) => format!("{error:#}"),
            (Ok(()), [run]) => format!(
                "{} on {} is hidden, U shows it again",
                run.workflow(),
                run.branch()
            ),
            (Ok(()), runs) => format!("{} runs are hidden, U shows them again", runs.len()),
        });
        if let Some(snapshot) = &mut self.snapshot {
            self.hidden_runs.extend(self.hidden.take_from(snapshot));
        }
        self.reselect(None);
    }

    /// Shows the hidden runs of the current queue again.
    pub fn show_hidden(&mut self) {
        let selected = self.selected_row();
        self.status = Some(match self.hidden.show(&self.hidden_runs) {
            Ok(()) => {
                let count = self.hidden_runs.len();
                if let Some(snapshot) = &mut self.snapshot {
                    snapshot.queued_total += count as u64;
                    snapshot.queued.append(&mut self.hidden_runs);
                }
                format!("{count} hidden run(s) shown again")
            }
            Err(error) => format!("{error:#}"),
        });
        self.reselect(selected);
    }

    pub fn dismiss_kill(&mut self) {
        self.pending = None;
        self.status = Some("dismissed - nothing was changed".into());
    }

    pub fn confirm_kill(&mut self) {
        let Some(kill) = self.pending.take() else {
            return;
        };
        let done = self.kills_done.clone();
        self.status = Some(format!(
            "{}: {} run(s) in progress...",
            kill.action.verb(),
            kill.runs.len()
        ));

        let queue_changed_since = (self.pane != Pane::Running).then(Local::now);
        thread::spawn(move || {
            let results = kill
                .runs
                .iter()
                .map(|key| {
                    let known_jobs = kill.jobs.get(key).copied().unwrap_or(0);
                    kill.action.apply(&key.0, key.1, known_jobs)
                })
                .collect();
            let _ = done.send(Outcome {
                queue_changed_since,
                ..outcome(kill, results)
            });
        });
    }

    /// The runs listed in the current pane, in display order.
    pub fn pane_runs(&self) -> Vec<&Run> {
        match self.pane {
            Pane::Workflows => Vec::new(),
            Pane::Queued => self.queued_by_age(),
            Pane::Running => self.running_by_age(),
        }
    }

    fn selected_run(&self) -> Option<&Run> {
        self.pane_runs().get(self.selected).copied()
    }

    pub fn open_selected(&mut self) {
        let Some(url) = self.selected_url() else {
            self.status = Some("nothing to open in this pane".into());
            return;
        };
        self.open_url(&url);
    }

    /// Opens the window about the highlighted run.
    pub fn inspect_selected(&mut self) {
        let Some(run) = self.selected_run().cloned() else {
            self.status = Some("select a run in the Queued or Running pane first".into());
            return;
        };
        self.inspected = Some(Inspected {
            run: run.clone(),
            details: None,
        });
        let done = self.details_done.clone();
        thread::spawn(move || {
            let _ = done.send((run.id, details::fetch(&run)));
        });
    }

    /// Opens the pull request of the run in the window.
    pub fn open_pull_request(&mut self) {
        let details = self.inspected.as_ref().map(|run| run.details.as_ref());
        let url = match details {
            Some(Some(Details {
                pull_request: Ok(Some(pull_request)),
                ..
            })) => pull_request.html_url.clone(),
            Some(None) => {
                self.status = Some("still looking for the pull request".into());
                return;
            }
            _ => {
                self.status = Some("no known pull request for this run".into());
                return;
            }
        };
        self.open_url(&url);
    }

    fn open_url(&mut self, url: &str) {
        self.status = match open::that_detached(url) {
            Ok(()) => Some(format!("opened {url}")),
            Err(error) => Some(format!("could not open browser: {error}")),
        };
    }
}

fn keys_of(runs: &[&Run]) -> Vec<(String, u64)> {
    runs.iter().map(|run| (run.repo.clone(), run.id)).collect()
}

/// How to call these runs in a question.
fn label_of(runs: &[&Run]) -> String {
    match runs {
        [run] => format!("{} on {}", run.workflow(), run.branch()),
        _ => "the selection".to_owned(),
    }
}

/// Sums up what happened to each run of `kill`, `results` being in the same order.
fn outcome(kill: Pending, results: Vec<Result<(), Failure>>) -> Outcome {
    let total = kill.runs.len();
    let verb = kill.action.verb();
    let mut done = Vec::new();
    let mut failures = Vec::new();
    let mut stuck = Vec::new();
    let mut stuck_count = 0;
    let mut undeletable = 0;

    for ((repo, id), result) in kill.runs.into_iter().zip(results) {
        match result {
            Ok(()) => done.push((repo, id)),
            Err(Failure::Stuck { jobs }) => {
                stuck_count += 1;
                stuck.extend(jobs.map(|jobs| ((repo, id), jobs)));
            }
            Err(Failure::Undeletable) => undeletable += 1,
            Err(Failure::Other(error)) => failures.push(format!("{repo}#{id}: {error}")),
        }
    }

    // The hint comes first, the footer may be too short for the rest.
    let mut parts = Vec::new();
    if stuck_count > 0 {
        parts.push(format!(
            "{stuck_count} stuck run(s) GitHub refuses to cancel: delete with D in the Queued pane"
        ));
    }
    if undeletable > 0 {
        parts.push(format!(
            "GitHub refuses to delete {undeletable} run(s): contact its support, or hide with H"
        ));
    }
    if !failures.is_empty() {
        parts.push(format!(
            "{verb}: {}/{total} failed - {}",
            failures.len(),
            failures.join("; ")
        ));
    }
    if parts.is_empty() {
        parts.push(format!("{verb}: {total} run(s) of {} done", kill.label));
    }

    Outcome {
        message: parts.join("; "),
        done: done.len(),
        queue_changed_since: None,
        refresh: !done.is_empty(),
        stuck,
        deleted: if kill.action == Action::Delete {
            done
        } else {
            Vec::new()
        },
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

/// The longest wait of a snapshot, or a lower bound when older runs exist that
/// GitHub did not return.
pub fn format_oldest(age: TimeDelta, known: bool) -> String {
    let prefix = if known { "" } else { "over " };
    format!("{prefix}{}", format_age(age))
}

#[cfg(test)]
pub mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use super::{
        Action, App, Failure, Inspected, Pane, Pending, format_age, format_oldest, outcome,
        workflow_stats,
    };
    use crate::details::tests::sample as details_sample;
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
            oldest_known: true,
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

    pub fn refresh_with(app: &mut App, snapshot: Snapshot) {
        let (answers, results) = std::sync::mpsc::channel();
        app.results = results;
        answers.send(Ok(snapshot)).unwrap();
        app.tick();
    }

    #[test]
    fn the_selection_follows_its_run_across_a_refresh() {
        let coreutils = || Target::Repo("uutils/coreutils".into());
        let queued = vec![recent_run(1, "CICD", 30), recent_run(2, "Docs", 20)];
        let mut app = app_with(coreutils(), Ok(snapshot_of(queued, vec![])));
        app.select_pane(Pane::Queued);
        app.select_edge(true, false);
        assert_eq!(app.selected_run().unwrap().id, 2);

        // An older run shows up above it.
        let queued = vec![
            recent_run(3, "Fuzzing", 90),
            recent_run(1, "CICD", 30),
            recent_run(2, "Docs", 20),
        ];
        refresh_with(&mut app, snapshot_of(queued, vec![]));
        assert_eq!(app.selected_run().unwrap().id, 2);

        // It left the queue: the highlight stays within the list.
        refresh_with(
            &mut app,
            snapshot_of(vec![recent_run(1, "CICD", 30)], vec![]),
        );
        assert_eq!(app.selected_run().unwrap().id, 1);

        refresh_with(&mut app, snapshot_of(vec![], vec![]));
        assert!(app.selected_run().is_none());
    }

    #[test]
    fn the_selection_follows_its_workflow_across_a_refresh() {
        let queued = vec![
            recent_run(1, "CICD", 3),
            recent_run(2, "CICD", 2),
            recent_run(3, "Docs", 1),
        ];
        let mut app = app_with(
            Target::Repo("uutils/coreutils".into()),
            Ok(snapshot_of(queued, vec![])),
        );
        app.select_edge(true, false);
        assert_eq!(app.workflow_stats()[app.selected].name, "Docs");

        let queued = vec![
            recent_run(1, "CICD", 3),
            recent_run(3, "Docs", 1),
            recent_run(4, "Docs", 1),
        ];
        refresh_with(&mut app, snapshot_of(queued, vec![]));
        assert_eq!(app.selected, 0);
        assert_eq!(app.workflow_stats()[app.selected].name, "Docs");
    }

    fn queue(runs: Vec<Run>) -> App {
        let target = Target::Repo("uutils/coreutils".into());
        let mut app = app_with(target, Ok(snapshot_of(runs, vec![])));
        app.select_pane(Pane::Queued);
        app
    }

    #[test]
    fn only_an_old_queued_run_can_be_deleted() {
        let mut app = queue(vec![
            recent_run(1, "GnuComment", 60 * 24 * 80),
            recent_run(2, "CICD", 60),
        ]);
        app.request_delete();
        let pending = app.pending.take().unwrap();
        assert_eq!(pending.action, Action::Delete);
        assert_eq!(pending.runs, [("uutils/coreutils".to_owned(), 1)]);
        assert_eq!(pending.question(), "permanently delete GnuComment on -?");

        app.move_selection(1, false);
        app.request_delete();
        assert!(app.pending.is_none());
        assert!(app.status.as_ref().unwrap().contains("over a day"));

        // Never a whole workflow at once.
        app.select_pane(Pane::Workflows);
        app.request_delete();
        assert!(app.pending.is_none());
    }

    fn pending_ids(app: &mut App) -> Vec<u64> {
        let pending = app.pending.take().unwrap();
        pending.runs.iter().map(|(_, id)| *id).collect()
    }

    /// Runs `1..=count`, all queued for days, oldest first.
    fn old_runs(count: u64) -> Vec<Run> {
        (1..=count)
            .map(|id| recent_run(id, "CICD", 60 * 24 * 9 - id.cast_signed()))
            .collect()
    }

    #[test]
    fn details_of_another_run_are_ignored() {
        let mut app = queue(vec![]);
        app.inspect_selected();
        assert!(app.inspected.is_none());

        app.inspected = Some(Inspected {
            run: recent_run(2, "CICD", 5),
            details: None,
        });
        app.details_done.send((1, details_sample())).unwrap();
        app.tick();
        assert!(app.inspected.as_ref().unwrap().details.is_none());
        app.details_done.send((2, details_sample())).unwrap();
        app.tick();
        assert!(app.inspected.as_ref().unwrap().details.is_some());
    }

    #[test]
    fn shift_selects_a_range_that_can_shrink_and_flip() {
        let mut app = queue(old_runs(5));
        app.move_selection(2, false);
        for (delta, expected) in [
            (1, vec![3, 4]),
            (9, vec![3, 4, 5]),
            (-1, vec![3, 4]),
            (-3, vec![1, 2, 3]),
        ] {
            app.move_selection(delta, true);
            app.request_kill(Action::Cancel);
            assert_eq!(pending_ids(&mut app), expected);
        }
        app.select_edge(true, true);
        assert_eq!(app.marked_rows().len(), 3);

        // Moving without shift goes back to a single run.
        app.move_selection(-1, false);
        app.request_kill(Action::Cancel);
        assert_eq!(pending_ids(&mut app), [4]);
    }

    #[test]
    fn a_refresh_never_adds_a_run_to_the_selection() {
        let mut app = queue(old_runs(4));
        app.move_selection(1, false);
        app.move_selection(1, true);

        // One selected run left, others arrived before and between them.
        let mut runs = old_runs(4);
        runs.remove(1);
        runs.push(recent_run(10, "Docs", 60 * 24 * 20));
        runs.push(recent_run(11, "Docs", 60 * 24 * 9 - 2));
        refresh_with(&mut app, snapshot_of(runs, vec![]));
        assert_eq!(app.selected_run().unwrap().id, 3);
        app.request_delete();
        assert_eq!(pending_ids(&mut app), [3]);
    }

    #[test]
    fn deleting_several_runs_leaves_the_recent_ones_out() {
        let mut runs = old_runs(2);
        runs.push(recent_run(3, "Docs", 60));
        let mut app = queue(runs);
        app.stuck.insert(("uutils/coreutils".to_owned(), 2), 4);
        app.select_edge(true, true);
        app.request_delete();
        let question = app.pending.as_ref().unwrap().question();
        assert_eq!(
            question,
            "permanently delete 2 runs of the selection and the logs of 4 job(s)? \
             (1 queued for less than a day left out)"
        );
        assert_eq!(pending_ids(&mut app), [1, 2]);

        // What was deleted leaves the selection, the rest stays selected.
        app.forget(&[("uutils/coreutils".to_owned(), 1)]);
        assert_eq!(app.marked_rows().len(), 2);
        app.hide_selected();
        assert_eq!(app.hidden_runs.len(), 2);
        assert_eq!(app.marked_rows().len(), 0);
    }

    #[test]
    fn several_workflows_are_cancelled_at_once() {
        let mut app = queue(vec![
            recent_run(1, "CICD", 3),
            recent_run(2, "CICD", 2),
            recent_run(3, "Docs", 1),
            recent_run(4, "Fuzzing", 1),
        ]);
        app.select_pane(Pane::Workflows);
        app.move_selection(1, true);
        app.request_kill(Action::Cancel);
        let question = app.pending.as_ref().unwrap().question();
        assert_eq!(question, "cancel 3 runs of 2 workflows?");
        assert_eq!(pending_ids(&mut app), [1, 2, 3]);
    }

    #[test]
    fn deleting_a_run_with_jobs_mentions_their_logs() {
        let mut app = queue(vec![recent_run(1, "Code Quality", 60 * 24 * 55)]);
        app.stuck.insert(("uutils/coreutils".to_owned(), 1), 10);
        app.request_delete();
        let pending = app.pending.take().unwrap();
        assert_eq!(pending.action, Action::Delete);
        assert_eq!(
            pending.question(),
            "permanently delete Code Quality on - and the logs of 10 job(s)?"
        );
    }

    #[test]
    fn a_hidden_run_stays_out_of_the_queue_until_shown_again() {
        let runs = || vec![recent_run(1, "Docs", 900), recent_run(2, "CICD", 5)];
        let mut app = queue(runs());
        app.hide_selected();
        assert_eq!(app.selected_run().unwrap().id, 2);
        assert_eq!(app.oldest_queued().unwrap().num_minutes(), 5);
        assert_eq!(app.workflow_stats().len(), 1);

        refresh_with(&mut app, snapshot_of(runs(), vec![]));
        assert_eq!(app.pane_runs().len(), 1);
        assert_eq!(app.hidden_runs.len(), 1);
        assert_eq!(app.snapshot.as_ref().unwrap().queued_total, 1);

        app.show_hidden();
        assert_eq!(app.pane_runs().len(), 2);
        assert_eq!(app.hidden_runs.len(), 0);
        assert_eq!(app.snapshot.as_ref().unwrap().queued_total, 2);
        assert_eq!(app.selected_run().unwrap().id, 2);
    }

    #[test]
    fn a_deleted_run_leaves_the_list_at_once() {
        let mut app = queue(vec![recent_run(1, "Docs", 9), recent_run(2, "CICD", 5)]);
        app.forget(&[("uutils/coreutils".to_owned(), 1)]);
        assert_eq!(app.snapshot.as_ref().unwrap().queued_total, 1);
        assert_eq!(app.selected_run().unwrap().id, 2);
    }

    #[test]
    fn the_outcome_points_at_the_delete_key_for_stuck_runs() {
        let kill = |action| Pending {
            runs: vec![("a/b".into(), 1), ("a/b".into(), 2)],
            label: "CICD".into(),
            action,
            jobs: HashMap::new(),
            too_recent: 0,
        };
        let stuck = |jobs| Err(Failure::Stuck { jobs });

        let result = outcome(
            kill(Action::ForceCancel),
            vec![stuck(Some(0)), stuck(Some(10))],
        );
        assert_eq!(
            result.stuck,
            [(("a/b".to_owned(), 1), 0), (("a/b".to_owned(), 2), 10)]
        );
        assert!(result.message.starts_with("2 stuck run(s)"));
        assert!(!result.refresh);

        let result = outcome(kill(Action::Cancel), vec![Ok(()), stuck(None)]);
        assert_eq!(result.stuck.len(), 0);
        assert!(result.message.contains("delete with D"));
        assert!(result.refresh && result.deleted.is_empty());

        let result = outcome(
            kill(Action::Delete),
            vec![Ok(()), Err(Failure::Other("it has 3 job(s)".into()))],
        );
        assert_eq!(result.deleted, [("a/b".to_owned(), 1)]);
        let refused = outcome(kill(Action::Delete), vec![Err(Failure::Undeletable)]);
        assert!(refused.message.contains("hide with H"));
        assert!(!refused.refresh);
        assert!(
            result
                .message
                .contains("1/2 failed - a/b#2: it has 3 job(s)")
        );
    }

    #[test]
    fn an_unreachable_oldest_run_gives_a_lower_bound() {
        assert_eq!(format_oldest(TimeDelta::hours(51), true), "2d 03h");
        assert_eq!(format_oldest(TimeDelta::hours(51), false), "over 2d 03h");
    }

    fn run(workflow: &str, minutes_ago: i64) -> Run {
        let created_at: DateTime<Utc> =
            DateTime::from_timestamp(1_700_000_000, 0).unwrap() - TimeDelta::minutes(minutes_ago);
        Run {
            id: 1,
            name: Some(workflow.to_owned()),
            created_at,
            repo: "uutils/coreutils".to_owned(),
            ..Run::default()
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
            action: Action::Cancel,
            jobs: HashMap::new(),
            too_recent: 0,
        };
        assert_eq!(one.question(), "cancel Fuzzing on topic-branch?");

        let many = Pending {
            runs: vec![
                ("uutils/coreutils".into(), 1),
                ("uutils/findutils".into(), 2),
                ("uutils/diffutils".into(), 3),
            ],
            label: "Benchmarks".into(),
            action: Action::ForceCancel,
            jobs: HashMap::new(),
            too_recent: 0,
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
