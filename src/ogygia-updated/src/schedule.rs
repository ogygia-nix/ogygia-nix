//! When the daemon next runs a cycle on its own.

use std::time::Duration;
use std::time::Instant;

use chrono::DateTime;
use chrono::Utc;
use rand::RngExt;

use crate::canary::CanaryState;
use crate::config::DaemonConfig;
use crate::engine::Trigger;

/// Tracks when the tracked branch is next due a check, however many control
/// requests are served in between.
pub struct Schedule {
    next_check: Instant,
    /// When the last cycle to check the tracked branch started.
    last_check: Option<DateTime<Utc>>,
}

impl Schedule {
    /// The first check is due once the initial delay has passed.
    pub fn new(config: &DaemonConfig, now: Instant) -> Self {
        Self {
            next_check: now + Duration::from_secs(config.initial_delay_seconds),
            last_check: None,
        }
    }

    /// Record that a cycle for `trigger` started at `started` and finished at
    /// `now`. Only one that checked the tracked branch puts off the next check.
    pub fn ran(
        &mut self,
        config: &DaemonConfig,
        trigger: &Trigger,
        started: DateTime<Utc>,
        now: Instant,
    ) {
        match trigger {
            Trigger::Scheduled | Trigger::Manual => {
                self.next_check = now + interval(config);
                self.last_check = Some(started);
            }
            Trigger::StartCanary { .. } => {}
        }
    }

    /// How long to wait for a request before running a scheduled cycle:
    /// until the next check, or an active canary's deadline if sooner. A
    /// deadline that had passed when the last check started did not end the
    /// canary then, so it is retried at the next check rather than at once.
    pub fn wait(&self, canary: Option<&CanaryState>, now: Instant, utc: DateTime<Utc>) -> Duration {
        let until_check = self.next_check.saturating_duration_since(now);
        match canary {
            Some(CanaryState::Active {
                expires_at: Some(deadline),
                ..
            }) if self.last_check.is_none_or(|last| last < *deadline) => {
                until_check.min((*deadline - utc).to_std().unwrap_or(Duration::ZERO))
            }
            _ => until_check,
        }
    }
}

/// The gap between scheduled cycles, with jitter applied.
fn interval(config: &DaemonConfig) -> Duration {
    let jitter = match config.jitter_seconds {
        0 => 0,
        bound => rand::rng().random_range(0..bound),
    };
    Duration::from_secs(config.interval_seconds + jitter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canary::CanaryHold;
    use crate::canary::CanaryTarget;

    const MINUTE: Duration = Duration::from_secs(60);

    fn config() -> DaemonConfig {
        DaemonConfig {
            initial_delay_seconds: 15 * 60,
            interval_seconds: 60 * 60,
            jitter_seconds: 0,
            ..DaemonConfig::default()
        }
    }

    fn utc() -> DateTime<Utc> {
        "2026-07-17T00:00:00Z".parse().unwrap()
    }

    fn canary(expires_at: DateTime<Utc>) -> CanaryState {
        CanaryState::Active {
            target: CanaryTarget::Pinned {
                branch: "canary".to_string(),
                commit: "abc".to_string(),
            },
            expires_at: Some(expires_at),
            hold: CanaryHold::Persistent,
        }
    }

    #[test]
    fn waiting_again_does_not_restart_the_delay() {
        let start = Instant::now();
        let mut schedule = Schedule::new(&config(), start);
        // A status query waits again without a cycle having run.
        assert_eq!(schedule.wait(None, start, utc()), 15 * MINUTE);
        assert_eq!(schedule.wait(None, start + 10 * MINUTE, utc()), 5 * MINUTE);

        let checked = start + 15 * MINUTE;
        schedule.ran(&config(), &Trigger::Scheduled, utc(), checked);
        assert_eq!(schedule.wait(None, checked + 59 * MINUTE, utc()), MINUTE);
        assert_eq!(
            schedule.wait(None, checked + 61 * MINUTE, utc()),
            Duration::ZERO
        );
    }

    #[test]
    fn a_canary_request_does_not_put_off_the_next_check() {
        let start = Instant::now();
        let mut schedule = Schedule::new(&config(), start);
        let trigger = Trigger::StartCanary {
            branch: "canary".to_string(),
            timeout: None,
            persist: false,
            allow_backwards: false,
        };
        schedule.ran(&config(), &trigger, utc(), start + 10 * MINUTE);
        assert_eq!(schedule.wait(None, start + 10 * MINUTE, utc()), 5 * MINUTE);
    }

    #[test]
    fn a_canary_deadline_shortens_the_wait() {
        let start = Instant::now();
        let schedule = Schedule::new(&config(), start);
        let soon = canary(utc() + chrono::Duration::minutes(5));
        assert_eq!(schedule.wait(Some(&soon), start, utc()), 5 * MINUTE);
        let later = canary(utc() + chrono::Duration::minutes(50));
        assert_eq!(schedule.wait(Some(&later), start, utc()), 15 * MINUTE);
        let lapsed = canary(utc() - chrono::Duration::minutes(5));
        assert_eq!(schedule.wait(Some(&lapsed), start, utc()), Duration::ZERO);
    }

    #[test]
    fn a_canary_that_could_not_be_reverted_waits_for_the_next_check() {
        let start = Instant::now();
        let mut schedule = Schedule::new(&config(), start);
        let deadline = utc();
        let canary = canary(deadline);

        // Started just before the deadline, so the canary was rightly held.
        let before = deadline - chrono::Duration::seconds(1);
        schedule.ran(&config(), &Trigger::Scheduled, before, start);
        assert_eq!(
            schedule.wait(Some(&canary), start, deadline),
            Duration::ZERO
        );

        // Started at the deadline, so the revert was tried and failed.
        schedule.ran(&config(), &Trigger::Scheduled, deadline, start);
        assert_eq!(schedule.wait(Some(&canary), start, deadline), 60 * MINUTE);
    }
}
