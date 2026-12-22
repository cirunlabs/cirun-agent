//! HTTP client + provisioning orchestrator. Polls the cirun api for runners
//! to provision/delete, dispatches via the executor registry, tracks retries
//! and per-runner executor binding.

use crate::api::{AgentInfo, ApiResponse, RunnerToProvision};
use crate::provision::{provision_single_runner, ProvisionOutcome, ProvisionResult};
use log::{debug, error, info, warn};
use reqwest::{Client, Error};
use serde_json::json;
use std::collections::HashMap;
use std::env;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;

// Client for interacting with the CiRun API
pub struct CirunClient {
    client: Client,
    base_url: String,
    api_token: String,
    agent: AgentInfo,
    /// Per-runner attempt counter. Mutexed for the same reason `in_flight`
    /// is: the `ProvisionReporter` impl takes `&self`, so internal state
    /// it mutates needs interior mutability. Lock contention is minimal —
    /// only one task touches the map at a time in practice (sequential
    /// `try_join_next` drain).
    pub retry_tracker: std::sync::Mutex<HashMap<String, u32>>,
    /// None means no limit, Some(n) means max n concurrent VMs
    max_runners: Option<u32>,
    /// Per-runner executor binding, learned at provision time. Cleanup/delete
    /// paths consult this map instead of guessing from env vars.
    /// Mutex (not just inner map) because lookups happen behind `&self` and
    /// inserts behind `&mut self` from the main loop.
    pub runner_executors: std::sync::Mutex<HashMap<String, crate::executor::ExecutorKind>>,
    /// Names of runners currently being provisioned by this agent. Used to
    /// suppress racing delete requests: if the api sends a
    /// `runners_to_delete` for a name still in `in_flight`, the agent ignores
    /// it instead of killing the half-built VM mid-spawn.
    pub in_flight: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Runners refused for host capacity, and when each may be retried.
    capacity_waits: std::sync::Mutex<crate::capacity::CapacityWaits>,
    /// Executors available on this host, probed once at startup. `Arc` so it
    /// can be cheaply cloned into per-runner provision tasks.
    pub registry: Arc<crate::executor::registry::Registry>,
    /// Runner pools this agent serves (`--pools`).
    pub pools: crate::pool::Pools,
}

impl CirunClient {
    pub async fn new(
        base_url: &str,
        api_token: &str,
        agent: AgentInfo,
        max_runners: Option<u32>,
        executor_filter: &crate::executor::ExecutorFilter,
        pools: crate::pool::Pools,
    ) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("Failed to build HTTP client");

        CirunClient {
            client,
            base_url: base_url.to_string(),
            api_token: api_token.to_string(),
            agent,
            retry_tracker: std::sync::Mutex::new(HashMap::new()),
            max_runners,
            runner_executors: std::sync::Mutex::new(HashMap::new()),
            in_flight: std::sync::Mutex::new(std::collections::HashSet::new()),
            capacity_waits: Default::default(),
            registry: Arc::new(
                crate::executor::registry::Registry::probe_filtered(executor_filter).await,
            ),
            pools,
        }
    }

    /// Whether this agent can take a given runner. Three conditions must
    /// hold: the runner's executor must resolve, the agent must actually
    /// have that executor registered, and the executor must produce the
    /// requested `runner.os`.
    ///
    /// The old gate was `runner.os == agent.os`, which silently dropped
    /// linux jobs from macOS agents running Docker Desktop (issue #14).
    /// The new gate ignores the host OS and asks the executor what OS it
    /// can serve — Docker on macOS can serve linux runners, meda is
    /// linux-only, lume is macOS-only.
    ///
    /// Why the gate still matters: when the api fans the same runner out
    /// by executor capability alone, a mismatched dispatch would attempt
    /// provision, fail (image arch mismatch, CPU bounds, etc.), and the
    /// racing failure notification would orphan-delete the agent that did
    /// accept the work.
    fn is_runner_dispatchable(
        &self,
        r: &RunnerToProvision,
        executor_oses: &crate::executor::ExecutorOses,
    ) -> bool {
        let kind = match crate::executor::resolve_executor_kind(
            r.executor.as_deref(),
            r.extra_config.as_ref(),
            &r.os,
        ) {
            Ok(k) => k,
            // Let the provision flow surface the misconfig with full context.
            Err(_) => return true,
        };
        if self.registry.get(kind).is_err() {
            info!(
                "Skipping runner '{}' — executor {:?} not available on this host",
                r.name, kind
            );
            return false;
        }
        if !crate::executor::executor_serves_os_with(kind, &r.os, executor_oses) {
            info!(
                "Skipping runner '{}' — executor {:?} cannot serve runner.os={}",
                r.name, kind, r.os
            );
            return false;
        }
        true
    }

    /// Best-effort lookup of which executor owns a runner. Falls back to the
    /// OS-default when the map has no entry (e.g. agent restarted between
    /// provision and cleanup, or runner was created by an older agent build).
    /// `seed_runner_executors_from_registry` should be called at startup to
    /// reduce the chance of the fallback firing on a fresh process.
    fn executor_for_runner(&self, runner_name: &str) -> crate::executor::ExecutorKind {
        if let Ok(map) = self.runner_executors.lock() {
            if let Some(k) = map.get(runner_name) {
                return *k;
            }
        }
        // Log the fallback so an operator can spot it in journald — silent
        // mis-routing was a real risk per the round-1 review.
        warn!(
            "runner '{}' has no executor binding; falling back to OS default",
            runner_name
        );
        match env::consts::OS {
            "macos" => crate::executor::ExecutorKind::Lume,
            _ => crate::executor::ExecutorKind::Meda,
        }
    }

    /// Populate `runner_executors` from the registry's view of the world.
    /// Call at startup so an agent restart with in-flight runners doesn't
    /// silently mis-route deletes to the wrong executor. Best-effort: per-
    /// executor list failures are logged and skipped.
    pub async fn seed_runner_executors_from_registry(&mut self) {
        let runners = self.registry.list_all().await;
        let mut count = 0usize;
        if let Ok(mut map) = self.runner_executors.lock() {
            for (kind, runner) in runners {
                if runner.name.starts_with("cirun-") {
                    map.insert(runner.name, kind);
                    count += 1;
                }
            }
        }
        info!(
            "Seeded runner_executors map with {} entries from live executors",
            count
        );
    }

    // Helper method to create a request builder with common headers
    fn create_request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        let request_id = Uuid::new_v4().to_string();
        info!("Creating request with ID: {}", request_id);

        self.client
            .request(method, url)
            .header("Authorization", format!("Bearer {}", self.api_token))
            .header("X-Request-ID", request_id)
            .header("X-Agent-ID", &self.agent.id)
    }

    async fn handle_orphaned_runners(&self, response: reqwest::Response) {
        // Parse response for runners_to_delete (orphaned VMs)
        match response.json::<ApiResponse>().await {
            Ok(api_response) => {
                if !api_response.runners_to_delete.is_empty() {
                    info!(
                        "API returned {} orphaned runners to delete from POST",
                        api_response.runners_to_delete.len()
                    );
                    let in_flight = self.in_flight_snapshot();
                    for runner in &api_response.runners_to_delete {
                        // Same race-protection as the GET-path delete loop:
                        // skip orphan-cleanup for runners we are still
                        // building. cirun api may class a runner as orphan
                        // before its provision flow has finished here, and
                        // killing the half-built VM mid-spawn produces the
                        // "disappeared during settle" error.
                        if in_flight.contains(&runner.name) {
                            warn!(
                                "ignoring SaaS orphan-delete for '{}' — provision in flight on this agent",
                                runner.name
                            );
                            continue;
                        }
                        match self.delete_runner(&runner.name).await {
                            Ok(_) => {
                                info!("[OK] Successfully deleted orphaned runner: {}", runner.name);
                            }
                            Err(e) => {
                                error!("✘ Failed to delete orphaned runner {}: {}", runner.name, e)
                            }
                        }
                    }
                }
            }
            Err(e) => {
                info!(
                    "No runners_to_delete in POST response or parse error: {}",
                    e
                );
            }
        }
    }

    pub async fn report_running_vms(&self) {
        use crate::executor::ExecutorKind;
        info!("Reporting running VMs to API");
        let all = self.registry.list_all().await;
        let vms: Vec<_> = all
            .into_iter()
            .filter(|(_, r)| r.name.starts_with("cirun-"))
            .map(|(k, r)| {
                let os = match k {
                    ExecutorKind::Docker | ExecutorKind::Meda => "linux",
                    ExecutorKind::Lume => "macos",
                };
                json!({
                    "name": r.name,
                    "os": os,
                    "cpu": 0,
                    "memory": 0,
                    "disk_size": 0,
                })
            })
            .collect();

        let url = format!("{}/agent", self.base_url);
        match self
            .create_request(reqwest::Method::POST, &url)
            .json(&json!({ "agent": self.agent, "vms": vms }))
            .send()
            .await
        {
            Ok(response) => {
                info!("API response status: {}", response.status());
                self.handle_orphaned_runners(response).await;
            }
            Err(e) => error!("Failed to send running VMs: {}", e),
        }
    }

    async fn delete_runner(&self, runner_name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let kind = self.executor_for_runner(runner_name);
        info!(
            "Attempting to delete runner '{}' via {:?} executor",
            runner_name, kind
        );
        // Binding is intentionally NOT removed on success. The cirun api may
        // re-request a delete for the same runner across consecutive polling
        // cycles (POST orphan-list then GET runners_to_delete); dropping the
        // binding would force the second request through the OS-default
        // fallback (Lume on macOS / Meda on Linux) which then fails with
        // "not found" and burns the retry budget. Every executor's `kill` is
        // idempotent on "already gone", so keeping the binding is safe.
        self.registry
            .get(kind)
            .map_err(|e| -> Box<dyn std::error::Error> {
                Box::new(std::io::Error::other(e.to_string()))
            })?
            .kill(runner_name)
            .await
            .map_err(|e| -> Box<dyn std::error::Error> {
                Box::new(std::io::Error::other(e.to_string()))
            })
    }

    /// Get the current retry count for a runner. Returns 0 on a poisoned
    /// mutex — better to under-report and let the runner be re-tried
    /// than to crash the agent.
    fn get_retry_count(&self, runner_name: &str) -> u32 {
        self.retry_tracker
            .lock()
            .map(|m| m.get(runner_name).copied().unwrap_or(0))
            .unwrap_or(0)
    }

    /// Increment the retry count for a runner and return the new count.
    /// Called from the `ProvisionReporter::report` impl when a runner
    /// hits a real (non-admission) failure.
    pub(crate) fn increment_retry(&self, runner_name: &str) -> u32 {
        match self.retry_tracker.lock() {
            Ok(mut m) => {
                let count = m.entry(runner_name.to_string()).or_insert(0);
                *count += 1;
                *count
            }
            Err(_) => 1, // mutex poisoned; treat as "first attempt"
        }
    }

    /// Clear the retry count for a runner (success path).
    pub(crate) fn clear_retry(&self, runner_name: &str) {
        if let Ok(mut m) = self.retry_tracker.lock() {
            m.remove(runner_name);
        }
    }

    /// Check if a runner should be retried based on max_retries
    fn should_retry(&self, runner_name: &str, max_retries: u32) -> bool {
        self.get_retry_count(runner_name) < max_retries
    }

    /// POST a generic `AgentEvent` to the cirun-go backend. ONE entry
    /// point for all agent → backend observability — cirun-go reads
    /// `event.kind` and dispatches per its own action table (update
    /// check run, bump DB retry counter, log, …). Adding a new event
    /// kind on the agent side means: add an `EventKind` variant in
    /// `src/reporting.rs`, add a `to_agent_event` arm, mirror the kind
    /// string on cirun-go. No new HTTP route. No new payload schema.
    ///
    /// `pub(crate)` because the public entry point is the
    /// `ProvisionReporter::report` trait method; direct callers would
    /// bypass the retry-counter policy that's coupled to certain
    /// event kinds.
    pub(crate) async fn notify_event(&self, event: &crate::reporting::AgentEvent) {
        let url = format!("{}/agent", self.base_url);

        // Capacity events repeat per attempt; the capacity wait logs the
        // state change at info, so the per-attempt emit stays at debug.
        let level = if event.kind == crate::reporting::EventKind::HostAtCapacity {
            log::Level::Debug
        } else {
            log::Level::Info
        };
        log::log!(
            level,
            "Emitting agent event runner={} kind={:?} severity={:?}: {}",
            event.runner_name,
            event.kind,
            event.severity,
            event.title
        );

        let request_data = json!({
            "agent": self.agent,
            "event": event,
        });

        match self
            .create_request(reqwest::Method::POST, &url)
            .json(&request_data)
            .send()
            .await
        {
            Ok(response) => {
                if response.status().is_success() {
                    debug!("Successfully posted agent event");
                } else {
                    warn!(
                        "API returned non-success status for agent event: {}",
                        response.status()
                    );
                }
            }
            Err(e) => {
                warn!("Failed to post agent event: {}", e);
            }
        }
    }

    /// Snapshot of the in-flight provision name set. Held briefly under the
    /// mutex; callers that need to hold the lock longer should grab the guard
    /// directly. Returns an empty set if the mutex is poisoned (best-effort).
    /// False while the runner is backing off after a host-at-capacity refusal.
    fn capacity_ready(&self, runner_name: &str) -> bool {
        self.capacity_waits
            .lock()
            .map(|w| w.ready(runner_name, std::time::Instant::now()))
            .unwrap_or(true)
    }

    fn in_flight_snapshot(&self) -> std::collections::HashSet<String> {
        self.in_flight.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub async fn manage_runner_lifecycle(
        &mut self,
        provision_set: &mut JoinSet<ProvisionResult>,
        in_flight: &mut std::collections::HashSet<String>,
    ) -> Result<ApiResponse, Error> {
        let url = format!("{}/agent", self.base_url);
        info!("Fetching runner provision/deletion data from: {}", url);

        // `executors` advertises which runtimes this agent can serve, so SaaS
        // can route by capability instead of host OS. Lets a single Mac host
        // pick up both linux/docker and macos/lume jobs.
        // `executor_oses` is sent only when an executor serves more than its
        // default OS (meda with a Windows image), so a Linux-only host sends
        // exactly the body older backends expect.
        let executor_oses = self.registry.executor_oses().await;
        let mut request_data = json!({
            "agent": self.agent,
            "executors": self.registry.kind_names(),
        });
        if !executor_oses.is_empty() {
            request_data["executor_oses"] = json!(executor_oses);
        }

        let response = self
            .create_request(reqwest::Method::GET, &url)
            .json(&request_data)
            .send()
            .await?;

        info!("Response status: {}", response.status());
        let json: ApiResponse = response.json().await?;

        // A request the backend no longer lists was withdrawn: drop its
        // capacity wait so nothing is retried for it later.
        if let Ok(mut waits) = self.capacity_waits.lock() {
            let listed: std::collections::HashSet<&str> = json
                .runners_to_provision
                .iter()
                .map(|r| r.name.as_str())
                .collect();
            waits.retain_listed(&listed);
        }

        // Handle any runners that need deletion
        if !json.runners_to_delete.is_empty() {
            info!(
                "Received {} runners to delete",
                json.runners_to_delete.len()
            );

            for runner in &json.runners_to_delete {
                // Skip delete if this runner is currently being provisioned
                // by THIS agent. The cirun api occasionally orphan-cleans a
                // runner before the agent has finished its create flow
                // (observed 2026-05-15 with meda: VM was created, deleted
                // mid-spawn, then `inspect` returned 500 → "disappeared
                // during settle"). The provision flow itself emits
                // `notify_provision_failure` on real errors, so SaaS will
                // re-evaluate; ignoring the racing delete keeps the
                // half-built VM alive long enough to either finish or fail
                // for a real reason.
                if in_flight.contains(&runner.name) {
                    warn!(
                        "ignoring SaaS delete request for '{}' — provision in flight on this agent",
                        runner.name
                    );
                    continue;
                }
                match self.delete_runner(&runner.name).await {
                    Ok(_) => {
                        info!("[OK] Successfully deleted runner: {}", runner.name);
                        self.report_running_vms().await;
                    }

                    Err(e) => error!("✘ Failed to delete runner {}: {}", runner.name, e),
                }
            }
        }

        // Handle runners that need provisioning
        if !json.runners_to_provision.is_empty() {
            info!(
                "Received {} runners to provision",
                json.runners_to_provision.len()
            );

            // Hand back runners of pools this agent does not serve. cirun
            // claimed each for this agent when it listed it, and keeps the
            // claim while this agent polls, so silently skipping one would
            // keep it from the agent that serves its pool.
            let (served, others): (Vec<&RunnerToProvision>, Vec<&RunnerToProvision>) = json
                .runners_to_provision
                .iter()
                .partition(|r| self.pools.serves(r.extra_config.as_ref()));
            for runner in others {
                info!(
                    "Handing runner '{}' back to cirun: not in this agent's pools",
                    runner.name
                );
                use crate::reporting::ProvisionReporter;
                self.report(crate::reporting::ProvisionEvent::NotInPool {
                    runner_name: runner.name.clone(),
                    pool: crate::pool::runner_pool(runner.extra_config.as_ref()).map(String::from),
                    served_pools: self.pools.names().unwrap_or_default(),
                })
                .await;
            }

            // First, handle retry-exhausted runners (notify API, skip them).
            // Same agent-event funnel used elsewhere: emit a
            // ProvisionEvent::Failed and let the reporter impl build the
            // wire payload so cirun-go gets the consistent shape.
            for runner in served.iter().copied() {
                let current_attempts = self.get_retry_count(&runner.name);
                if !self.should_retry(&runner.name, runner.max_retries) {
                    warn!(
                        "Runner '{}' has exceeded max retries ({}/{}). Skipping provisioning.",
                        runner.name, current_attempts, runner.max_retries
                    );
                    use crate::reporting::ProvisionReporter;
                    self.report(crate::reporting::ProvisionEvent::Failed {
                        runner_name: runner.name.clone(),
                        error: format!("Exceeded max retries ({})", runner.max_retries),
                        diagnostics: serde_json::Map::new(),
                    })
                    .await;
                }
            }

            // Collect eligible runners (not retry-exhausted, not already
            // in-flight, AND served by an executor we actually have).
            // The capability filter is the important one: when the api
            // fans the same runner out to multiple agents, an agent that
            // can't serve it must drop it silently. Returning a
            // ProvisionFailure for a capability mismatch causes the api
            // to mark the runner failed and then issue an orphan-delete
            // — which can race with the WINNING agent's still-running VM
            // and tear it down mid-job. Filtering here means the api only
            // ever hears from agents that can actually do the work.
            let eligible_runners: Vec<RunnerToProvision> = served
                .into_iter()
                .filter(|r| self.should_retry(&r.name, r.max_retries))
                .filter(|r| {
                    if in_flight.contains(&r.name) {
                        info!("Skipping runner '{}' — already in-flight", r.name);
                        false
                    } else {
                        true
                    }
                })
                .filter(|r| self.is_runner_dispatchable(r, &executor_oses))
                .filter(|r| self.capacity_ready(&r.name))
                .cloned()
                .collect();

            if !eligible_runners.is_empty() {
                // Calculate available slots based on runner capacity
                let available_slots = if let Some(max_runners) = self.max_runners {
                    let (active, pending) = self.registry.capacity_usage(in_flight).await;
                    let slots = (max_runners as usize).saturating_sub(active + pending);
                    info!(
                        "Runner capacity: {}/{} occupied ({} active, {} provisioning), {} slots available, {} requested",
                        active + pending,
                        max_runners,
                        active,
                        pending,
                        slots,
                        eligible_runners.len()
                    );
                    if slots == 0 {
                        info!("No runner slots available. Runners will be picked up on next poll.");
                    }
                    slots
                } else {
                    eligible_runners.len()
                };

                if available_slots > 0 {
                    // Cap runners to available slots
                    let runners_to_spawn: Vec<RunnerToProvision> =
                        eligible_runners.into_iter().take(available_slots).collect();

                    info!(
                        "Spawning {} runners in parallel (max concurrency: {})",
                        runners_to_spawn.len(),
                        available_slots
                    );

                    let semaphore = Arc::new(Semaphore::new(available_slots));

                    for runner in runners_to_spawn {
                        in_flight.insert(runner.name.clone());
                        // Mirror into self.in_flight so the orphan-delete
                        // path (handle_orphaned_runners, called from the
                        // POST report-running-vms response) can also see
                        // it without taking the local arg.
                        if let Ok(mut s) = self.in_flight.lock() {
                            s.insert(runner.name.clone());
                        }
                        let sem = semaphore.clone();
                        let reg = Arc::clone(&self.registry);
                        // Run in an inner task so a panic still comes back
                        // as a failure naming the runner. A bare JoinError
                        // has no name, so the runner would stay in flight
                        // and hold a --max-runners slot forever.
                        let name = runner.name.clone();
                        provision_set.spawn(async move {
                            tokio::spawn(provision_single_runner(runner, sem, reg))
                                .await
                                .unwrap_or_else(|e| ProvisionResult {
                                    runner_name: name,
                                    executor_kind: None,
                                    outcome: ProvisionOutcome::failed(format!(
                                        "provisioning task crashed: {e}"
                                    )),
                                })
                        });
                    }

                    info!(
                        "Spawned provisioning tasks. Total in-flight: {}",
                        provision_set.len()
                    );
                }
            }
        }

        Ok(json)
    }
}

/// `ProvisionReporter` is the agent's single funnel for provision-outcome
/// observability (see `src/reporting.rs`). Every per-event policy
/// decision (which HTTP payload to send, whether to touch the retry
/// counter) lives in this impl — main.rs just calls `report(event)`.
///
/// Adding a new event type means: add a variant in `ProvisionEvent`,
/// add a match arm here. main.rs does not change.
#[async_trait::async_trait]
impl crate::reporting::ProvisionReporter for CirunClient {
    async fn report(&self, event: crate::reporting::ProvisionEvent) {
        use crate::reporting::{to_agent_event, ProvisionEvent};

        // Per-event POLICY: retry-counter mutation. AtCapacity does NOT
        // increment because the runner was never spawned (admission
        // denial); the runner stays in the SaaS's `requested` pool to
        // be re-fanned on the next poll. Succeeded clears any prior
        // retry state. Failed bumps the counter for max_retries
        // accounting and the attempt number rides on the wire event.
        //
        // Capacity backoff: AtCapacity starts or extends the runner's wait;
        // any other outcome means the host let the attempt through.
        if let Ok(mut waits) = self.capacity_waits.lock() {
            match &event {
                ProvisionEvent::AtCapacity {
                    runner_name,
                    message,
                    ..
                } => waits.record_full(runner_name, message, std::time::Instant::now()),
                ProvisionEvent::Succeeded { runner_name }
                | ProvisionEvent::Failed { runner_name, .. } => {
                    waits.clear(runner_name, "host accepted the provision attempt")
                }
                ProvisionEvent::NotInPool { .. } => {}
            }
        }
        let attempt = match &event {
            ProvisionEvent::Succeeded { runner_name } => {
                self.clear_retry(runner_name);
                0
            }
            ProvisionEvent::Failed { runner_name, .. } => self.increment_retry(runner_name),
            ProvisionEvent::AtCapacity { .. } | ProvisionEvent::NotInPool { .. } => 0,
        };

        // WIRE: build the generic AgentEvent and post it through the
        // single observability funnel. Succeeded returns None today —
        // the running-VMs heartbeat already tells SaaS the runner is up,
        // so we skip the wire emit to avoid duplicate check-run noise.
        if let Some(agent_event) = to_agent_event(&event, attempt) {
            self.notify_event(&agent_event).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{
        registry::Registry, Executor, ExecutorKind, OwnedRunner, ProvisionError, RunnerSpec,
        RunnerState,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    /// Fake executor that records every kill() invocation and always reports
    /// success. Used to drive `delete_runner` without touching docker/lume.
    struct RecordingExecutor {
        killed: StdMutex<Vec<String>>,
        listed: StdMutex<Vec<OwnedRunner>>,
    }

    impl RecordingExecutor {
        fn new() -> Self {
            Self {
                killed: StdMutex::new(Vec::new()),
                listed: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Executor for RecordingExecutor {
        fn settle_timeout(&self) -> Duration {
            Duration::from_secs(1)
        }
        fn validate(&self, _spec: &RunnerSpec) -> Result<(), ProvisionError> {
            Ok(())
        }
        async fn inspect(&self, _name: &str) -> Result<RunnerState, ProvisionError> {
            Ok(RunnerState::Absent)
        }
        async fn spawn(&self, _spec: &RunnerSpec) -> Result<(), ProvisionError> {
            Ok(())
        }
        async fn kill(&self, name: &str) -> Result<(), ProvisionError> {
            self.killed.lock().unwrap().push(name.to_string());
            Ok(())
        }
        async fn list_owned(&self) -> Result<Vec<OwnedRunner>, ProvisionError> {
            Ok(self.listed.lock().unwrap().clone())
        }
    }

    fn test_client(registry: Arc<Registry>) -> CirunClient {
        CirunClient {
            client: Client::builder().build().unwrap(),
            base_url: "https://example.invalid".to_string(),
            api_token: "tok".to_string(),
            agent: AgentInfo {
                id: "agent-x".into(),
                hostname: "h".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                version: "0.0.0-test".into(),
                cpu_cores: 1,
                memory_gb: 1,
                disk_gb: 1,
            },
            retry_tracker: std::sync::Mutex::new(HashMap::new()),
            max_runners: None,
            runner_executors: std::sync::Mutex::new(HashMap::new()),
            in_flight: std::sync::Mutex::new(std::collections::HashSet::new()),
            capacity_waits: Default::default(),
            registry,
            pools: Default::default(),
        }
    }

    /// Regression test for the binding-loss bug observed in prod 2026-05-15:
    /// a POST-orphan-delete succeeded via Docker, but the binding was removed
    /// from `runner_executors`. The very next GET cycle re-requested the same
    /// delete; with no binding the routing fell back to the OS-default (Lume
    /// on macOS), which then hit "VM not found" and burned the retry budget.
    ///
    /// Successful deletes must preserve the binding so that idempotent re-
    /// requests from the api route to the same executor — where `kill()` is
    /// already a no-op when the runner is already gone.
    #[tokio::test]
    async fn delete_runner_preserves_binding_for_idempotent_retries() {
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Docker, Arc::new(RecordingExecutor::new()));
        let registry = Arc::new(Registry::from_executors(execs));
        let client = test_client(registry);

        client
            .runner_executors
            .lock()
            .unwrap()
            .insert("cirun-r1".into(), ExecutorKind::Docker);

        client.delete_runner("cirun-r1").await.expect("delete ok");

        let map = client.runner_executors.lock().unwrap();
        assert_eq!(
            map.get("cirun-r1"),
            Some(&ExecutorKind::Docker),
            "binding must persist after a successful delete so SaaS retries do not fall back to the OS-default executor"
        );
    }

    fn make_runner(name: &str, runner_os: &str, executor: Option<&str>) -> RunnerToProvision {
        RunnerToProvision {
            name: name.into(),
            provision_script: String::new(),
            image: "ubuntu:24.04".into(),
            os: runner_os.into(),
            cpu: 2,
            memory: 4,
            disk: 20,
            login: crate::api::RunnerLogin {
                username: "runner".into(),
                password: "p".into(),
            },
            max_retries: 3,
            executor: executor.map(|s| s.to_string()),
            gpu: None,
            extra_config: None,
        }
    }

    fn macos_test_client(registry: Arc<Registry>) -> CirunClient {
        let mut c = test_client(registry);
        c.agent.os = "macos".into();
        c
    }

    /// Regression for issue #14 — a macOS agent that has Docker registered
    /// must accept a `runner.os=linux` job dispatched with `executor=docker`.
    /// Old gate compared runner.os to agent.os and dropped these silently.
    #[tokio::test]
    async fn macos_agent_with_docker_dispatches_linux_runner() {
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Docker, Arc::new(RecordingExecutor::new()));
        let registry = Arc::new(Registry::from_executors(execs));
        let client = macos_test_client(registry);

        let runner = make_runner("cirun-r1", "linux", Some("docker"));
        assert!(
            client.is_runner_dispatchable(&runner, &Default::default()),
            "Docker on macOS must serve linux runners (issue #14)"
        );
    }

    /// Lume on macOS cannot run linux containers; an explicit lume+linux
    /// dispatch must be rejected.
    #[tokio::test]
    async fn macos_agent_with_only_lume_drops_linux_runner() {
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Lume, Arc::new(RecordingExecutor::new()));
        let registry = Arc::new(Registry::from_executors(execs));
        let client = macos_test_client(registry);

        let runner = make_runner("cirun-r1", "linux", Some("lume"));
        assert!(
            !client.is_runner_dispatchable(&runner, &Default::default()),
            "lume cannot serve linux runners regardless of host"
        );
    }

    /// Capability gate: a linux runner asking for docker on an agent that
    /// has no docker registered must be dropped.
    #[tokio::test]
    async fn agent_without_requested_executor_drops_runner() {
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Meda, Arc::new(RecordingExecutor::new()));
        let registry = Arc::new(Registry::from_executors(execs));
        let client = test_client(registry); // agent.os = linux

        let runner = make_runner("cirun-r1", "linux", Some("docker"));
        assert!(
            !client.is_runner_dispatchable(&runner, &Default::default()),
            "agent without docker must not accept a docker-tagged runner"
        );
    }

    /// A Windows runner on meda is taken only while meda advertises Windows
    /// (a Windows image is present); otherwise it is left for other agents.
    #[tokio::test]
    async fn windows_meda_runner_dispatches_only_when_meda_serves_windows() {
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Meda, Arc::new(RecordingExecutor::new()));
        let client = test_client(Arc::new(Registry::from_executors(execs)));
        let runner = make_runner("cirun-w1", "windows", Some("meda"));

        assert!(!client.is_runner_dispatchable(&runner, &Default::default()));
        let oses = crate::executor::ExecutorOses::from([("meda", vec!["linux", "windows"])]);
        assert!(client.is_runner_dispatchable(&runner, &oses));
        let linux = make_runner("cirun-l1", "linux", Some("meda"));
        assert!(client.is_runner_dispatchable(&linux, &oses));
    }

    /// Minimal HTTP stub of the cirun api: answers every request with the
    /// JSON currently in `body`. Returns the base url, the body handle and
    /// the body of every request received.
    async fn stub_api() -> (String, Arc<StdMutex<String>>, Arc<StdMutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = Arc::new(StdMutex::new(
            r#"{"runners_to_provision":[],"runners_to_delete":[]}"#.to_string(),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::clone(&body);
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let received = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let shared = Arc::clone(&shared);
                let received = Arc::clone(&received);
                tokio::spawn(async move {
                    // Read headers, then the declared body, before replying.
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_lowercase();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let len = text[..end]
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if buf.len() >= end + 4 + len {
                                let req = String::from_utf8_lossy(&buf[end + 4..]).into_owned();
                                received.lock().unwrap().push(req);
                                break;
                            }
                        }
                    }
                    let reply = shared.lock().unwrap().clone();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        reply.len(),
                        reply
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (url, body, requests)
    }

    fn listing(runners: &[RunnerToProvision]) -> String {
        let list: Vec<_> = runners
            .iter()
            .map(|r| {
                json!({
                    "name": r.name, "provision_script": r.provision_script,
                    "image": r.image, "os": r.os, "login": {"username": "runner", "password": "p"},
                    "executor": r.executor, "extra_config": r.extra_config,
                })
            })
            .collect();
        json!({"runners_to_provision": list, "runners_to_delete": []}).to_string()
    }

    async fn client_with_stub() -> (CirunClient, Arc<StdMutex<String>>) {
        let (client, body, _) = client_with_recording_stub().await;
        (client, body)
    }

    async fn client_with_recording_stub() -> (
        CirunClient,
        Arc<StdMutex<String>>,
        Arc<StdMutex<Vec<String>>>,
    ) {
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Docker, Arc::new(RecordingExecutor::new()));
        let mut client = test_client(Arc::new(Registry::from_executors(execs)));
        let (url, body, requests) = stub_api().await;
        client.base_url = url;
        (client, body, requests)
    }

    fn pooled_runner(name: &str, pool: Option<&str>) -> RunnerToProvision {
        let mut r = make_runner(name, "linux", Some("docker"));
        r.extra_config = pool.map(|p| json!({"executor": "docker", "pool": p}));
        r
    }

    /// Runner names the agent handed back to cirun as not in its pools.
    fn handed_back(requests: &StdMutex<Vec<String>>) -> Vec<String> {
        let mut names: Vec<String> = requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|b| serde_json::from_str::<serde_json::Value>(b).ok())
            .filter(|b| {
                b["event"]["kind"] == "host_at_capacity"
                    && b["event"]["metadata"]["code"] == "NOT_IN_POOL"
            })
            .filter_map(|b| b["event"]["runner_name"].as_str().map(String::from))
            .collect();
        names.sort();
        names
    }

    /// Two agents on one cirun account: cirun hands a runner to whichever
    /// polls first. An agent started with `--pools` provisions only runners
    /// of its pools and hands every other runner back, which releases
    /// cirun's claim so the agent serving that pool gets it.
    #[tokio::test]
    async fn agent_with_pools_provisions_its_pools_and_hands_back_the_rest() {
        let (mut client, body, requests) = client_with_recording_stub().await;
        client.pools = crate::pool::Pools::parse(Some("smoke-linux")).unwrap();
        *body.lock().unwrap() = listing(&[
            pooled_runner("cirun-mine", Some("smoke-linux")),
            pooled_runner("cirun-mac", Some("smoke-mac")),
            pooled_runner("cirun-unpooled", None),
        ]);

        assert_eq!(poll(&mut client).await, vec!["cirun-mine".to_string()]);
        assert_eq!(
            handed_back(&requests),
            vec!["cirun-mac".to_string(), "cirun-unpooled".to_string()]
        );
    }

    /// Without `--pools` the agent serves every runner, as before.
    #[tokio::test]
    async fn agent_without_pools_serves_every_runner() {
        let (mut client, body, requests) = client_with_recording_stub().await;
        *body.lock().unwrap() = listing(&[
            pooled_runner("cirun-a", Some("smoke-mac")),
            pooled_runner("cirun-b", None),
        ]);

        assert_eq!(
            poll(&mut client).await,
            vec!["cirun-a".to_string(), "cirun-b".to_string()]
        );
        assert!(handed_back(&requests).is_empty());
    }

    async fn report_at_capacity(client: &CirunClient, name: &str, times: usize) {
        use crate::reporting::{ProvisionEvent, ProvisionReporter};
        for _ in 0..times {
            client
                .report(ProvisionEvent::AtCapacity {
                    runner_name: name.into(),
                    code: "CPU_EXHAUSTED".into(),
                    message: "CPU exhausted".into(),
                    retry_after_secs: 10,
                })
                .await;
        }
    }

    /// Runner names this poll handed to the provisioner.
    async fn poll(client: &mut CirunClient) -> Vec<String> {
        let mut set = JoinSet::new();
        let mut in_flight = std::collections::HashSet::new();
        client
            .manage_runner_lifecycle(&mut set, &mut in_flight)
            .await
            .expect("poll ok");
        set.abort_all();
        let mut names: Vec<_> = in_flight.into_iter().collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn provisioning_reserves_capacity_across_polls_until_it_completes() {
        let (mut client, body) = client_with_stub().await;
        client.max_runners = Some(1);
        let first = make_runner("cirun-first", "linux", Some("docker"));
        let second = make_runner("cirun-second", "linux", Some("docker"));
        *body.lock().unwrap() = listing(&[first, second.clone()]);

        let mut tasks = JoinSet::new();
        let mut in_flight = std::collections::HashSet::new();
        for _ in 0..3 {
            client
                .manage_runner_lifecycle(&mut tasks, &mut in_flight)
                .await
                .unwrap();
            assert_eq!(in_flight, ["cirun-first".to_string()].into());
        }

        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        in_flight.clear();
        client.in_flight.lock().unwrap().clear();
        *body.lock().unwrap() = listing(&[second]);
        client
            .manage_runner_lifecycle(&mut tasks, &mut in_flight)
            .await
            .unwrap();
        assert_eq!(in_flight, ["cirun-second".to_string()].into());
    }

    #[tokio::test]
    async fn an_active_runner_does_not_also_consume_a_provisioning_reservation() {
        let exec = Arc::new(RecordingExecutor::new());
        *exec.listed.lock().unwrap() = vec![
            OwnedRunner {
                name: "cirun-running".into(),
                state: RunnerState::Healthy,
            },
            OwnedRunner {
                name: "cirun-starting".into(),
                state: RunnerState::Starting,
            },
            OwnedRunner {
                name: "cirun-terminated".into(),
                state: RunnerState::Terminated {
                    exit_code: None,
                    last_logs: String::new(),
                },
            },
        ];
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Docker, exec);
        let registry = Registry::from_executors(execs);
        let in_flight = [
            "cirun-running".to_string(),
            "cirun-starting".to_string(),
            "cirun-before-registration".to_string(),
        ]
        .into();
        assert_eq!(registry.capacity_usage(&in_flight).await, (2, 1));
    }

    #[tokio::test]
    async fn runner_backing_off_for_capacity_is_not_retried_on_the_next_poll() {
        let (mut client, body) = client_with_stub().await;
        let waiting = make_runner("cirun-wait", "linux", Some("docker"));
        let other = make_runner("cirun-other", "linux", Some("docker"));
        *body.lock().unwrap() = listing(&[waiting, other]);

        // Six refusals put the next attempt 30 s out, far beyond this test.
        report_at_capacity(&client, "cirun-wait", 6).await;

        assert_eq!(poll(&mut client).await, vec!["cirun-other".to_string()]);
    }

    #[tokio::test]
    async fn withdrawn_request_drops_its_capacity_wait() {
        let (mut client, body) = client_with_stub().await;
        let runner = make_runner("cirun-gone", "linux", Some("docker"));
        report_at_capacity(&client, "cirun-gone", 6).await;

        // Backend stops listing it: nothing is created.
        *body.lock().unwrap() = listing(&[]);
        assert!(poll(&mut client).await.is_empty());

        // If it is ever listed again it starts fresh, with no leftover wait.
        *body.lock().unwrap() = listing(&[runner]);
        assert_eq!(poll(&mut client).await, vec!["cirun-gone".to_string()]);
    }

    #[tokio::test]
    async fn non_capacity_outcome_ends_the_capacity_wait() {
        use crate::reporting::{ProvisionEvent, ProvisionReporter};
        let (mut client, body) = client_with_stub().await;
        *body.lock().unwrap() = listing(&[make_runner("cirun-r", "linux", Some("docker"))]);
        report_at_capacity(&client, "cirun-r", 6).await;

        // The host let the attempt through (it then failed for another reason).
        client
            .report(ProvisionEvent::Failed {
                runner_name: "cirun-r".into(),
                error: "boom".into(),
                diagnostics: serde_json::Map::new(),
            })
            .await;

        assert_eq!(poll(&mut client).await, vec!["cirun-r".to_string()]);
    }

    struct PanickingExecutor;

    #[async_trait]
    impl Executor for PanickingExecutor {
        fn validate(&self, _spec: &RunnerSpec) -> Result<(), ProvisionError> {
            Ok(())
        }
        async fn inspect(&self, _name: &str) -> Result<RunnerState, ProvisionError> {
            Ok(RunnerState::Absent)
        }
        async fn spawn(&self, _spec: &RunnerSpec) -> Result<(), ProvisionError> {
            panic!("executor bug");
        }
        async fn kill(&self, _name: &str) -> Result<(), ProvisionError> {
            Ok(())
        }
        async fn list_owned(&self) -> Result<Vec<OwnedRunner>, ProvisionError> {
            Ok(Vec::new())
        }
    }

    /// A crashed provisioning task must still report which runner it was
    /// for, so the agent can release that runner's slot.
    #[tokio::test]
    async fn crashed_provision_reports_a_failure_for_its_runner() {
        let (mut client, body) = client_with_stub().await;
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Docker, Arc::new(PanickingExecutor));
        client.registry = Arc::new(Registry::from_executors(execs));
        *body.lock().unwrap() = listing(&[make_runner("cirun-crash", "linux", Some("docker"))]);

        let mut set = JoinSet::new();
        let mut in_flight = std::collections::HashSet::new();
        client
            .manage_runner_lifecycle(&mut set, &mut in_flight)
            .await
            .expect("poll ok");

        let result = set
            .join_next()
            .await
            .expect("one task")
            .expect("crash is reported as a result, not a JoinError");
        assert_eq!(result.runner_name, "cirun-crash");
        assert!(matches!(result.outcome, ProvisionOutcome::Failed { .. }));
    }

    /// Sanity: looking up a runner that was never bound falls back to the
    /// OS-default and emits the fallback warning. Locks in the historical
    /// behaviour the regression test above depends on.
    #[test]
    fn unbound_runner_routes_to_os_default() {
        let registry = Arc::new(Registry::from_executors(HashMap::new()));
        let client = test_client(registry);
        let kind = client.executor_for_runner("nope");
        let expected = match env::consts::OS {
            "macos" => ExecutorKind::Lume,
            _ => ExecutorKind::Meda,
        };
        assert_eq!(kind, expected);
    }
}

/// What this agent sends on every `/agent` poll, end to end through a fake
/// cirun api and a fake meda.
#[cfg(all(test, target_os = "linux"))]
mod poll_body_tests {
    use super::*;
    use crate::executor::registry::Registry;
    use crate::executor::{Executor, ExecutorKind};
    use crate::test_support::FakeApi;

    async fn poll_body(images_json: &'static str) -> serde_json::Value {
        poll_body_with(images_json, false).await
    }

    async fn poll_body_with(images_json: &'static str, force_windows: bool) -> serde_json::Value {
        let api = FakeApi::start("10.99.0.2", images_json).await;
        let meda = crate::executor::meda::MedaExecutor::with_client(
            crate::meda::client::MedaClient::with_base_url(&api.base_url).unwrap(),
        )
        .force_windows(force_windows);
        let mut execs: HashMap<ExecutorKind, Arc<dyn Executor>> = HashMap::new();
        execs.insert(ExecutorKind::Meda, Arc::new(meda));
        let mut client = CirunClient {
            client: Client::builder().build().unwrap(),
            base_url: api.base_url.clone(),
            api_token: "tok".to_string(),
            agent: AgentInfo {
                id: "agent-x".into(),
                hostname: "h".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                version: "0.0.0-test".into(),
                cpu_cores: 1,
                memory_gb: 1,
                disk_gb: 1,
            },
            retry_tracker: std::sync::Mutex::new(HashMap::new()),
            max_runners: None,
            runner_executors: std::sync::Mutex::new(HashMap::new()),
            in_flight: std::sync::Mutex::new(std::collections::HashSet::new()),
            capacity_waits: Default::default(),
            registry: Arc::new(Registry::from_executors(execs)),
            pools: Default::default(),
        };
        let mut set = JoinSet::new();
        let mut in_flight = std::collections::HashSet::new();
        client
            .manage_runner_lifecycle(&mut set, &mut in_flight)
            .await
            .unwrap();
        let req = api
            .requests()
            .into_iter()
            .find(|r| r.line.contains("/agent "))
            .expect("agent poll");
        serde_json::from_str(&req.body).unwrap()
    }

    /// Never-again guard: a Linux-only meda host sends exactly today's body.
    #[tokio::test]
    async fn linux_only_meda_host_sends_the_unchanged_poll_body() {
        let body = poll_body(r#"{"images":[],"count":0}"#).await;
        assert_eq!(
            body,
            serde_json::json!({
                "agent": {
                    "id": "agent-x", "hostname": "h", "os": "linux", "arch": "x86_64",
                    "version": "0.0.0-test", "cpu_cores": 1, "memory_gb": 1, "disk_gb": 1
                },
                "executors": ["meda"]
            })
        );
    }

    /// A meda host holding an image marked `os: windows` advertises that
    /// meda also serves Windows. Linux images (meda marks them `ubuntu`)
    /// and images with no `os` change nothing.
    #[tokio::test]
    async fn meda_host_with_a_windows_image_advertises_windows() {
        let body = poll_body(
            r#"{"images":[{"name":"ubuntu","tag":"jammy","os":"ubuntu"},{"name":"win2022-runner","tag":"latest","os":"windows"}],"count":2}"#,
        )
        .await;
        assert_eq!(body["executors"], serde_json::json!(["meda"]));
        assert_eq!(
            body["executor_oses"],
            serde_json::json!({"meda": ["linux", "windows"]})
        );
    }

    #[tokio::test]
    async fn meda_host_without_windows_images_sends_no_executor_oses() {
        let body = poll_body(
            r#"{"images":[{"name":"ubuntu","tag":"jammy","os":"ubuntu"},{"name":"legacy","tag":"latest"}],"count":2}"#,
        )
        .await;
        assert!(body.get("executor_oses").is_none(), "{body}");
    }

    /// meda builds that do not report `os` yet: an image named like Windows
    /// counts. A Linux image name never does.
    #[tokio::test]
    async fn meda_image_named_windows_without_os_advertises_windows() {
        let body = poll_body(
            r#"{"images":[{"name":"ubuntu","tag":"jammy"},{"name":"Windows-Server-2025","tag":"latest"}]}"#,
        )
        .await;
        assert_eq!(
            body["executor_oses"],
            serde_json::json!({"meda": ["linux", "windows"]})
        );
    }

    /// An explicit non-Windows `os` wins over a misleading name.
    #[tokio::test]
    async fn explicit_linux_os_wins_over_a_windows_like_name() {
        let body =
            poll_body(r#"{"images":[{"name":"windows-tools","tag":"x","os":"ubuntu"}]}"#).await;
        assert!(body.get("executor_oses").is_none(), "{body}");
    }

    /// `CIRUN_MEDA_WINDOWS=1` serves Windows even when no image looks like it
    /// (e.g. meda's image list does not show the Windows image).
    #[tokio::test]
    async fn forced_windows_advertises_windows_without_a_windows_image() {
        let body = poll_body_with(r#"{"images":[]}"#, true).await;
        assert_eq!(
            body["executor_oses"],
            serde_json::json!({"meda": ["linux", "windows"]})
        );
    }
}
