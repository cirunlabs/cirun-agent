//! Stall detector for the poll loop.
//!
//! A service manager restarts the agent when it exits, but not when it hangs:
//! an agent stuck on a call that never returns stays "running" and never
//! polls cirun again. The poll loop calls [`Watchdog::beat`] once per
//! iteration; if no beat arrives within the limit, the watchdog calls its
//! `on_stall` handler (in production: log and exit non-zero, so systemd's
//! `Restart=always` or launchd's `KeepAlive` starts a fresh agent).
//!
//! The check runs on its own OS thread, not a tokio task, so it still fires
//! when every runtime worker is blocked.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Watchdog {
    last_beat: Arc<Mutex<Instant>>,
}

impl Watchdog {
    /// Start watching. The first beat is due within `limit` from now.
    /// `on_stall` gets how long it has been since the last beat. It is called
    /// at most once, and never after the `Watchdog` is dropped.
    pub fn start(limit: Duration, on_stall: impl FnOnce(Duration) + Send + 'static) -> Self {
        let last_beat = Arc::new(Mutex::new(Instant::now()));
        let watched = Arc::downgrade(&last_beat);
        let check_every = (limit / 10).max(Duration::from_millis(10));
        std::thread::spawn(move || loop {
            std::thread::sleep(check_every);
            let Some(last_beat) = watched.upgrade() else {
                return;
            };
            let since = last_beat
                .lock()
                .map(|t| t.elapsed())
                .unwrap_or_else(|e| e.into_inner().elapsed());
            if since > limit {
                on_stall(since);
                return;
            }
        });
        Self { last_beat }
    }

    /// Record progress.
    pub fn beat(&self) {
        if let Ok(mut t) = self.last_beat.lock() {
            *t = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn fires_when_beats_stop_even_while_the_beating_thread_is_blocked() {
        let (tx, rx) = mpsc::channel();
        let dog = Watchdog::start(Duration::from_millis(200), move |stalled| {
            let _ = tx.send(stalled);
        });
        dog.beat();
        // Stands in for a poll loop stuck on a call that never returns.
        std::thread::sleep(Duration::from_millis(600));

        let stalled = rx
            .try_recv()
            .expect("watchdog did not fire after 600ms without a beat");
        assert!(stalled >= Duration::from_millis(200), "got {stalled:?}");
    }

    #[test]
    fn stays_quiet_while_beats_keep_coming() {
        let (tx, rx) = mpsc::channel();
        let dog = Watchdog::start(Duration::from_millis(300), move |stalled| {
            let _ = tx.send(stalled);
        });
        for _ in 0..12 {
            std::thread::sleep(Duration::from_millis(50));
            dog.beat();
        }

        assert!(
            rx.try_recv().is_err(),
            "watchdog fired despite regular beats"
        );
    }
}
