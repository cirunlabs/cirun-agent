//! Meda adapter: wraps `crate::meda::client::MedaClient` behind the `Executor` trait.

use super::{Executor, GpuRequest, OwnedRunner, ProvisionError, RunnerSpec, RunnerState};
use crate::gpu::GpuAllocator;
use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

/// Map a meda VM state string onto `RunnerState`.
///
/// Note: `Absent` is never returned here — caller handles "VM not found"
/// (`get_vm` error) before invoking this mapper.
pub(super) fn map_vm_state(status: &str) -> RunnerState {
    match status {
        "running" => RunnerState::Healthy,
        "starting" | "creating" | "provisioning" => RunnerState::Starting,
        "stopped" | "paused" | "saved" | "error" | "failed" => RunnerState::Terminated {
            exit_code: None,
            last_logs: String::new(),
        },
        _ => RunnerState::Starting,
    }
}

/// Whether a runner or image OS string names Windows.
pub(super) fn is_windows(os: Option<&str>) -> bool {
    os.is_some_and(|o| o.eq_ignore_ascii_case("windows"))
}

pub struct MedaExecutor {
    client: Arc<crate::meda::client::MedaClient>,
    gpus: Arc<GpuAllocator>,
    /// GPU lease state is rebuilt from meda exactly once, lazily, before the
    /// first allocation. Lazy because reconcile needs an async list_vms call
    /// and new() is sync.
    gpu_reconciled: OnceCell<()>,
    /// `CIRUN_MEDA_WINDOWS=1`: serve Windows whatever meda's image list says.
    force_windows: bool,
    /// What made Windows servable at the last poll (`None`: Linux only), so
    /// a change is logged once instead of every poll.
    windows_trigger: std::sync::Mutex<Option<String>>,
    /// Windows creates take this one at a time until one has succeeded on
    /// this host (meda can race fetching the UEFI firmware on first boots).
    windows_first_create: tokio::sync::Mutex<bool>,
}

impl MedaExecutor {
    pub fn new() -> Result<Self, ProvisionError> {
        let client = crate::meda::client::MedaClient::new()
            .map_err(|e| ProvisionError::transient(format!("meda init: {e}")))?;
        Ok(Self {
            client: Arc::new(client),
            gpus: Arc::new(GpuAllocator::new(discover_host_gpus())),
            gpu_reconciled: OnceCell::new(),
            force_windows: std::env::var("CIRUN_MEDA_WINDOWS").is_ok_and(|v| v == "1"),
            windows_trigger: std::sync::Mutex::new(None),
            windows_first_create: tokio::sync::Mutex::new(false),
        })
    }

    /// Build around an explicit client with no host GPUs (tests point it at
    /// a fake meda).
    #[cfg(test)]
    pub(crate) fn with_client(client: crate::meda::client::MedaClient) -> Self {
        Self {
            client: Arc::new(client),
            gpus: Arc::new(GpuAllocator::new(Vec::new())),
            gpu_reconciled: OnceCell::new(),
            force_windows: false,
            windows_trigger: std::sync::Mutex::new(None),
            windows_first_create: tokio::sync::Mutex::new(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn force_windows(mut self, force: bool) -> Self {
        self.force_windows = force;
        self
    }

    /// What makes Windows servable right now, if anything.
    async fn find_windows_trigger(&self) -> Option<String> {
        if self.force_windows {
            return Some("CIRUN_MEDA_WINDOWS=1".to_string());
        }
        match self.client.list_images().await {
            Ok(images) => images
                .iter()
                .find(|i| i.is_windows())
                .map(|i| format!("image {}", i.reference())),
            Err(e) => {
                log::debug!("meda list_images failed, serving linux only: {e:?}");
                None
            }
        }
    }

    /// Rebuild GPU leases from what meda reports as attached, once.
    async fn ensure_gpu_reconciled(&self) -> Result<(), ProvisionError> {
        self.gpu_reconciled
            .get_or_try_init(|| async {
                let vms = self
                    .client
                    .list_vms()
                    .await
                    .map_err(|e| ProvisionError::transient(format!("meda list_vms: {e:?}")))?;
                // Only running VMs physically pin a VFIO device. Stopped VMs
                // (notably meda's image template after a prep boot) keep the
                // device in their recorded config but hold nothing — counting
                // them starves every future GPU lease.
                let running: Vec<(String, Vec<String>)> = vms
                    .into_iter()
                    .filter(|v| v.state == "running" && !v.devices.is_empty())
                    .map(|v| (v.name, v.devices))
                    .collect();
                self.gpus.reconcile(&running);
                for (device, holder) in self.gpus.snapshot() {
                    log::info!(
                        "GPU inventory: {device} {}",
                        holder.map_or("free".to_string(), |vm| format!("leased to {vm}"))
                    );
                }
                Ok(())
            })
            .await
            .map(|_| ())
    }
}

/// Host GPU inventory: CIRUN_VFIO_DEVICES (comma-separated sysfs paths)
/// overrides; otherwise auto-detect NVIDIA display devices on the PCI bus.
fn discover_host_gpus() -> Vec<String> {
    if let Ok(explicit) = std::env::var("CIRUN_VFIO_DEVICES") {
        return explicit
            .split(",")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
    }
    crate::gpu::discover_nvidia_gpus(Path::new("/sys/bus/pci/devices"))
}

/// Map a GPU allocation failure to a provision error. GPU exhaustion ("no
/// free GPU right now") is backpressure, not a failure: return `HostFull` so
/// the backend queues the job as "at capacity" and re-fans it promptly,
/// instead of marking it failed and applying retry backoff (which strands
/// the GPU idle while jobs wait out their backoff timers).
fn gpu_alloc_error(e: crate::gpu::GpuError) -> ProvisionError {
    ProvisionError::HostFull {
        code: "gpu_at_capacity".to_string(),
        message: e.to_string(),
        retry_after_secs: 5,
    }
}

/// Build the meda run request for a spec plus its leased devices. Pure, so
/// the GPU wiring is testable without a live meda.
pub(super) fn build_run_request(
    spec: &RunnerSpec,
    devices: Vec<String>,
) -> crate::meda::models::VmRunRequest {
    crate::meda::models::VmRunRequest {
        image: spec.image.clone(),
        name: Some(spec.name.clone()),
        memory: Some(format!("{}G", spec.memory_gb)),
        cpus: Some(spec.cpu),
        disk_size: Some(format!("{}G", spec.disk_gb)),
        devices,
        // Windows guests have no snapshot fast path: always cold-boot.
        cold: spec.meda_cold_boot || is_windows(Some(&spec.os)),
    }
}

#[async_trait]
impl Executor for MedaExecutor {
    fn settle_timeout(&self) -> Duration {
        Duration::from_secs(300)
    }

    async fn inspect(&self, name: &str) -> Result<RunnerState, ProvisionError> {
        match self.client.get_vm(name).await {
            Ok(info) => Ok(map_vm_state(&info.state)),
            Err(_) => Ok(RunnerState::Absent),
        }
    }

    async fn spawn(&self, spec: &RunnerSpec) -> Result<(), ProvisionError> {
        let devices = if matches!(spec.gpu, GpuRequest::None) {
            Vec::new()
        } else {
            self.ensure_gpu_reconciled().await?;
            self.gpus
                .allocate(&spec.gpu, &spec.name)
                .map_err(gpu_alloc_error)?
        };
        if !devices.is_empty() {
            log::info!("VM '{}' leasing GPUs: {devices:?}", spec.name);
        }
        if is_windows(Some(&spec.os)) {
            log::info!(
                "windows provision: creating VM '{}' from image '{}' (cold boot, {} vCPU, {}G RAM, {}G disk)",
                spec.name,
                spec.image,
                spec.cpu,
                spec.memory_gb,
                spec.disk_gb
            );
        }
        let req = build_run_request(spec, devices);
        // Held across the create while no Windows create has succeeded yet.
        let mut first_windows = None;
        if is_windows(Some(&spec.os)) {
            let gate = self.windows_first_create.lock().await;
            if !*gate {
                first_windows = Some(gate);
            }
        }
        // Map admission-control 503s onto ProvisionError::HostFull so
        // the provision flow can signal "at capacity" upstream without
        // burning the runner's retry budget. Other meda errors are
        // genuine failures and stay as Transient.
        let result = match self.client.run_vm(req).await {
            Ok(()) => Ok(()),
            Err(crate::meda::errors::MedaError::HostFull {
                code,
                message,
                retry_after_secs,
            }) => Err(ProvisionError::HostFull {
                code,
                message,
                retry_after_secs,
            }),
            Err(e) => Err(ProvisionError::transient(format!("meda run_vm: {e:?}"))),
        };
        if let Some(mut done) = first_windows {
            *done = result.is_ok();
        }
        // A failed boot must not strand its GPU lease.
        if result.is_err() {
            self.gpus.release(&spec.name);
        }
        result
    }

    async fn kill(&self, name: &str) -> Result<(), ProvisionError> {
        self.client
            .delete_vm(name)
            .await
            .map_err(|e| ProvisionError::transient(format!("meda delete_vm: {e:?}")))?;
        let freed = self.gpus.release(name);
        if freed > 0 {
            log::info!("VM '{name}' released {freed} GPU(s)");
        }
        Ok(())
    }

    async fn extra_oses(&self) -> Vec<&'static str> {
        let trigger = self.find_windows_trigger().await;
        if let Ok(mut last) = self.windows_trigger.lock() {
            if *last != trigger {
                match &trigger {
                    Some(t) => log::info!("meda serves windows: yes ({t})"),
                    None => log::info!("meda serves windows: no (no Windows image found)"),
                }
                *last = trigger.clone();
            }
        }
        if trigger.is_some() {
            vec!["windows"]
        } else {
            Vec::new()
        }
    }

    async fn list_owned(&self) -> Result<Vec<OwnedRunner>, ProvisionError> {
        let vms = self
            .client
            .list_vms()
            .await
            .map_err(|e| ProvisionError::transient(format!("meda list_vms: {e:?}")))?;
        Ok(vms
            .into_iter()
            .filter(|v| v.name.starts_with("cirun-"))
            .map(|v| OwnedRunner {
                name: v.name,
                state: map_vm_state(&v.state),
            })
            .collect())
    }

    /// After meda reports the VM "running", we still need to wait for DHCP +
    /// SSH before the provision script can be pushed. The actual
    /// push-script + run-detached + diagnostic-capture lifecycle lives
    /// in `crate::provision_push` so every SSH-based executor shares
    /// the same kill-after-PID-read fix and the same structured
    /// observability bag.
    async fn run_post_spawn(&self, spec: &RunnerSpec) -> Result<(), ProvisionError> {
        use crate::ssh::{SshAuth, SshTarget};
        log::info!("Waiting for VM '{}' to get an IP address...", spec.name);
        let ip = self
            .client
            .wait_for_vm_ip(&spec.name, 300)
            .await
            .map_err(|e| ProvisionError::transient(format!("wait_for_vm_ip: {e:?}")))?;
        log::info!("VM '{}' has IP {}; pushing provision script", spec.name, ip);

        let home_dir = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        let target = SshTarget::new(
            ip.clone(),
            spec.login.username.clone(),
            SshAuth::Key(std::path::PathBuf::from(format!(
                "{home_dir}/.meda/ssh/id_ed25519"
            ))),
        )
        .map_err(|e| ProvisionError::transient(format!("ssh target: {e}")))?;

        if is_windows(Some(&spec.os)) {
            log::info!("windows provision: VM '{}' has IP {ip}", spec.name);
            let ctx = crate::windows_push::WindowsPushContext {
                meda: &self.client,
                vm_name: &spec.name,
                vm_ip: &ip,
                target,
                script: &spec.provision_script,
                start: crate::windows_push::StartPolicy::default(),
            };
            return crate::windows_push::push_and_start(&ctx)
                .await
                .map_err(|f| {
                    ProvisionError::transient_with(
                        format!("provision script: {}", f.message),
                        f.diagnostics,
                    )
                });
        }

        let ctx = crate::provision_push::PushContext {
            vm_name: &spec.name,
            vm_ip: &ip,
            target,
            script: &spec.provision_script,
            use_sudo: true,
            detached_exec_timeout: Duration::from_secs(60),
        };
        crate::provision_push::push_and_run_detached(&ctx)
            .await
            .map(|_pid| ())
            .map_err(|f| {
                ProvisionError::transient_with(
                    format!("provision script: {}", f.message),
                    f.diagnostics,
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_maps_to_healthy() {
        assert_eq!(map_vm_state("running"), RunnerState::Healthy);
    }

    #[test]
    fn starting_maps_to_starting() {
        assert_eq!(map_vm_state("starting"), RunnerState::Starting);
        assert_eq!(map_vm_state("creating"), RunnerState::Starting);
    }

    #[test]
    fn stopped_maps_to_terminated() {
        assert!(matches!(
            map_vm_state("stopped"),
            RunnerState::Terminated { .. }
        ));
        assert!(matches!(
            map_vm_state("failed"),
            RunnerState::Terminated { .. }
        ));
    }

    #[test]
    fn unknown_maps_to_starting() {
        assert_eq!(map_vm_state("weirdo"), RunnerState::Starting);
    }
}

#[cfg(test)]
mod gpu_wiring_tests {
    use super::*;
    use crate::executor::GpuRequest;

    fn spec(gpu: GpuRequest) -> RunnerSpec {
        RunnerSpec {
            os: "linux".into(),
            name: "cirun-test-vm".into(),
            provision_script: String::new(),
            image: "ubuntu:latest".into(),
            cpu: 4,
            memory_gb: 8,
            disk_gb: 50,
            gpu,
            docker_privileged: false,
            docker_mount_socket: false,
            meda_cold_boot: false,
            login: crate::executor::RunnerLogin {
                username: String::new(),
                password: String::new(),
            },
        }
    }

    #[test]
    fn run_request_asks_meda_to_cold_boot_when_requested() {
        let mut s = spec(GpuRequest::None);
        s.meda_cold_boot = true;
        let json = serde_json::to_value(build_run_request(&s, Vec::new())).unwrap();
        assert_eq!(json["cold"], serde_json::Value::Bool(true), "{json}");
    }

    #[test]
    fn gpu_exhaustion_maps_to_host_full_not_failure() {
        let a = crate::gpu::GpuAllocator::new(vec!["/sys/pci/gpu0".into()]);
        a.allocate(&GpuRequest::Count(1), "vm-a").unwrap();
        let err = a.allocate(&GpuRequest::All, "vm-b").unwrap_err();
        match gpu_alloc_error(err) {
            ProvisionError::HostFull {
                code,
                retry_after_secs,
                ..
            } => {
                assert_eq!(code, "gpu_at_capacity");
                assert!(retry_after_secs > 0);
            }
            other => panic!("GPU exhaustion must be HostFull backpressure, got {other:?}"),
        }
    }

    #[test]
    fn run_request_carries_leased_devices() {
        let req = build_run_request(
            &spec(GpuRequest::Count(1)),
            vec!["/sys/bus/pci/devices/0000:01:00.0".into()],
        );
        assert_eq!(req.devices, vec!["/sys/bus/pci/devices/0000:01:00.0"]);
        assert_eq!(req.name.as_deref(), Some("cirun-test-vm"));
    }

    #[test]
    fn run_request_omits_devices_for_cpu_jobs() {
        let req = build_run_request(&spec(GpuRequest::None), Vec::new());
        assert!(req.devices.is_empty());
        let json = serde_json::to_string(&req).unwrap();
        assert!(
            !json.contains("devices"),
            "empty devices must not serialize: {json}"
        );
    }

    #[test]
    fn run_request_omits_cold_by_default() {
        // Older meda versions don't know `cold`; leave it out unless asked.
        let json =
            serde_json::to_string(&build_run_request(&spec(GpuRequest::None), Vec::new())).unwrap();
        assert!(!json.contains("cold"), "cold must not serialize: {json}");
    }
}

/// Never-again guard for the Linux meda path. Runs a full provision against a
/// fake meda and fake `ssh`/`scp`, and pins the exact meda request and every
/// command sent to the VM. If this fails, a change altered what Linux runners
/// receive: that is a behaviour change for every existing on-prem user, not a
/// refactor. Update the golden values only on purpose.
#[cfg(test)]
mod linux_golden_tests {
    use super::*;
    use crate::executor::{Executor, GpuRequest, RunnerLogin};
    use crate::test_support::{FakeApi, FakeSsh};

    fn linux_spec() -> RunnerSpec {
        RunnerSpec {
            os: "linux".into(),
            name: "cirun-golden-linux".into(),
            provision_script: "#!/bin/bash\necho provision\n".into(),
            image: "ubuntu-runner:latest".into(),
            cpu: 4,
            memory_gb: 8,
            disk_gb: 50,
            gpu: GpuRequest::None,
            docker_privileged: false,
            docker_mount_socket: false,
            meda_cold_boot: false,
            login: RunnerLogin {
                username: "cirun".into(),
                password: "unused".into(),
            },
        }
    }

    #[tokio::test]
    async fn linux_provision_sends_exactly_the_golden_requests_and_commands() {
        let ssh = FakeSsh::install().await;
        let meda = FakeApi::start("10.99.0.2", r#"{"images":[],"count":0}"#).await;
        let exec = MedaExecutor::with_client(
            crate::meda::client::MedaClient::with_base_url(&meda.base_url).unwrap(),
        );

        exec.provision(&linux_spec()).await.unwrap();

        let run: Vec<_> = meda
            .requests()
            .into_iter()
            .filter(|r| r.line.starts_with("POST "))
            .collect();
        assert_eq!(run.len(), 1, "{run:?}");
        assert!(run[0].line.starts_with("POST /api/v1/images/run "));
        assert_eq!(
            run[0].body,
            r#"{"image":"ubuntu-runner:latest","name":"cirun-golden-linux","memory":"8G","cpus":4,"disk":"50G"}"#
        );

        let key = crate::test_support::meda_key_path().display().to_string();
        let opts = [
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=10",
        ];
        let ssh_call = |cmd: &str| -> Vec<String> {
            let mut v = vec!["-i".to_string(), key.clone()];
            v.extend(opts.iter().map(|s| s.to_string()));
            v.extend([
                "--".to_string(),
                "cirun@10.99.0.2".to_string(),
                cmd.to_string(),
            ]);
            v
        };
        let calls = ssh.calls();
        assert_eq!(calls.len(), 3, "{calls:#?}");
        assert_eq!(calls[0].program, "ssh");
        assert_eq!(calls[0].args, ssh_call("echo SSH-OK"));
        assert_eq!(calls[1].program, "scp");
        let mut scp_args = calls[1].args.clone();
        assert!(scp_args[9].starts_with(&std::env::temp_dir().display().to_string()));
        scp_args[9] = "<local>".into();
        let mut want_scp = vec!["-i".to_string(), key.clone()];
        want_scp.extend(opts.iter().map(|s| s.to_string()));
        want_scp.extend([
            "--".to_string(),
            "<local>".to_string(),
            "cirun@10.99.0.2:/tmp/script_0.sh".to_string(),
        ]);
        assert_eq!(scp_args, want_scp);
        assert_eq!(ssh.upload(0), b"#!/bin/bash\necho provision\n");
        assert_eq!(calls[2].program, "ssh");
        assert_eq!(
            calls[2].args,
            ssh_call(
                "chmod +x /tmp/script_0.sh && sudo nohup bash /tmp/script_0.sh \
                 > /tmp/script_stdout.log 2> /tmp/script_stderr.log < /dev/null & echo $!"
            )
        );
    }
}

/// Windows guests: cold boot, PowerShell over SSH, SYSTEM scheduled task.
#[cfg(test)]
mod windows_tests {
    use super::*;
    use crate::executor::{Executor, GpuRequest, RunnerLogin};
    use crate::test_support::{FakeApi, FakeSsh};

    fn windows_spec() -> RunnerSpec {
        RunnerSpec {
            name: "cirun-win-1".into(),
            os: "windows".into(),
            provision_script: "Write-Output 'provision'\r\n".into(),
            image: "win2022-runner:latest".into(),
            cpu: 4,
            memory_gb: 8,
            disk_gb: 64,
            gpu: GpuRequest::None,
            docker_privileged: false,
            docker_mount_socket: false,
            meda_cold_boot: false,
            login: RunnerLogin {
                username: "cirun".into(),
                password: "unused".into(),
            },
        }
    }

    #[tokio::test]
    async fn windows_provision_cold_boots_and_starts_the_script_as_a_system_task() {
        let ssh = FakeSsh::install().await;
        let api = FakeApi::start("10.99.0.6", r#"{"images":[]}"#).await;
        let exec = MedaExecutor::with_client(
            crate::meda::client::MedaClient::with_base_url(&api.base_url).unwrap(),
        );

        exec.provision(&windows_spec()).await.unwrap();

        let run = api
            .requests()
            .into_iter()
            .find(|r| r.line.starts_with("POST /api/v1/images/run "))
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&run.body).unwrap();
        assert_eq!(body["image"], "win2022-runner:latest");
        assert_eq!(body["cold"], true, "Windows has no snapshot fast path");

        let calls = ssh.calls();
        let programs: Vec<&str> = calls.iter().map(|c| c.program.as_str()).collect();
        // Probe, upload, then one session that starts the task.
        assert_eq!(programs, ["ssh", "scp", "ssh"], "{calls:#?}");
        let last = |i: usize| calls[i].args.last().unwrap().clone();
        assert_eq!(last(0), "echo SSH-OK");
        assert_eq!(last(1), "cirun@10.99.0.6:.", "scp into the user's home");

        // Right after boot PowerShell can stall for minutes (Defender scans
        // it and its modules), so nothing sent over SSH may start it.
        for c in &calls {
            let joined = c.args.join(" ").to_lowercase();
            assert!(!joined.contains("powershell"), "{c:#?}");
        }

        let mut want = vec![0xEF, 0xBB, 0xBF];
        want.extend_from_slice(b"Write-Output 'provision'\r\n");
        assert_eq!(
            ssh.uploaded("cirun-provision.ps1"),
            want,
            "UTF-8 BOM so Windows PowerShell reads it as UTF-8"
        );

        assert_eq!(
            last(2),
            "mkdir \"C:\\cirun\" 2>nul & \
move /y \"%USERPROFILE%\\cirun-provision.ps1\" \"C:\\cirun\\provision.ps1\" \
&& schtasks /create /f /tn cirun-provision /xml \"%USERPROFILE%\\cirun-provision.xml\" \
&& schtasks /run /tn cirun-provision \
&& echo CIRUN-TASK-STARTED"
        );
    }

    /// The task definition schtasks imports: UTF-16LE with a BOM (the format
    /// Task Scheduler itself exports), run as SYSTEM with no time limit, and
    /// an action that runs the script with every stream in the log.
    #[tokio::test]
    async fn task_definition_runs_the_script_as_system_without_a_time_limit() {
        let ssh = FakeSsh::install().await;
        let api = FakeApi::start("10.99.0.11", r#"{"images":[]}"#).await;
        let exec = MedaExecutor::with_client(
            crate::meda::client::MedaClient::with_base_url(&api.base_url).unwrap(),
        );

        exec.provision(&windows_spec()).await.unwrap();

        let raw = ssh.uploaded("cirun-provision.xml");
        assert_eq!(&raw[..2], &[0xFF, 0xFE], "UTF-16LE BOM");
        let units: Vec<u16> = raw[2..]
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let xml = String::from_utf16(&units).unwrap();
        for needle in [
            "<?xml version=\"1.0\" encoding=\"UTF-16\"?>",
            "<UserId>S-1-5-18</UserId>",
            "<RunLevel>HighestAvailable</RunLevel>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<Command>powershell.exe</Command>",
            "<Arguments>-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command \
&quot;&amp; &apos;C:\\cirun\\provision.ps1&apos; *&gt; &apos;C:\\cirun\\provision.log&apos;&quot;</Arguments>",
        ] {
            assert!(xml.contains(needle), "missing {needle:?} in:\n{xml}");
        }
    }

    /// The provision script may reboot the VM (interactive runner mode) right
    /// after the task starts. Once started, the job is handed off: the agent
    /// must not probe the VM again, fail the provision or delete the VM. The
    /// VM goes away only through the normal end-of-job delete.
    #[tokio::test]
    async fn vm_unreachable_after_task_start_is_not_a_failure() {
        let ssh = FakeSsh::install().await;
        let api = FakeApi::start("10.99.0.7", r#"{"images":[]}"#).await;
        let exec = MedaExecutor::with_client(
            crate::meda::client::MedaClient::with_base_url(&api.base_url).unwrap(),
        );

        // SSH probe and the start session succeed; the VM then reboots.
        ssh.offline_after(2);
        exec.provision(&windows_spec()).await.unwrap();
        // Any later poll-side check of the runner must still see it alive.
        assert_eq!(
            exec.inspect("cirun-win-1").await.unwrap(),
            RunnerState::Healthy
        );

        assert_eq!(
            ssh.calls().len(),
            3,
            "no SSH after the task started: {:#?}",
            ssh.calls()
        );
        assert!(
            !api.requests().iter().any(|r| r.line.starts_with("DELETE ")),
            "VM must not be deleted: {:?}",
            api.requests()
        );
    }

    /// A large script with non-ASCII text arrives byte for byte.
    #[tokio::test]
    async fn large_script_arrives_intact() {
        let ssh = FakeSsh::install().await;
        let api = FakeApi::start("10.99.0.8", r#"{"images":[]}"#).await;
        let exec = MedaExecutor::with_client(
            crate::meda::client::MedaClient::with_base_url(&api.base_url).unwrap(),
        );
        let mut spec = windows_spec();
        spec.provision_script = (0..4000)
            .map(|i| format!("Write-Output 'line {i} \u{e9}\u{2713}'\r\n"))
            .collect();

        exec.provision(&spec).await.unwrap();

        let mut want = vec![0xEF, 0xBB, 0xBF];
        want.extend_from_slice(spec.provision_script.as_bytes());
        assert!(want.len() > 100_000);
        assert_eq!(ssh.uploaded("cirun-provision.ps1"), want);
    }

    /// A VM deleted while the agent waits for its SSH (meda answers 404)
    /// ends the provision at once instead of retrying SSH for 20 minutes.
    #[tokio::test]
    async fn vm_deleted_while_waiting_for_ssh_stops_the_retries() {
        let ssh = FakeSsh::install().await;
        ssh.offline_after(0);
        let api = FakeApi::start("10.99.0.9", r#"{"images":[]}"#).await;
        // Settle sees it running, the IP lookup finds it, then it is gone.
        api.vanish_after(2);
        let exec = MedaExecutor::with_client(
            crate::meda::client::MedaClient::with_base_url(&api.base_url).unwrap(),
        );

        let started = std::time::Instant::now();
        let err = exec.provision(&windows_spec()).await.unwrap_err();

        assert!(err.to_string().contains("gone"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(9),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(ssh.calls().len(), 1, "one SSH probe, then stop");
    }

    /// meda can race fetching the UEFI firmware on its first Windows boots,
    /// so Windows creates on a host go one at a time until one succeeds.
    /// After that, and for Linux always, creates run in parallel.
    #[tokio::test]
    async fn first_windows_creates_are_serialised_until_one_succeeds() {
        let api = FakeApi::start("10.99.0.10", r#"{"images":[]}"#).await;
        api.run_delay(Duration::from_millis(300));
        let exec = MedaExecutor::with_client(
            crate::meda::client::MedaClient::with_base_url(&api.base_url).unwrap(),
        );
        let named = |n: &str, os: &str| {
            let mut s = windows_spec();
            s.name = n.into();
            s.os = os.into();
            s
        };

        let (a, b) = (named("cirun-l1", "linux"), named("cirun-l2", "linux"));
        let (ra, rb) = tokio::join!(exec.spawn(&a), exec.spawn(&b));
        ra.unwrap();
        rb.unwrap();
        assert_eq!(
            api.take_max_concurrent_runs(),
            2,
            "Linux is never serialised"
        );

        let (a, b) = (named("cirun-w1", "windows"), named("cirun-w2", "windows"));
        let (ra, rb) = tokio::join!(exec.spawn(&a), exec.spawn(&b));
        ra.unwrap();
        rb.unwrap();
        assert_eq!(
            api.take_max_concurrent_runs(),
            1,
            "first Windows creates one at a time"
        );

        let (a, b) = (named("cirun-w3", "windows"), named("cirun-w4", "windows"));
        let (ra, rb) = tokio::join!(exec.spawn(&a), exec.spawn(&b));
        ra.unwrap();
        rb.unwrap();
        assert_eq!(
            api.take_max_concurrent_runs(),
            2,
            "parallel once one succeeded"
        );
    }
}
