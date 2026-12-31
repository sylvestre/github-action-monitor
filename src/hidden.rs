//! Runs the user does not want to see any more: the ones stuck in the queue that
//! GitHub refuses both to cancel and to delete.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::github::{Run, Snapshot};

/// A repository (`owner/name`) and a run id.
type Key = (String, u64);

/// The hidden runs, remembered in a file with one `owner/name id` per line.
#[derive(Debug, Default)]
pub struct Hidden {
    runs: HashSet<Key>,
    /// `None` keeps them in memory only.
    path: Option<PathBuf>,
}

impl Hidden {
    /// Reads the runs hidden by the previous sessions.
    pub fn load() -> Result<Self> {
        default_path().map_or_else(|| Ok(Self::default()), Self::load_from)
    }

    fn load_from(path: PathBuf) -> Result<Self> {
        Ok(Self {
            runs: read(&path)?,
            path: Some(path),
        })
    }

    pub fn hide(&mut self, hidden: &[Run]) -> Result<()> {
        self.update(|runs| {
            runs.extend(hidden.iter().map(|run| (run.repo.clone(), run.id)));
        })
    }

    pub fn show(&mut self, shown: &[Run]) -> Result<()> {
        self.update(|runs| {
            for run in shown {
                runs.remove(&(run.repo.clone(), run.id));
            }
        })
    }

    /// Changes the list and saves it, starting from the file: another instance
    /// may have changed it in the meantime.
    fn update(&mut self, change: impl FnOnce(&mut HashSet<Key>)) -> Result<()> {
        let Some(path) = &self.path else {
            change(&mut self.runs);
            return Ok(());
        };
        let mut runs = read(path)?;
        change(&mut runs);
        write(path, &runs)?;
        self.runs = runs;
        Ok(())
    }

    /// Takes the hidden runs out of the queue of `snapshot`.
    pub fn take_from(&self, snapshot: &mut Snapshot) -> Vec<Run> {
        let (hidden, queued): (Vec<Run>, Vec<Run>) = std::mem::take(&mut snapshot.queued)
            .into_iter()
            .partition(|run| self.runs.contains(&(run.repo.clone(), run.id)));
        snapshot.queued = queued;
        snapshot.queued_total = snapshot.queued_total.saturating_sub(hidden.len() as u64);
        hidden
    }
}

fn default_path() -> Option<PathBuf> {
    let set = |name| env::var_os(name).filter(|value| !value.is_empty());
    let state = if let Some(dir) = set("XDG_STATE_HOME").or_else(|| set("LOCALAPPDATA")) {
        PathBuf::from(dir)
    } else {
        env::home_dir()?.join(".local").join("state")
    };
    Some(state.join("github-action-monitor").join("hidden-runs"))
}

fn read(path: &Path) -> Result<HashSet<Key>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    Ok(text
        .lines()
        .filter_map(|line| {
            let (repo, id) = line.trim().split_once(' ')?;
            Some((repo.to_owned(), id.parse().ok()?))
        })
        .collect())
}

fn write(path: &Path, runs: &HashSet<Key>) -> Result<()> {
    let mut lines: Vec<String> = runs
        .iter()
        .map(|(repo, id)| format!("{repo} {id}\n"))
        .collect();
    lines.sort();
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(path, lines.concat()))
        .with_context(|| format!("could not write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::Hidden;
    use crate::app::tests::{recent_run, snapshot_of};

    #[test]
    fn hidden_runs_are_remembered_and_leave_the_queue() {
        let dir = std::env::temp_dir().join(format!("gam-hidden-{}", std::process::id()));
        let path = dir.join("state").join("hidden-runs");
        let (stuck, other) = (recent_run(1, "Docs", 9), recent_run(2, "CICD", 5));

        // No file yet, nor directory.
        let mut hidden = Hidden::load_from(path.clone()).unwrap();
        let mut concurrent = Hidden::load_from(path.clone()).unwrap();
        hidden.hide(std::slice::from_ref(&stuck)).unwrap();
        concurrent.hide(&[recent_run(3, "Docs", 1)]).unwrap();

        let reloaded = Hidden::load_from(path.clone()).unwrap();
        assert_eq!(reloaded.runs.len(), 2);
        let mut snapshot = snapshot_of(vec![stuck.clone(), other], vec![]);
        let taken = reloaded.take_from(&mut snapshot);
        assert_eq!(taken.iter().map(|run| run.id).collect::<Vec<_>>(), [1]);
        assert_eq!(snapshot.queued_total, 1);
        assert_eq!(snapshot.queued[0].id, 2);

        hidden.show(&[stuck]).unwrap();
        assert_eq!(Hidden::load_from(path).unwrap().runs.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
