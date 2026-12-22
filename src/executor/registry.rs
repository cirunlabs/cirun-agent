//! Executor registry. Holds available executors per host, exposes lookup and
//! aggregation operations (cross-executor list / count) used by the main loop.

use super::{Executor, ExecutorFilter, ExecutorKind, OwnedRunner, ProvisionError, RunnerState};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub struct Registry {
    executors: HashMap<ExecutorKind, Arc<dyn Executor>>,
}

impl Registry {
    /// Probe what executors can plausibly run on this host, honouring an
    /// optional `--executors` allow-list. `None` means "all kinds available
    /// for this host" — the historical default. `Some(set)` skips probing
    /// any executor not in the set; this is wired from the `--executors`
    /// CLI flag (issue #15) so docker-only operators can suppress the
    /// meda/lume auto-probe.
    ///
    /// Construction failures (daemon down, binary missing) silently drop
    /// that executor — it just won't appear in the registry. Caller
    /// resolves missing executors as `BackendUnavailable`.
    pub async fn probe_filtered(filter: &ExecutorFilter) -> Self {
        let mut executors: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        if filter.allows(ExecutorKind::Docker) {
            // Docker works on any OS (Linux native, macOS via Docker Desktop) —
            // register if the daemon answers a ping.
            let docker = super::docker::DockerExecutor::new();
            match docker.client_ping().await {
                Ok(v) => {
                    log::info!("docker daemon reachable: {v}");
                    executors.insert(ExecutorKind::Docker, Arc::new(docker));
                }
                Err(e) => log::info!("docker daemon not available (skipping): {e}"),
            }
        } else {
            log::info!("docker executor disabled by --executors filter");
        }
        #[cfg(target_os = "linux")]
        {
            if filter.allows(ExecutorKind::Meda) {
                if let Ok(m) = super::meda::MedaExecutor::new() {
                    executors.insert(ExecutorKind::Meda, Arc::new(m));
                }
            } else {
                log::info!("meda executor disabled by --executors filter");
            }
        }
        #[cfg(target_os = "macos")]
        {
            if filter.allows(ExecutorKind::Lume) {
                if let Ok(l) = super::lume::LumeExecutor::new() {
                    executors.insert(ExecutorKind::Lume, Arc::new(l));
                }
            } else {
                log::info!("lume executor disabled by --executors filter");
            }
        }
        Self { executors }
    }

    /// Build a Registry from an explicit map. Intended for tests that need to
    /// inject a fake executor without probing the host. Not part of the
    /// production wiring — `probe()` is the canonical constructor.
    #[cfg(test)]
    pub fn from_executors(executors: HashMap<ExecutorKind, Arc<dyn Executor>>) -> Self {
        Self { executors }
    }

    pub fn get(&self, kind: ExecutorKind) -> Result<Arc<dyn Executor>, ProvisionError> {
        self.executors.get(&kind).cloned().ok_or_else(|| {
            ProvisionError::Incompatible(format!("executor {kind:?} not available on this host"))
        })
    }

    /// Names of registered executors as lowercase strings (`"docker"`, `"meda"`,
    /// `"lume"`), sorted for deterministic wire output. Sent on the agent's GET
    /// /agent body so the cirun api can route by capability instead of host OS.
    pub fn kind_names(&self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = self.executors.keys().map(|k| k.name()).collect();
        out.sort_unstable();
        out
    }

    /// See [`super::ExecutorOses`].
    pub async fn executor_oses(&self) -> super::ExecutorOses {
        let mut out = super::ExecutorOses::new();
        for (kind, exec) in &self.executors {
            let extra = exec.extra_oses().await;
            if !extra.is_empty() {
                let mut all = vec![kind.produced_os()];
                all.extend(extra);
                out.insert(kind.name(), all);
            }
        }
        out
    }

    /// Count active workloads and provisioning reservations not yet visible to an executor.
    pub async fn capacity_usage(&self, in_flight: &HashSet<String>) -> (usize, usize) {
        let mut active = 0;
        let mut pending = in_flight.clone();
        for (_, runner) in self.list_all().await {
            if matches!(runner.state, RunnerState::Healthy | RunnerState::Starting) {
                active += 1;
                pending.remove(&runner.name);
            }
        }
        (active, pending.len())
    }

    /// Cross-executor list. Returns `(kind, runner)` pairs so the caller can
    /// preserve the binding for reporting / orphan-cleanup decisions.
    pub async fn list_all(&self) -> Vec<(ExecutorKind, OwnedRunner)> {
        let mut all = Vec::new();
        for (kind, exec) in &self.executors {
            match exec.list_owned().await {
                Ok(runners) => all.extend(runners.into_iter().map(|r| (*kind, r))),
                Err(e) => log::warn!("list_owned({kind:?}) failed: {e}"),
            }
        }
        all
    }
}
