//! How long to wait before the next `/agent` poll.

use std::collections::BTreeSet;
use std::time::Duration;

/// Polls one second apart after new work appears, before backing off.
pub const QUICK_POLLS: u32 = 10;
const QUICK: Duration = Duration::from_secs(1);

/// Poll every second for a short burst after the backend lists a runner this
/// agent has not seen yet (more jobs of the same workflow tend to follow),
/// then double the delay back up to the normal interval. An idle agent, or
/// one whose listed work is unchanged, polls at the normal interval, so it
/// adds no load beyond a bounded burst per new piece of work.
pub struct PollPace {
    normal: Duration,
    last: BTreeSet<String>,
    quick_left: u32,
    current: Duration,
}

impl PollPace {
    pub fn new(normal: Duration) -> Self {
        Self {
            normal,
            last: BTreeSet::new(),
            quick_left: 0,
            current: normal,
        }
    }

    /// Delay before the next poll, given the runner names the last poll
    /// listed to provision (empty when it listed none or failed).
    pub fn next(&mut self, listed: &BTreeSet<String>) -> Duration {
        if listed.iter().any(|n| !self.last.contains(n)) {
            self.quick_left = QUICK_POLLS;
        }
        self.last = listed.clone();
        if listed.is_empty() {
            self.quick_left = 0;
        }
        if self.quick_left > 0 {
            self.quick_left -= 1;
            self.current = QUICK.min(self.normal);
        } else {
            self.current = (self.current * 2).min(self.normal);
        }
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NORMAL: Duration = Duration::from_secs(5);
    const S: fn(u64) -> Duration = Duration::from_secs;

    fn names(n: &[&str]) -> BTreeSet<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn idle_agent_polls_at_the_normal_interval() {
        let mut p = PollPace::new(NORMAL);
        for _ in 0..20 {
            assert_eq!(p.next(&names(&[])), NORMAL);
        }
    }

    #[test]
    fn new_work_polls_again_after_one_second() {
        let mut p = PollPace::new(NORMAL);
        assert_eq!(p.next(&names(&["r1"])), S(1));
        assert_eq!(p.next(&names(&["r1", "r2"])), S(1));
    }

    #[test]
    fn empty_queue_backs_off_to_the_normal_interval() {
        let mut p = PollPace::new(NORMAL);
        p.next(&names(&["r1"]));
        assert_eq!(p.next(&names(&[])), S(2));
        assert_eq!(p.next(&names(&[])), S(4));
        assert_eq!(p.next(&names(&[])), NORMAL);
        assert_eq!(p.next(&names(&[])), NORMAL);
    }

    /// A runner that stays listed (e.g. a long Windows provision in flight)
    /// must not keep the agent polling every second.
    #[test]
    fn unchanged_work_stops_fast_polling_after_a_bounded_burst() {
        let mut p = PollPace::new(NORMAL);
        let w = names(&["r1"]);
        let fast = (0..30).take_while(|_| p.next(&w) == S(1)).count();
        assert_eq!(fast, QUICK_POLLS as usize);
        assert_eq!(p.next(&w), S(4));
        assert_eq!(p.next(&w), NORMAL);
        // Something new arrives: fast again.
        assert_eq!(p.next(&names(&["r1", "r2"])), S(1));
    }

    #[test]
    fn a_normal_interval_below_one_second_is_never_slowed_down() {
        let mut p = PollPace::new(Duration::from_millis(500));
        assert_eq!(p.next(&names(&["r1"])), Duration::from_millis(500));
        assert_eq!(p.next(&names(&[])), Duration::from_millis(500));
    }
}
