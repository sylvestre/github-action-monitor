//! Is the queue draining, how fast, and how long until it is empty?

use std::collections::VecDeque;
use std::fmt;

use chrono::{DateTime, Local, TimeDelta};

/// The speed is measured over this much time...
const WINDOW: TimeDelta = TimeDelta::minutes(30);
/// ... and not shown before that much.
const MIN_SPAN: TimeDelta = TimeDelta::minutes(15);
/// Smaller changes over the window are noise.
const MIN_CHANGE: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trend {
    Steady,
    Growing { per_hour: i64 },
    Draining { per_hour: i64, left: TimeDelta },
}

impl fmt::Display for Trend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Steady => write!(f, "steady"),
            Self::Growing { per_hour } => write!(f, "growing by {per_hour}/h"),
            Self::Draining { per_hour, left } => {
                write!(f, "draining by {per_hour}/h, ~{} left", format_left(*left))
            }
        }
    }
}

/// A single unit: this is an estimate, more digits would be misleading.
fn format_left(left: TimeDelta) -> String {
    let minutes = left.num_minutes();
    if minutes < 90 {
        format!("{}m", minutes.max(1))
    } else if minutes < 48 * 60 {
        format!("{}h", (minutes + 30) / 60)
    } else {
        format!("{}d", (minutes + 12 * 60) / (24 * 60))
    }
}

/// The latest sizes of the queue.
#[derive(Debug, Default)]
pub struct Samples {
    sizes: VecDeque<(DateTime<Local>, i64)>,
    /// The repositories that could not be read: their runs are not counted.
    unreadable: Vec<String>,
}

impl Samples {
    pub fn push(&mut self, at: DateTime<Local>, size: u64, mut unreadable: Vec<String>) {
        unreadable.sort();
        let clock_went_back = self.sizes.back().is_some_and(|(last, _)| at < *last);
        // The sizes are only comparable when they cover the same repositories.
        if clock_went_back || unreadable != self.unreadable {
            self.sizes.clear();
            self.unreadable = unreadable;
        }
        self.sizes
            .push_back((at, i64::try_from(size).unwrap_or(i64::MAX)));
        // Keep one sample at least as old as the window, whatever the interval is.
        while self
            .sizes
            .get(1)
            .is_some_and(|(old, _)| at - *old >= WINDOW)
        {
            self.sizes.pop_front();
        }
    }

    /// Leaves out the runs that the user started to remove at `since`: they say
    /// nothing about how fast the queue drains.
    pub fn removed(&mut self, count: usize, since: DateTime<Local>) {
        let count = i64::try_from(count).unwrap_or(0);
        // Those taken in the meantime saw an unknown part of the removal.
        self.sizes.retain(|(at, _)| *at < since);
        for (_, size) in &mut self.sizes {
            *size -= count;
        }
    }

    /// The trend, for a queue that has `waiting` runs left. `None` when it is
    /// empty, or when it was not watched for long enough.
    pub fn trend(&self, waiting: u64) -> Option<Trend> {
        let (start, before) = self.sizes.front()?;
        let (end, after) = self.sizes.back()?;
        let span = *end - *start;
        let waiting = i32::try_from(waiting).ok().filter(|waiting| *waiting > 0)?;
        if span < MIN_SPAN {
            return None;
        }

        let change = after - before;
        let per_hour = |count: i64| (count * 3600 + span.num_seconds() / 2) / span.num_seconds();
        Some(
            if change.abs() < MIN_CHANGE || per_hour(change.abs()) == 0 {
                Trend::Steady
            } else if change > 0 {
                Trend::Growing {
                    per_hour: per_hour(change),
                }
            } else {
                Trend::Draining {
                    per_hour: per_hour(-change),
                    left: TimeDelta::seconds(
                        span.num_seconds().saturating_mul(waiting.into()) / -change,
                    ),
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Samples, Trend};
    use chrono::{Local, TimeDelta};

    /// Samples taken at `(minute, size)`.
    fn samples(sizes: &[(i64, u64)]) -> Samples {
        let start = Local::now();
        let mut samples = Samples::default();
        for (minute, size) in sizes {
            samples.push(start + TimeDelta::minutes(*minute), *size, vec![]);
        }
        samples
    }

    fn shown(sizes: &[(i64, u64)]) -> Option<String> {
        let waiting = sizes.last().unwrap().1;
        samples(sizes).trend(waiting).map(|trend| trend.to_string())
    }

    #[test]
    fn the_trend_says_when_the_queue_will_be_empty() {
        for (sizes, expected) in [
            ([(0, 120), (30, 100)], "draining by 40/h, ~3h left"),
            ([(0, 1772), (30, 1752)], "draining by 40/h, ~44h left"),
            ([(0, 1772), (30, 1762)], "draining by 20/h, ~4d left"),
            ([(0, 60), (20, 40)], "draining by 60/h, ~40m left"),
            ([(0, 100), (30, 106)], "growing by 12/h"),
            ([(0, 100), (30, 98)], "steady"),
        ] {
            assert_eq!(shown(&sizes).as_deref(), Some(expected));
        }
    }

    #[test]
    fn nothing_is_said_too_early_or_about_an_empty_queue() {
        assert_eq!(shown(&[(0, 100)]), None);
        assert_eq!(shown(&[(0, 100), (14, 50)]), None);
        assert_eq!(shown(&[(0, 100), (30, 0)]), None);
        assert_eq!(Samples::default().trend(5), None);
    }

    #[test]
    fn only_the_last_half_hour_counts() {
        // It used to grow fast.
        let sizes = [(0, 10), (30, 500), (45, 490), (60, 480)];
        assert_eq!(shown(&sizes).unwrap(), "draining by 40/h, ~12h left");
        // Long intervals still work.
        let sizes = [(0, 300), (120, 200), (240, 100)];
        assert_eq!(shown(&sizes).unwrap(), "draining by 50/h, ~2h left");
    }

    #[test]
    fn runs_removed_by_the_user_do_not_look_like_progress() {
        let mut samples = samples(&[(0, 100), (20, 100)]);
        let now = Local::now();
        // A long cancellation, with a refresh in the middle.
        samples.push(now + TimeDelta::minutes(25), 70, vec![]);
        samples.removed(50, now + TimeDelta::minutes(24));
        samples.push(now + TimeDelta::minutes(30), 50, vec![]);
        assert_eq!(samples.trend(50), Some(Trend::Steady));
    }

    #[test]
    fn the_measure_restarts_when_a_repository_becomes_unreadable() {
        let mut samples = samples(&[(0, 500), (20, 500)]);
        let later = Local::now() + TimeDelta::minutes(30);
        samples.push(later, 100, vec!["a/b".into()]);
        assert_eq!(samples.trend(100), None);
        samples.push(later + TimeDelta::minutes(20), 100, vec!["a/b".into()]);
        assert_eq!(samples.trend(100), Some(Trend::Steady));
    }
}
