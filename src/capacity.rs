//! Per-runner backoff for host-at-capacity retries.

use log::{debug, info};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(30);

/// Tracks runners whose last provision attempt was refused because the
/// host was full, and when each may be tried again.
#[derive(Default)]
pub struct CapacityWaits {
    waits: HashMap<String, Wait>,
}

struct Wait {
    failures: u32,
    next_attempt: Instant,
}

impl CapacityWaits {
    /// True when the runner is not waiting, or its backoff has elapsed.
    pub fn ready(&self, runner_name: &str, now: Instant) -> bool {
        self.waits
            .get(runner_name)
            .is_none_or(|w| now >= w.next_attempt)
    }

    /// Record a host-at-capacity refusal for the runner at `now`.
    /// Logs at info only when the runner starts waiting; repeats are debug.
    pub fn record_full(&mut self, runner_name: &str, reason: &str, now: Instant) {
        let wait = self.waits.entry(runner_name.to_string()).or_insert(Wait {
            failures: 0,
            next_attempt: now,
        });
        wait.failures += 1;
        let delay = delay_after(wait.failures);
        wait.next_attempt = now + delay;
        if wait.failures == 1 {
            info!(
                "Runner '{runner_name}' waiting for host capacity: {reason}. Retrying with backoff ({}s doubling, max {}s)",
                FIRST_DELAY.as_secs(),
                MAX_DELAY.as_secs()
            );
        } else {
            debug!(
                "Runner '{runner_name}' still waiting for host capacity: {reason} (attempt {}, next in {}s)",
                wait.failures,
                delay.as_secs()
            );
        }
    }

    /// Drop the wait of every runner the backend no longer lists.
    pub fn retain_listed(&mut self, listed: &std::collections::HashSet<&str>) {
        let gone: Vec<String> = self
            .waits
            .keys()
            .filter(|n| !listed.contains(n.as_str()))
            .cloned()
            .collect();
        for name in gone {
            self.clear(&name, "request withdrawn by the backend");
        }
    }

    /// End the runner's wait (it got capacity, was created, or is gone).
    /// Logs at info only if the runner was waiting.
    pub fn clear(&mut self, runner_name: &str, reason: &str) {
        if let Some(w) = self.waits.remove(runner_name) {
            info!(
                "Runner '{runner_name}' no longer waiting for host capacity ({reason}) after {} refusal(s)",
                w.failures
            );
        }
    }
}

/// Backoff after `failures` consecutive refusals: 1 s, 2 s, 4 s, ... capped.
fn delay_after(failures: u32) -> Duration {
    // Clamp the exponent so 2^n cannot overflow; the cap is reached long before.
    let doublings = failures.saturating_sub(1).min(5);
    (FIRST_DELAY * 2u32.pow(doublings)).min(MAX_DELAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gap between `now` and the earliest instant the runner is ready again.
    fn gap(w: &CapacityWaits, name: &str, now: Instant) -> Duration {
        let mut secs = 0;
        while !w.ready(name, now + Duration::from_secs(secs)) {
            secs += 1;
        }
        Duration::from_secs(secs)
    }

    #[test]
    fn backoff_doubles_from_one_second_and_caps_at_thirty() {
        let mut w = CapacityWaits::default();
        let mut now = Instant::now();
        assert!(w.ready("cirun-a", now), "never-refused runner is ready");

        let mut gaps = Vec::new();
        for _ in 0..8 {
            w.record_full("cirun-a", "CPU exhausted", now);
            let g = gap(&w, "cirun-a", now);
            gaps.push(g.as_secs());
            now += g;
        }
        assert_eq!(gaps, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn clearing_a_wait_resets_the_backoff() {
        let mut w = CapacityWaits::default();
        let now = Instant::now();
        for _ in 0..4 {
            w.record_full("cirun-a", "CPU exhausted", now);
        }
        w.clear("cirun-a", "capacity available");
        assert!(w.ready("cirun-a", now), "cleared runner is ready at once");

        w.record_full("cirun-a", "CPU exhausted", now);
        assert_eq!(gap(&w, "cirun-a", now), Duration::from_secs(1));
    }

    /// Process-wide logger that keeps every record so a test can read back
    /// what this module logged. Tests filter by a runner name only they use.
    struct Capture(std::sync::Mutex<Vec<(log::Level, String)>>);

    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, r: &log::Record) {
            if r.target() == module_path!().trim_end_matches("::tests") {
                self.0
                    .lock()
                    .unwrap()
                    .push((r.level(), r.args().to_string()));
            }
        }
        fn flush(&self) {}
    }

    static CAPTURE: Capture = Capture(std::sync::Mutex::new(Vec::new()));

    fn logs_about(name: &str) -> Vec<(log::Level, String)> {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            log::set_logger(&CAPTURE).expect("no other logger in tests");
            log::set_max_level(log::LevelFilter::Trace);
        });
        CAPTURE
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, m)| m.contains(name))
            .cloned()
            .collect()
    }

    #[test]
    fn logs_once_on_entering_and_once_on_leaving_the_wait() {
        logs_about(""); // install the logger before anything logs
        let mut w = CapacityWaits::default();
        let now = Instant::now();
        for _ in 0..10 {
            w.record_full("cirun-log-once", "CPU exhausted", now);
        }
        w.clear("cirun-log-once", "capacity available");
        w.clear("cirun-log-once", "capacity available"); // not waiting: silent

        let logs = logs_about("cirun-log-once");
        let info: Vec<_> = logs
            .iter()
            .filter(|(l, _)| *l <= log::Level::Info)
            .map(|(_, m)| m.as_str())
            .collect();
        assert_eq!(info.len(), 2, "one line to enter, one to leave: {info:?}");
        assert!(info[0].contains("waiting for host capacity") && info[0].contains("CPU exhausted"));
        assert!(info[1].contains("no longer waiting") && info[1].contains("capacity available"));

        let debug = logs.iter().filter(|(l, _)| *l == log::Level::Debug).count();
        assert_eq!(debug, 9, "repeat refusals log at debug only");
    }
}
