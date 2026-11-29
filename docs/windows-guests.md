# Windows runners on meda hosts

A Linux host running meda can serve Windows GitHub Actions runners. cirun
sends the agent a Windows runner with `os: windows`, `executor: meda`, the
image name from `.cirun.yml` and a complete PowerShell provision script. The
agent boots the VM, delivers the script and starts it; the script installs and
registers the runner and reports back to cirun itself. The VM is deleted after
the job, like a Linux VM.

## Host requirements

- The agent's `meda serve` must be a meda build with Windows guest support.
  The agent uses an existing meda binary if it finds one and installs nothing
  over it. meda fetches its pinned UEFI firmware (`CLOUDHV.fd`) itself.
- The Windows image imported into that same meda (same asset dir the agent's
  `meda serve` reads), from an installed raw disk:
  `meda create-image meda-windows-test --from-disk <installed raw disk> --os windows`.
  An image imported by a test harness into its own `MEDA_ASSET_DIR` is not
  visible to the agent's meda.
- Enable Windows with `CIRUN_MEDA_WINDOWS=1` in the agent's environment.
  meda's `GET /api/v1/images` does not list images yet (it always returns an
  empty list), so automatic detection cannot fire today. Once it lists images,
  the agent serves Windows by itself when an entry has `"os": "windows"` or,
  with no `os`, a name containing `windows` (any case). With neither, the
  agent serves Linux only and sends exactly the poll body it always sent. The
  agent logs `meda serves windows: yes (...)` / `no` whenever this changes.
- Inside the image: OpenSSH Server running at boot, and first-boot setup
  (Cloudbase-Init) creating an administrator `cirun` that accepts meda's SSH
  key (`~/.meda/ssh/id_ed25519` of the user running the agent). PowerShell
  5.1 or later with the ScheduledTasks module (any Windows Server 2019+ or
  Windows 10+ has it). The SSH default shell may be cmd.exe or PowerShell:
  the agent wraps every command in `powershell -EncodedCommand`.
- meda reports the VM's reachable address as `ip` in `GET /api/v1/vms/<name>`,
  as it does for Linux VMs.

## Image requirements

For whoever builds the meda Windows image. Run these as SYSTEM in the image
build or first-boot script (HKCU does not exist there):

- `$ProgressPreference = 'SilentlyContinue'` (download speed).
- OpenSSH Server: `Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0; Start-Service sshd; Set-Service sshd -StartupType Automatic`.
- meda's public key in `$env:ProgramData\ssh\administrators_authorized_keys`, then
  `icacls $env:ProgramData\ssh\administrators_authorized_keys /inheritance:r /grant Administrators:F /grant SYSTEM:F`.
- OOBE off, DWORDs under `HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\OOBE`:
  `PrivacyConsentStatus=1`, `SkipMachineOOBE=1`, `ProtectYourPC=3`, `SkipUserOOBE=1`.
- No passwords baked into the image. The provision script generates them per VM.

## What the agent does for a Windows runner

1. `POST /api/v1/images/run` with `"cold": true` (Windows has no snapshot fast
   path), the image, and CPU, memory and disk from `instance_type`.
2. Waits for `running`, then for an IP, then for SSH (up to 20 minutes; cold
   boot plus first-boot setup is slow).
3. Over SSH as `cirun`, every command sent as
   `powershell -NoProfile -NonInteractive -EncodedCommand <base64>`:
   - creates `C:\cirun`,
   - writes the script to `C:\cirun\provision.ps1` (UTF-8 with BOM) in
     base64 chunks, one SSH command each, every command under cmd.exe's
     8191-character limit (no scp, so the scp protocol does not matter),
   - registers and starts the scheduled task `cirun-provision`, running the
     script as SYSTEM with output in `C:\cirun\provision.log`.
     A scheduled task is used because Windows OpenSSH kills every process of
     a session when the session closes.
4. Once the task has started, the job is handed off. The script may reboot
   the VM (interactive runner mode); the agent does not contact the VM again,
   and a reboot or SSH drop is not a failure. The VM is deleted only when
   cirun asks for it at the end of the job, as for Linux.
5. If any step before that fails, it attaches the task state and the tail of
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

## Box dev rollout

Build on the host from the branch:

```bash
git clone --branch feat/windows-meda-guests https://github.com/cirunlabs/cirun-agent
cd cirun-agent && cargo build --release --locked
install -m 0755 target/release/cirun-agent /usr/local/bin/cirun-agent
```

`/etc/cirun-agent/dev.env` (mode 0600, root):

```bash
CIRUN_API_URL=https://<dev-backend-host>/api/v1
CIRUN_API_TOKEN=<dev agent token>
CIRUN_MEDA_WINDOWS=1
CIRUN_MEDA_BIN=/var/lib/meda-windows-src/target/release/meda
HOME=/root
```

`HOME` must be the home whose `.meda/ssh/id_ed25519` the agent and meda use.
Systemd drop-in `/etc/systemd/system/cirun-agent.service.d/windows-dev.conf`
(keeps the token out of the process arguments; keep any other flags the
existing unit passes, such as `--executors`):

```ini
[Service]
EnvironmentFile=/etc/cirun-agent/dev.env
ExecStart=
ExecStart=/usr/local/bin/cirun-agent --verbose
```

The agent asks meda's API (`GET http://127.0.0.1:7777/api/v1/vms`) whether it
is up. If it answers, the agent uses it as is, whichever meda build that is, so
stop any older `meda serve` (or run the Windows build as its own unit). If it
does not answer, the agent starts `meda serve --port 7777` from
`CIRUN_MEDA_BIN`, waits up to 30 s for it, and checks every 10 s from then on,
starting it again whenever the API stops answering. Then
`systemctl daemon-reload && systemctl restart cirun-agent` and watch
`journalctl -u cirun-agent -f` for `meda serves windows: yes (CIRUN_MEDA_WINDOWS=1)`
and the `windows provision:` lines.
