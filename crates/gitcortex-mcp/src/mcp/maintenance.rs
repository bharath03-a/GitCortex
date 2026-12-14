//! Retry policy and last-attempt status for daemon branch cleanup.
use std::{
    sync::{Mutex, TryLockError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const BASE_PERIOD: Duration = Duration::from_secs(5 * 60);
/// Retention is daily; keep its Git and store work out of startup, when
/// attached worktree daemons would otherwise all run it at once.
pub const INITIAL_DELAY: Duration = BASE_PERIOD;
pub const MAX_BACKOFF: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Completed { dropped: usize },
    SkippedNotDue,
    SkippedBusy,
    Failed(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub last_attempt_unix: Option<u64>,
    pub last_outcome: Option<Outcome>,
    pub consecutive_failures: u32,
}

impl Status {
    /// Returns the updated status and the delay before the next attempt.
    pub fn record(&self, outcome: Outcome, now_unix: u64) -> (Self, Duration) {
        let consecutive_failures = match outcome {
            Outcome::Failed(_) => self.consecutive_failures.saturating_add(1),
            Outcome::Completed { .. } => 0,
            // Skips say nothing about whether cleanup itself works.
            Outcome::SkippedNotDue | Outcome::SkippedBusy => self.consecutive_failures,
        };
        let attempted = !matches!(outcome, Outcome::SkippedNotDue);
        let next = Self {
            last_attempt_unix: if attempted {
                Some(now_unix)
            } else {
                self.last_attempt_unix
            },
            last_outcome: Some(outcome),
            consecutive_failures,
        };
        let delay = retry_delay(next.consecutive_failures);
        (next, delay)
    }
}

pub fn retry_delay(consecutive_failures: u32) -> Duration {
    let factor = 1u32
        .checked_shl(consecutive_failures.min(16))
        .unwrap_or(u32::MAX);
    BASE_PERIOD.saturating_mul(factor).min(MAX_BACKOFF)
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Run `work` only if the store is free and cleanup is due; never waits on an
/// active owner. Due-ness is checked under the lock so concurrent periodic and
/// shutdown attempts cannot both run.
pub fn attempt_with_store<S>(
    store: &Mutex<S>,
    due: impl FnOnce(&S) -> bool,
    work: impl FnOnce(&mut S) -> anyhow::Result<usize>,
) -> Outcome {
    let mut guard = match store.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => return Outcome::SkippedBusy,
        Err(TryLockError::Poisoned(_)) => return Outcome::Failed("store lock poisoned".to_owned()),
    };
    if !due(&guard) {
        return Outcome::SkippedNotDue;
    }
    match work(&mut guard) {
        Ok(dropped) => Outcome::Completed { dropped },
        Err(error) => Outcome::Failed(failure_category(&error)),
    }
}

/// Error chains can carry repository paths in context; logs must not.
pub fn failure_category(error: &anyhow::Error) -> String {
    match error.root_cause().downcast_ref::<std::io::Error>() {
        Some(io) => format!("branch cleanup failed: io {}", io.kind()),
        None => "branch cleanup failed".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_owner_is_explicit_skip_without_running_work() {
        let store = Mutex::new(0u32);
        let _held = store.lock().expect("hold");
        let outcome = attempt_with_store(
            &store,
            |_| panic!("due checked under lock"),
            |_| panic!("must not run"),
        );
        assert_eq!(outcome, Outcome::SkippedBusy);
    }

    #[test]
    fn not_due_is_checked_under_the_lock_and_skips_work() {
        let store = Mutex::new(7u32);
        let outcome = attempt_with_store(&store, |n| *n == 0, |_| panic!("must not run"));
        assert_eq!(outcome, Outcome::SkippedNotDue);
    }

    #[test]
    fn free_store_runs_work_and_reports_failures() {
        let store = Mutex::new(0u32);
        let ok = attempt_with_store(
            &store,
            |_| true,
            |n| {
                *n += 1;
                Ok(3)
            },
        );
        assert_eq!(ok, Outcome::Completed { dropped: 3 });
        let failed =
            attempt_with_store(&store, |_| true, |_| anyhow::bail!("inventory unavailable"));
        assert_eq!(failed, Outcome::Failed("branch cleanup failed".to_owned()));
    }

    #[test]
    fn failure_outcome_omits_context_paths() {
        let store = Mutex::new(0u32);
        let path = "/home/alice/secret-repo/.git";
        let failed = attempt_with_store(
            &store,
            |_| true,
            |_| {
                let io = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
                Err(anyhow::Error::new(io).context(format!("reading {path}")))
            },
        );
        let Outcome::Failed(message) = failed else {
            panic!("expected failure, got {failed:?}");
        };
        assert!(!message.contains(path), "{message}");
        assert!(!message.contains("alice"), "{message}");
        assert_eq!(message, "branch cleanup failed: io entity not found");
    }

    #[test]
    fn failures_back_off_exponentially_and_are_bounded() {
        assert_eq!(retry_delay(0), BASE_PERIOD);
        assert_eq!(retry_delay(1), BASE_PERIOD * 2);
        assert_eq!(retry_delay(3), BASE_PERIOD * 8);
        assert_eq!(retry_delay(u32::MAX), MAX_BACKOFF);
    }

    #[test]
    fn status_tracks_last_attempt_and_resets_on_success() {
        let (s, d) = Status::default().record(Outcome::Failed("x".into()), 100);
        assert_eq!(
            (s.last_attempt_unix, s.consecutive_failures, d),
            (Some(100), 1, BASE_PERIOD * 2)
        );
        let (s, d) = s.record(Outcome::SkippedBusy, 200);
        assert_eq!(
            (s.last_attempt_unix, s.consecutive_failures, d),
            (Some(200), 1, BASE_PERIOD * 2)
        );
        let (s, _) = s.record(Outcome::SkippedNotDue, 300);
        assert_eq!(s.last_attempt_unix, Some(200));
        assert_eq!(s.last_outcome, Some(Outcome::SkippedNotDue));
        let (s, d) = s.record(Outcome::Completed { dropped: 0 }, 400);
        assert_eq!(
            (s.last_attempt_unix, s.consecutive_failures, d),
            (Some(400), 0, BASE_PERIOD)
        );
    }
}
