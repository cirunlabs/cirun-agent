//! Post-spawn lifecycle for Windows guests (meda): the Windows counterpart of
//! [`crate::provision_push`], which stays the Linux path untouched.
//!
//! The VM's SSH server is Win32-OpenSSH with its default shell, cmd.exe.
//! Steps:
//!
//!   1. wait for SSH (a cold Windows boot plus first-boot setup takes minutes),
//!   2. scp the provision script (UTF-8 with BOM, so Windows PowerShell 5.1
//!      does not read it as ANSI) and a Task Scheduler definition into the
//!      user's home,
//!   3. in one cmd.exe command: move the script to `C:\cirun\provision.ps1`,
//!      create the task with `schtasks /create /xml` and start it with
//!      `schtasks /run`. The task runs the script as SYSTEM, logging to
//!      `C:\cirun\provision.log`.
//!
//! A scheduled task, not a child process: Win32-OpenSSH puts every process
//! of a session in a job object that is killed when the session closes, so a
//! child started from SSH would die with it. SYSTEM matches the account the
//! same script runs as on cloud Windows VMs.
//!
//! Nothing sent over SSH starts PowerShell. Right after boot, PowerShell's
//! start and first module load can stall for minutes while Defender and
//! Windows Update do start-up work; cmd.exe, scp and schtasks.exe do not.
//! Only the task's own action runs PowerShell, outside any SSH timeout.
//!
//! Steps 2 and 3 are retried on the same VM before the provision fails
//! (which makes the caller delete the VM and create a new one).

use std::path::Path;
use std::time::{Duration, Instant};

use crate::provision_push::{wait_for_ssh, PushFailure};
use crate::ssh::{exec_with_input, upload, SshTarget};

const TASK_NAME: &str = "cirun-provision";
/// Printed by the start command once the task is running.
const STARTED_MARKER: &str = "CIRUN-TASK-STARTED";
/// File names scp writes into the SSH user's home directory.
const SCRIPT_UPLOAD: &str = "cirun-provision.ps1";
const TASK_XML_UPLOAD: &str = "cirun-provision.xml";
/// Lines of `C:\cirun\provision.log` kept in failure diagnostics.
const LOG_TAIL_LINES: usize = 50;

/// SSH readiness budget, at least 20 minutes: a Server 2025 cold boot runs
/// first-boot setup (Cloudbase-Init creating the user, sshd start) before SSH
/// answers. Each failed probe also spends up to its own connect timeout.
const SSH_ATTEMPTS: usize = 120;
const SSH_RETRY_DELAY: Duration = Duration::from_secs(10);

/// How the upload-and-start step is retried on the same VM.
pub struct StartPolicy {
    /// Tries of upload plus start before the provision fails.
    pub attempts: usize,
    /// Limit for each of the upload and the start command.
    pub step_timeout: Duration,
    /// Pause between tries.
    pub retry_delay: Duration,
}

impl Default for StartPolicy {
    fn default() -> Self {
        // When it works, upload plus start takes seconds. Three tries cost at
        // most about 4 minutes, about what deleting and recreating costs.
        Self {
            attempts: 3,
            step_timeout: Duration::from_secs(60),
            retry_delay: Duration::from_secs(10),
        }
    }
}

pub struct WindowsPushContext<'a> {
    /// Asked between SSH attempts whether the VM still exists.
    pub meda: &'a crate::meda::client::MedaClient,
    pub vm_name: &'a str,
    pub vm_ip: &'a str,
    pub target: SshTarget,
    pub script: &'a str,
    pub start: StartPolicy,
}

/// Run the Windows post-spawn lifecycle. On failure the diagnostics bag
/// carries a VM-side snapshot (task state and the provision log tail).
pub async fn push_and_start(ctx: &WindowsPushContext<'_>) -> Result<(), PushFailure> {
    log::info!(
        "windows provision: vm={} ip={} waiting for SSH (up to {} attempts, {}s apart)",
        ctx.vm_name,
        ctx.vm_ip,
        SSH_ATTEMPTS,
        SSH_RETRY_DELAY.as_secs()
    );
    let t = Instant::now();
    wait_for_ssh_while_vm_exists(ctx).await?;
    log::info!(
        "windows provision: vm={} SSH ready after {:.1}s",
        ctx.vm_name,
        t.elapsed().as_secs_f64()
    );

    let staged =
        tempfile::tempdir().map_err(|e| failure(format!("stage upload files: {e}"), ctx, None))?;
    let script = staged.path().join(SCRIPT_UPLOAD);
    let task_xml = staged.path().join(TASK_XML_UPLOAD);
    std::fs::write(&script, script_bytes(ctx.script))
        .and_then(|()| std::fs::write(&task_xml, utf16le_with_bom(&task_xml_text())))
        .map_err(|e| failure(format!("stage upload files: {e}"), ctx, None))?;

    let policy = &ctx.start;
    let mut last = String::new();
    for attempt in 1..=policy.attempts {
        match upload_and_start(ctx, &script, &task_xml, attempt).await {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
        if attempt == policy.attempts {
            break;
        }
        if let Ok(false) = ctx.meda.vm_exists(ctx.vm_name).await {
            return Err(failure(
                format!("VM is gone (deleted while starting the task): {last}"),
                ctx,
                None,
            ));
        }
        log::warn!(
            "windows provision: vm={} start attempt {attempt}/{} failed, retrying on the same VM in {}s: {last}",
            ctx.vm_name,
            policy.attempts,
            policy.retry_delay.as_secs()
        );
        tokio::time::sleep(policy.retry_delay).await;
    }
    Err(diagnosed(
        format!(
            "start task failed {} times on the same VM; last: {last}",
            policy.attempts
        ),
        ctx,
    )
    .await)
}

/// One try: upload both files, then create and run the task.
async fn upload_and_start(
    ctx: &WindowsPushContext<'_>,
    script: &Path,
    task_xml: &Path,
    attempt: usize,
) -> Result<(), String> {
    let of = ctx.start.attempts;
    let timeout = ctx.start.step_timeout;

    let t = Instant::now();
    let uploaded = upload(&ctx.target, &[script, task_xml], ".", timeout).await;
    let secs = t.elapsed().as_secs_f64();
    if let Err(e) = uploaded {
        log::warn!(
            "windows provision: vm={} upload attempt {attempt}/{of} failed after {secs:.1}s",
            ctx.vm_name
        );
        return Err(format!("upload: {e}"));
    }
    log::info!(
        "windows provision: vm={} upload attempt {attempt}/{of} took {secs:.1}s",
        ctx.vm_name
    );

    let t = Instant::now();
    let started = exec_with_input(&ctx.target, &start_cmd(), Vec::new(), timeout).await;
    let secs = t.elapsed().as_secs_f64();
    match started {
        Ok(out) if out.contains(STARTED_MARKER) => {
            log::info!(
                "windows provision: vm={} task {TASK_NAME} started as SYSTEM in {secs:.1}s \
(attempt {attempt}/{of}), log C:\\cirun\\provision.log",
                ctx.vm_name
            );
            Ok(())
        }
        Ok(out) => {
            log::warn!(
                "windows provision: vm={} start attempt {attempt}/{of} ended after {secs:.1}s without starting the task",
                ctx.vm_name
            );
            Err(format!("task did not start: {out}"))
        }
        Err(e) => {
            log::warn!(
                "windows provision: vm={} start attempt {attempt}/{of} failed after {secs:.1}s",
                ctx.vm_name
            );
            Err(format!("start task: {e}"))
        }
    }
}

/// [`wait_for_ssh`] one attempt at a time, stopping as soon as meda says
/// the VM was deleted (otherwise a deleted VM keeps this task retrying SSH
/// for the full budget).
async fn wait_for_ssh_while_vm_exists(ctx: &WindowsPushContext<'_>) -> Result<(), PushFailure> {
    let mut last = String::new();
    for attempt in 1..=SSH_ATTEMPTS {
        match wait_for_ssh(&ctx.target, 1, Duration::ZERO).await {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
        if let Ok(false) = ctx.meda.vm_exists(ctx.vm_name).await {
            log::info!(
                "windows provision: vm={} is gone (deleted); stopping SSH retries",
                ctx.vm_name
            );
            return Err(failure(
                format!("VM is gone (deleted while waiting for SSH): {last}"),
                ctx,
                None,
            ));
        }
        if attempt < SSH_ATTEMPTS {
            log::info!("SSH not ready (attempt {attempt}/{SSH_ATTEMPTS}): {last}");
            tokio::time::sleep(SSH_RETRY_DELAY).await;
        }
    }
    Err(failure(format!("SSH not reachable: {last}"), ctx, None))
}

/// Script bytes as uploaded: UTF-8 with a BOM.
fn script_bytes(script: &str) -> Vec<u8> {
    let mut b = vec![0xEF, 0xBB, 0xBF];
    b.extend_from_slice(script.as_bytes());
    b
}

/// UTF-16LE with a BOM: how Task Scheduler exports task XML, and what
/// `schtasks /create /xml` reads.
fn utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut b = vec![0xFF, 0xFE];
    b.extend(text.encode_utf16().flat_map(|u| u.to_le_bytes()));
    b
}

/// Escape text for an XML element body.
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Task definition: run the script as SYSTEM (S-1-5-18), elevated, with no
/// time limit and no battery conditions, every output stream to the log.
/// No trigger: `schtasks /run` starts it.
fn task_xml_text() -> String {
    let args = "-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command \
\"& 'C:\\cirun\\provision.ps1' *> 'C:\\cirun\\provision.log'\"";
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n\
  <Principals>\r\n\
    <Principal id=\"Author\">\r\n\
      <UserId>S-1-5-18</UserId>\r\n\
      <RunLevel>HighestAvailable</RunLevel>\r\n\
    </Principal>\r\n\
  </Principals>\r\n\
  <Settings>\r\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\r\n\
    <Enabled>true</Enabled>\r\n\
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\r\n\
  </Settings>\r\n\
  <Actions Context=\"Author\">\r\n\
    <Exec>\r\n\
      <Command>powershell.exe</Command>\r\n\
      <Arguments>{}</Arguments>\r\n\
    </Exec>\r\n\
  </Actions>\r\n\
</Task>\r\n",
        xml_escape(args)
    )
}

/// cmd.exe: put the uploaded script in `C:\cirun`, create the task from the
/// uploaded XML (replacing one left by an earlier try) and run it. `&` runs
/// the next command whatever `mkdir` returned (the directory may exist);
/// `&&` stops at the first failure, so the marker means the task started.
fn start_cmd() -> String {
    format!(
        "mkdir \"C:\\cirun\" 2>nul & \
move /y \"%USERPROFILE%\\{SCRIPT_UPLOAD}\" \"C:\\cirun\\provision.ps1\" \
&& schtasks /create /f /tn {TASK_NAME} /xml \"%USERPROFILE%\\{TASK_XML_UPLOAD}\" \
&& schtasks /run /tn {TASK_NAME} \
&& echo {STARTED_MARKER}"
    )
}

/// cmd.exe post-mortem: task state, what reached the VM, the provision log.
/// `&` so every section runs even when an earlier one fails.
fn diagnostic_cmd() -> String {
    format!(
        "echo === task === & schtasks /query /tn {TASK_NAME} /v /fo list \
& echo === C:\\cirun === & dir \"C:\\cirun\" \
& echo === uploads === & dir \"%USERPROFILE%\\cirun-provision.*\" \
& echo {LOG_START} & type \"C:\\cirun\\provision.log\" \
& echo {LOG_END}"
    )
}

const LOG_START: &str = "=== provision.log ===";
const LOG_END: &str = "=== END ===";

/// Keep only the last [`LOG_TAIL_LINES`] lines of the provision log section
/// of [`diagnostic_cmd`]'s output; everything else as it came.
fn tail_provision_log(out: &str) -> String {
    let Some(start) = out
        .find(LOG_START)
        .and_then(|i| out[i..].find('\n').map(|j| i + j + 1))
    else {
        return out.to_string();
    };
    let end = out[start..].rfind(LOG_END).map_or(out.len(), |i| start + i);
    let lines: Vec<&str> = out[start..end].split_inclusive('\n').collect();
    if lines.len() <= LOG_TAIL_LINES {
        return out.to_string();
    }
    let omitted = lines.len() - LOG_TAIL_LINES;
    format!(
        "{}({omitted} earlier lines omitted)\r\n{}{}",
        &out[..start],
        lines[omitted..].concat(),
        &out[end..]
    )
}

fn failure(message: String, ctx: &WindowsPushContext<'_>, vm_diag: Option<String>) -> PushFailure {
    let mut d = serde_json::Map::new();
    d.insert("vm_name".into(), ctx.vm_name.into());
    d.insert("vm_ip".into(), ctx.vm_ip.into());
    d.insert("guest_os".into(), "windows".into());
    if let Some(diag) = vm_diag {
        d.insert("vm_diagnostics".into(), diag.into());
    }
    PushFailure {
        message,
        diagnostics: d,
    }
}

/// Failure after SSH was ready: grab a post-mortem first.
async fn diagnosed(message: String, ctx: &WindowsPushContext<'_>) -> PushFailure {
    let t = Instant::now();
    let diag = match exec_with_input(
        &ctx.target,
        &diagnostic_cmd(),
        Vec::new(),
        Duration::from_secs(30),
    )
    .await
    {
        Ok(out) => tail_provision_log(&out),
        Err(e) => format!("(diagnostic capture failed: {e})"),
    };
    log::warn!(
        "windows provision failed: vm={} ip={} error={message}\n--- diagnostics ({:.1}s) ---\n{diag}",
        ctx.vm_name,
        ctx.vm_ip,
        t.elapsed().as_secs_f64()
    );
    failure(message, ctx, Some(diag))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meda::client::MedaClient;
    use crate::ssh::SshAuth;
    use crate::test_support::{FakeApi, FakeSsh};

    /// A VM the fake meda knows (so `vm_exists` is true) and a policy short
    /// enough for tests.
    async fn running_vm(api: &FakeApi, name: &str) -> MedaClient {
        reqwest::Client::new()
            .post(format!("{}/images/run", api.base_url))
            .body(format!(r#"{{"name":"{name}"}}"#))
            .send()
            .await
            .unwrap();
        MedaClient::with_base_url(&api.base_url).unwrap()
    }

    fn ctx<'a>(meda: &'a MedaClient, name: &'a str) -> WindowsPushContext<'a> {
        WindowsPushContext {
            meda,
            vm_name: name,
            vm_ip: "10.99.1.1",
            target: SshTarget::new(
                "10.99.1.1".into(),
                "cirun".into(),
                SshAuth::Key("/tmp/k".into()),
            )
            .unwrap(),
            script: "Write-Output 'provision'\r\n",
            start: StartPolicy {
                attempts: 3,
                step_timeout: Duration::from_millis(1500),
                retry_delay: Duration::from_millis(10),
            },
        }
    }

    fn succeeds(r: Result<(), PushFailure>) {
        if let Err(f) = r {
            panic!("provision failed: {}", f.message);
        }
    }

    fn programs(ssh: &FakeSsh) -> Vec<String> {
        ssh.calls().into_iter().map(|c| c.program).collect()
    }

    /// A start command that hangs is retried on the same VM: the VM is kept
    /// and the provision succeeds.
    #[tokio::test]
    async fn hung_start_is_retried_on_the_same_vm() {
        let ssh = FakeSsh::install().await;
        let api = FakeApi::start("10.99.1.1", r#"{"images":[]}"#).await;
        let meda = running_vm(&api, "win-a").await;
        ssh.hang_call(2); // the first start command

        succeeds(push_and_start(&ctx(&meda, "win-a")).await);

        assert_eq!(programs(&ssh), ["ssh", "scp", "ssh", "scp", "ssh"]);
    }

    /// Every try hangs: the provision fails after the configured tries, with
    /// a post-mortem gathered by cmd.exe (no PowerShell) attached.
    #[tokio::test]
    async fn start_that_never_completes_fails_after_all_tries_with_diagnostics() {
        let ssh = FakeSsh::install().await;
        let api = FakeApi::start("10.99.1.1", r#"{"images":[]}"#).await;
        let meda = running_vm(&api, "win-b").await;
        for n in [2, 3, 4] {
            ssh.hang_call(n);
        }
        ssh.respond(
            5,
            "=== task ===\r\nERROR: The system cannot find the file specified.\r\n",
        );

        let f = push_and_start(&ctx(&meda, "win-b"))
            .await
            .expect_err("provision must fail");

        assert!(f.message.contains("3 times"), "{}", f.message);
        assert!(f.message.contains("timed out"), "{}", f.message);
        assert_eq!(
            programs(&ssh),
            ["ssh", "scp", "ssh", "scp", "ssh", "scp", "ssh", "ssh"]
        );
        let diag_cmd = ssh.calls().last().unwrap().args.last().unwrap().clone();
        assert!(
            !diag_cmd.to_lowercase().contains("powershell"),
            "{diag_cmd}"
        );
        assert!(f.diagnostics["vm_diagnostics"]
            .as_str()
            .unwrap()
            .contains("cannot find the file"));
    }

    /// A VM deleted between tries ends the provision without more tries.
    #[tokio::test]
    async fn vm_deleted_between_tries_stops_retrying() {
        let ssh = FakeSsh::install().await;
        let api = FakeApi::start("10.99.1.1", r#"{"images":[]}"#).await;
        let meda = MedaClient::with_base_url(&api.base_url).unwrap(); // never started: 404
        ssh.hang_call(2);

        let f = push_and_start(&ctx(&meda, "win-c"))
            .await
            .expect_err("provision must fail");

        assert!(f.message.contains("gone"), "{}", f.message);
        assert_eq!(programs(&ssh), ["ssh", "scp", "ssh"]);
    }

    /// The start command's own output (cmd.exe printed something, but not the
    /// marker, e.g. a schtasks error) is a failed try, not a success.
    #[tokio::test]
    async fn start_without_the_marker_is_a_failed_try() {
        let ssh = FakeSsh::install().await;
        let api = FakeApi::start("10.99.1.1", r#"{"images":[]}"#).await;
        let meda = running_vm(&api, "win-d").await;
        ssh.respond(2, "ERROR: Access is denied.\r\n");

        succeeds(push_and_start(&ctx(&meda, "win-d")).await);

        assert_eq!(programs(&ssh), ["ssh", "scp", "ssh", "scp", "ssh"]);
    }

    /// cmd.exe has no tail, so the whole log comes back; only its last lines
    /// are kept, and the sections around it stay whole.
    #[test]
    fn diagnostics_keep_the_tail_of_the_provision_log() {
        let log: String = (1..=200).map(|i| format!("log line {i}\r\n")).collect();
        let out = format!(
            "=== task ===\r\nStatus: Ready\r\n=== provision.log ===\r\n{log}=== END ===\r\n"
        );

        let kept = tail_provision_log(&out);

        assert!(kept.starts_with("=== task ===\r\nStatus: Ready\r\n=== provision.log ===\r\n"));
        assert!(kept.contains("(150 earlier lines omitted)"), "{kept}");
        assert!(!kept.contains("log line 150\r\n"), "{kept}");
        assert!(kept.contains("log line 151\r\n"), "{kept}");
        assert!(kept.ends_with("log line 200\r\n=== END ===\r\n"), "{kept}");
    }

    #[test]
    fn diagnostics_without_a_log_section_are_unchanged() {
        let out = "(diagnostic capture failed: timed out)";
        assert_eq!(tail_provision_log(out), out);
    }

    #[test]
    fn xml_escape_escapes_markup_and_quotes() {
        assert_eq!(
            xml_escape(r#"& 'a' *> "b" <c>"#),
            "&amp; &apos;a&apos; *&gt; &quot;b&quot; &lt;c&gt;"
        );
    }
}
