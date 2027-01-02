//! When a render worker that crashed is started again.

use std::time::Duration;

/// How long after the first, the second and every later crash in a row.
const DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];
/// Crashes this close together are in a row, and [`TOO_MANY`] of them give up.
const WINDOW: Duration = Duration::from_secs(5 * 60);
const TOO_MANY: usize = 3;
/// How long giving up lasts.
const REST: Duration = Duration::from_secs(10 * 60);

/// What to do about a worker that is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Next {
    After(Duration),
    GiveUp,
}

/// The crashes so far. Times are since any fixed moment.
#[derive(Debug, Default)]
pub(super) struct Life {
    /// Those of the last [`WINDOW`].
    recent: Vec<Duration>,
    in_a_row: usize,
    given_up: Option<Duration>,
}

impl Life {
    pub fn crashed(&mut self, now: Duration) -> Next {
        self.recent.retain(|at| now.saturating_sub(*at) <= WINDOW);
        if self.recent.is_empty() {
            self.in_a_row = 0;
        }
        self.recent.push(now);
        self.in_a_row += 1;
        if self.recent.len() >= TOO_MANY {
            self.given_up = Some(now);
            return Next::GiveUp;
        }
        Next::After(DELAYS[self.in_a_row.min(DELAYS.len()) - 1])
    }

    /// Whether another try is due after giving up.
    pub fn retry(&mut self, now: Duration) -> Next {
        match self.given_up {
            Some(at) if now.saturating_sub(at) < REST => Next::GiveUp,
            _ => {
                self.given_up = None;
                Next::After(Duration::ZERO)
            }
        }
    }

    /// The avatar's files changed, which may have been what crashed it.
    pub fn changed(&mut self) {
        *self = Self::default();
    }

    /// When giving up ends.
    pub fn rests_until(&self) -> Option<Duration> {
        self.given_up.map(|at| at + REST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn restarts_after_1_5_and_30_s() {
        let mut life = Life::default();
        // Never three in 5 minutes, never 5 minutes without one.
        assert_eq!(life.crashed(s(0)), Next::After(s(1)));
        assert_eq!(life.crashed(s(200)), Next::After(s(5)));
        assert_eq!(life.crashed(s(400)), Next::After(s(30)));
        assert_eq!(life.crashed(s(600)), Next::After(s(30)));
    }

    #[test]
    fn three_crashes_in_5_minutes_give_up() {
        let mut life = Life::default();
        life.crashed(s(10));
        life.crashed(s(100));
        assert_eq!(life.crashed(s(309)), Next::GiveUp);
        assert_eq!(life.retry(s(310)), Next::GiveUp);
    }

    #[test]
    fn a_crash_long_after_starts_over_at_1_s() {
        let mut life = Life::default();
        life.crashed(s(0));
        life.crashed(s(10));
        assert_eq!(life.crashed(s(311)), Next::After(s(1)));
    }

    #[test]
    fn a_change_or_10_minutes_allow_another_try() {
        let gave_up = || {
            let mut life = Life::default();
            for at in 0..3 {
                life.crashed(s(at));
            }
            assert_eq!(life.retry(s(601)), Next::GiveUp);
            life
        };
        let mut life = gave_up();
        assert_eq!(life.retry(s(602)), Next::After(s(0)));
        assert_eq!(life.crashed(s(603)), Next::After(s(1)));
        let mut life = gave_up();
        life.changed();
        assert_eq!(life.retry(s(3)), Next::After(s(0)));
        assert_eq!(life.crashed(s(4)), Next::After(s(1)));
    }
}
