//! Post-spawn lifecycle for Windows guests (meda): the Windows counterpart of
//! [`crate::provision_push`], which stays the Linux path untouched.
//!
//! The VM's SSH server is Win32-OpenSSH with PowerShell as its shell and no
//! bash. Steps:
//!
//!   1. wait for SSH (a cold Windows boot plus first-boot setup takes minutes),
//!   2. create `C:\cirun`,
//!   3. scp the provision script to `C:\cirun\provision.ps1` (UTF-8 with BOM,
//!      so Windows PowerShell 5.1 does not read it as ANSI),
//!   4. register and start a one-shot scheduled task that runs the script as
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

use crate::provision_push::PushFailure;
use crate::ssh::{copy_file, exec, test_connection, SshTarget};

/// Where the script lands on the VM, as scp (forward slashes) sees it.
const REMOTE_SCRIPT_SCP: &str = "C:/cirun/provision.ps1";
const TASK_NAME: &str = "cirun-provision";
/// Printed by the start command once the task is running.
const STARTED_MARKER: &str = "CIRUN-TASK-STARTED";

/// SSH readiness budget: a cold Windows boot runs first-boot setup
/// (Cloudbase-Init, sshd start) before SSH answers.
const SSH_ATTEMPTS: usize = 60;
const SSH_RETRY_DELAY: Duration = Duration::from_secs(10);

pub struct WindowsPushContext<'a> {
    pub vm_name: &'a str,
    pub vm_ip: &'a str,
    pub target: SshTarget,
    pub script: &'a str,
}

/// Run the Windows post-spawn lifecycle. On failure the diagnostics bag
/// carries a VM-side snapshot (task state and the provision log tail).
pub async fn push_and_start(ctx: &WindowsPushContext<'_>) -> Result<(), PushFailure> {
    use std::io::Write;

    let mut tmp =
        tempfile::NamedTempFile::new().map_err(|e| failure(format!("tempfile: {e}"), ctx, None))?;
    tmp.write_all(&script_bytes(ctx.script))
        .map_err(|e| failure(format!("write tempfile: {e}"), ctx, None))?;

    wait_for_ssh(&ctx.target)
        .await
        .map_err(|e| failure(format!("SSH not reachable: {e}"), ctx, None))?;

    exec(
        &ctx.target,
        &encoded_command(PREPARE_PS),
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| failure(format!("create C:\\cirun: {e}"), ctx, None))?;

    copy_file(&ctx.target, tmp.path(), REMOTE_SCRIPT_SCP)
        .await
        .map_err(|e| failure(format!("scp: {e}"), ctx, None))?;

    log::info!(
        "starting provision task: vm={} ip={}",
        ctx.vm_name,
        ctx.vm_ip
    );
    let started = exec(
        &ctx.target,
        &encoded_command(&start_task_ps()),
        Duration::from_secs(120),
    )
    .await;
    match started {
        Ok(out) if out.contains(STARTED_MARKER) => {
            log::info!("provision task started: vm={}", ctx.vm_name);
            Ok(())
        }
        Ok(out) => Err(diagnosed(format!("task did not start: {out}"), ctx).await),
        Err(e) => Err(diagnosed(format!("start task: {e}"), ctx).await),
    }
}

/// Script bytes as uploaded: UTF-8 with a BOM.
fn script_bytes(script: &str) -> Vec<u8> {
    let mut b = vec![0xEF, 0xBB, 0xBF];
    b.extend_from_slice(script.as_bytes());
    b
}

const PREPARE_PS: &str = "$ErrorActionPreference = 'Stop'; \
New-Item -ItemType Directory -Force -Path 'C:\\cirun' | Out-Null";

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

async fn wait_for_ssh(target: &SshTarget) -> Result<(), String> {
    let mut last = String::from("no attempts made");
    for attempt in 1..=SSH_ATTEMPTS {
        match test_connection(target).await {
            Ok(()) => {
                log::info!("SSH ready (attempt {attempt}/{SSH_ATTEMPTS})");
                return Ok(());
            }
            Err(e) => {
                last = e.to_string();
                if attempt < SSH_ATTEMPTS {
                    log::info!("SSH not ready (attempt {attempt}/{SSH_ATTEMPTS}): {e}");
                    tokio::time::sleep(SSH_RETRY_DELAY).await;
                }
            }
        }
    }
    Err(last)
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
    let diag = match exec(
        &ctx.target,
        &encoded_command(&diagnostic_ps()),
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
