# Windows runners on meda hosts

A Linux host running meda can serve Windows GitHub Actions runners. cirun
sends the agent a Windows runner with `os: windows`, `executor: meda`, the
image name from `.cirun.yml` and a complete PowerShell provision script. The
agent boots the VM, delivers the script and starts it; the script installs and
registers the runner and reports back to cirun itself. The VM is deleted after
the job, like a Linux VM.

## Host requirements

- meda with Windows guest support, already installed and running
  (`meda serve`). The agent uses an existing meda binary if it finds one and
  installs nothing over it.
- A meda image whose `GET /api/v1/images` entry has `"os": "windows"`, or,
  when meda reports no `os`, whose name contains `windows` (any case). The
  agent checks this on every poll; with no such image it serves Linux only and
  sends exactly the poll body it always sent. `CIRUN_MEDA_WINDOWS=1` in the
  agent's environment serves Windows regardless of the image list. The agent
  logs `meda serves windows: yes (...)` / `no` whenever this changes.
- Inside the image: OpenSSH Server running at boot, and first-boot setup
  (Cloudbase-Init) creating an administrator `cirun` that accepts meda's SSH
  key (`~/.meda/ssh/id_ed25519` of the user running the agent). PowerShell
  5.1 or later with the ScheduledTasks module (any Windows Server 2019+ or
  Windows 10+ has it).
- meda reports the VM's reachable address as `ip` in `GET /api/v1/vms/<name>`,
  as it does for Linux VMs.

## What the agent does for a Windows runner

1. `POST /api/v1/images/run` with `"cold": true` (Windows has no snapshot fast
   path), the image, and CPU, memory and disk from `instance_type`.
2. Waits for `running`, then for an IP, then for SSH (up to 20 minutes; cold
   boot plus first-boot setup is slow).
3. Over SSH as `cirun`, every command sent as
   `powershell -NoProfile -NonInteractive -EncodedCommand <base64>`:
   - creates `C:\cirun`,
   - copies the script with scp to `C:\cirun\provision.ps1` (UTF-8 with BOM),
   - registers and starts the scheduled task `cirun-provision`, running the
     script as SYSTEM with output in `C:\cirun\provision.log`.
     A scheduled task is used because Windows OpenSSH kills every process of
     a session when the session closes.
4. On failure it attaches the task state and the tail of
   `C:\cirun\provision.log` to the error reported to cirun, then deletes the VM.

## .cirun.yml

```yaml
runners:
  - name: windows-onprem
    cloud: on_prem
    instance_type: 4vcpu-8gb-64gb
    machine_image: <windows image name>
    labels:
      - cirun-windows-onprem
```

```yaml
jobs:
  build:
    runs-on: "cirun-windows-onprem--${{ github.run_id }}"
```

`instance_type` is `<cpus>vcpu-<memory>gb-<disk>gb`. `machine_image` is the
meda image name as passed to `meda run`.
