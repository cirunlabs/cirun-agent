//! Post-spawn lifecycle for Windows guests (meda): the Windows counterpart of
//! [`crate::provision_push`], which stays the Linux path untouched.
//!
//! The VM's SSH server is Win32-OpenSSH (default shell cmd.exe or PowerShell,
//! no bash). Steps:
//!
//!   1. wait for SSH (a cold Windows boot plus first-boot setup takes minutes),
//!   2. in one SSH session: create `C:\cirun`, write the provision script
//!      streamed as base64 on stdin to `C:\cirun\provision.ps1` (UTF-8 with
//!      BOM, so Windows PowerShell 5.1 does not read it as ANSI), then
//!   3. register and start a one-shot scheduled task that runs the script as
//!      SYSTEM, logging to `C:\cirun\provision.log`.
//!
//! A scheduled task, not `Start-Process`: Win32-OpenSSH puts every process
//! of a session in a job object that is killed when the session closes, so a
//! child started from SSH would die with it. SYSTEM matches the account the
//! same script runs as on cloud Windows VMs.
//!
//! Every remote command is sent as `powershell -EncodedCommand`, so it runs
//! the same whatever the default shell is and needs no quote escaping.

use std::time::Duration;

use crate::provision_push::{wait_for_ssh, PushFailure};
use crate::ssh::{exec_with_input, SshTarget};

const TASK_NAME: &str = "cirun-provision";
/// Printed by the start command once the task is running.
const STARTED_MARKER: &str = "CIRUN-TASK-STARTED";

/// SSH readiness budget, at least 20 minutes: a Server 2025 cold boot runs
/// first-boot setup (Cloudbase-Init creating the user, sshd start) before SSH
/// answers. Each failed probe also spends up to its own connect timeout.
const SSH_ATTEMPTS: usize = 120;
const SSH_RETRY_DELAY: Duration = Duration::from_secs(10);

pub struct WindowsPushContext<'a> {
    /// Asked between SSH attempts whether the VM still exists.
    pub meda: &'a crate::meda::client::MedaClient,
    pub vm_name: &'a str,
    pub vm_ip: &'a str,
    pub target: SshTarget,
    pub script: &'a str,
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
    wait_for_ssh_while_vm_exists(ctx).await?;
    log::info!("windows provision: vm={} SSH ready", ctx.vm_name);

    // One session: the script goes as base64 on stdin (ASCII, so no console
    // encoding can alter it), the remote side decodes it to the file byte for
    // byte, then registers and starts the task. No scp involved.
    let bytes = script_bytes(ctx.script);
    let started = exec_with_input(
        &ctx.target,
        &encoded_command(&write_and_start_ps()),
        base64(&bytes).into_bytes(),
        Duration::from_secs(180),
    )
    .await;
    match started {
        Ok(out) if out.contains(STARTED_MARKER) => {
            log::info!(
                "windows provision: vm={} script written to C:\\cirun\\provision.ps1 ({} bytes)",
                ctx.vm_name,
                bytes.len()
            );
            log::info!(
                "windows provision: vm={} task {TASK_NAME} started as SYSTEM, log C:\\cirun\\provision.log",
                ctx.vm_name
            );
            Ok(())
        }
        Ok(out) => Err(diagnosed(format!("task did not start: {out}"), ctx).await),
        Err(e) => Err(diagnosed(format!("start task: {e}"), ctx).await),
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

/// Create `C:\cirun`, write stdin's base64 to `C:\cirun\provision.ps1`,
/// then register and start the task.
fn write_and_start_ps() -> String {
    format!(
        "$ErrorActionPreference = 'Stop'; \
New-Item -ItemType Directory -Force -Path 'C:\\cirun' | Out-Null; \
$b = [Convert]::FromBase64String(([Console]::In.ReadToEnd() -replace '\\s', '')); \
[IO.File]::WriteAllBytes('C:\\cirun\\provision.ps1', $b); \
{}",
        start_task_ps()
    )
}

fn start_task_ps() -> String {
    format!(
        "$ErrorActionPreference = 'Stop'; \
Set-Content -Path 'C:\\cirun\\launch.ps1' -Encoding ASCII \
-Value '& C:\\cirun\\provision.ps1 *> C:\\cirun\\provision.log'; \
$a = New-ScheduledTaskAction -Execute 'powershell.exe' \
-Argument '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File C:\\cirun\\launch.ps1'; \
$p = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest; \
$s = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) \
-AllowStartIfOnBatteries -DontStopIfGoingOnBatteries; \
Register-ScheduledTask -TaskName '{TASK_NAME}' -Action $a -Principal $p -Settings $s -Force | Out-Null; \
Start-ScheduledTask -TaskName '{TASK_NAME}'; \
Write-Output '{STARTED_MARKER}'"
    )
}

fn diagnostic_ps() -> String {
    format!(
        "$ErrorActionPreference = 'SilentlyContinue'; \
Write-Output '=== task ==='; Get-ScheduledTask -TaskName '{TASK_NAME}' | Format-List TaskName,State; \
Get-ScheduledTaskInfo -TaskName '{TASK_NAME}' | Format-List LastRunTime,LastTaskResult; \
Write-Output '=== C:\\cirun ==='; Get-ChildItem 'C:\\cirun' | Format-Table Name,Length; \
Write-Output '=== provision.log (tail 50) ==='; Get-Content -Tail 50 'C:\\cirun\\provision.log'; \
Write-Output '=== END ==='"
    )
}

/// `powershell -EncodedCommand`: base64 of the UTF-16LE script.
pub fn encoded_command(ps: &str) -> String {
    let utf16: Vec<u8> = ps.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    format!(
        "powershell -NoProfile -NonInteractive -EncodedCommand {}",
        base64(&utf16)
    )
}

fn base64(input: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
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

/// Failure after the script is on the VM: grab a post-mortem first.
async fn diagnosed(message: String, ctx: &WindowsPushContext<'_>) -> PushFailure {
    let diag = match exec_with_input(
        &ctx.target,
        &encoded_command(&diagnostic_ps()),
        Vec::new(),
        Duration::from_secs(30),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => format!("(diagnostic capture failed: {e})"),
    };
    log::warn!(
        "windows provision failed: vm={} ip={} error={message}\n--- diagnostics ---\n{diag}",
        ctx.vm_name,
        ctx.vm_ip
    );
    failure(message, ctx, Some(diag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_command_is_base64_of_utf16le() {
        assert_eq!(
            encoded_command("echo hi"),
            "powershell -NoProfile -NonInteractive -EncodedCommand ZQBjAGgAbwAgAGgAaQA="
        );
    }

    #[test]
    fn base64_pads_short_tails() {
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
    }
}
