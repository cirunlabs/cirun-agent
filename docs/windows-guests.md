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
  5.1 or later (it runs the provision script). The SSH default shell must be
  cmd.exe, which is Win32-OpenSSH's default: do not set `DefaultShell` to
  PowerShell. scp must work for that user (Win32-OpenSSH's default
  `Subsystem sftp sftp-server.exe` does).
- meda reports the VM's reachable address as `ip` in `GET /api/v1/vms/<name>`,
  as it does for Linux VMs.
- `CIRUN_MEDA_BIN` (optional) points the agent at a specific meda binary.
  The agent uses the meda API on port 7777 if it answers, whichever build that
  is; otherwise it starts `meda serve --port 7777` itself and restarts it
  whenever the API stops answering.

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
3. Starts the script without running PowerShell over SSH. Right after boot,
   PowerShell's start and first module load can stall for minutes while
   Defender and Windows Update do start-up work; cmd.exe, scp and
   schtasks.exe do not.
   - scp copies `cirun-provision.ps1` (the script, UTF-8 with BOM) and
     `cirun-provision.xml` (the task definition, UTF-16LE) into the user's
     home directory,
   - one cmd.exe command moves the script to `C:\cirun\provision.ps1`,
     creates the scheduled task `cirun-provision` with
     `schtasks /create /xml` and starts it with `schtasks /run`. The task
     runs the script as SYSTEM with no time limit, every output stream in
     `C:\cirun\provision.log`.
     A scheduled task is used because Windows OpenSSH kills every process of
     a session when the session closes.
   - The upload and the start command each have 60 seconds. If either fails
     or times out, both are tried again on the same VM (3 tries, 10 seconds
     apart) before the VM is given up. The agent logs how long each step took.
4. Once the task has started, the job is handed off. The script may reboot
   the VM (interactive runner mode); the agent does not contact the VM again,
   and a reboot or SSH drop is not a failure. The VM is deleted only when
   cirun asks for it at the end of the job, as for Linux.
5. If any step before that fails, it attaches the task state, the files in
   `C:\cirun` and the home directory, and the tail of
   `C:\cirun\provision.log` (collected with cmd.exe, not PowerShell) to the
   error reported to cirun, then deletes the VM.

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
