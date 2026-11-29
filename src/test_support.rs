//! Test-only fakes for the meda HTTP API and the `ssh`/`scp` binaries, so a
//! whole executor provision can run in-process and every command it would
//! send to a VM can be asserted exactly.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// One recorded `ssh` or `scp` invocation: program name plus its argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub program: String,
    pub args: Vec<String>,
}

/// Serialises tests that swap `PATH` for the fake `ssh`/`scp`.
static SSH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Fake `ssh` and `scp` on `PATH`. Every call is logged; `ssh` prints a PID
/// line (what the detached exec waits for) and exits 0; `scp` keeps a copy of
/// each uploaded file so tests can read exactly what reached the VM.
pub struct FakeSsh {
    dir: tempfile::TempDir,
    old_path: String,
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

const FAKE_SSH: &str = r#"#!/bin/bash
{ echo "@@CALL ssh"; for a in "$@"; do printf '%s\n' "$a" | sed 's/^/@@ARG /'; done; } >> "$FAKE_SSH_DIR/calls"
# After `offline_after` ssh calls the VM is unreachable (rebooting).
if [ -e "$FAKE_SSH_DIR/offline_after" ] && \
   [ "$(grep -c '^@@CALL ssh' "$FAKE_SSH_DIR/calls")" -gt "$(cat "$FAKE_SSH_DIR/offline_after")" ]; then
  echo "Connection reset" >&2; exit 255
fi
# Windows commands get their input on stdin: keep it, one file per ssh call.
case "${@: -1}" in
  powershell*) cat > "$FAKE_SSH_DIR/stdin-$(grep -c '^@@CALL ssh' "$FAKE_SSH_DIR/calls")" ;;
esac
echo 4242
echo CIRUN-TASK-STARTED
"#;

const FAKE_SCP: &str = r#"#!/bin/bash
{ echo "@@CALL scp"; for a in "$@"; do printf '%s\n' "$a" | sed 's/^/@@ARG /'; done; } >> "$FAKE_SSH_DIR/calls"
n=$(ls "$FAKE_SSH_DIR" | grep -c '^upload-')
cp "${@: -2:1}" "$FAKE_SSH_DIR/upload-$n"
"#;

impl FakeSsh {
    pub async fn install() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let guard = SSH_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in [("ssh", FAKE_SSH), ("scp", FAKE_SCP)] {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{}:{old_path}", dir.path().display()));
        std::env::set_var("FAKE_SSH_DIR", dir.path());
        Self {
            dir,
            old_path,
            _guard: guard,
        }
    }

    /// Every `ssh` call after the first `n` fails like an unreachable host.
    pub fn offline_after(&self, n: usize) {
        std::fs::write(self.dir.path().join("offline_after"), n.to_string()).unwrap();
    }

    /// Every `ssh`/`scp` call in order.
    pub fn calls(&self) -> Vec<Call> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default();
        let mut calls: Vec<Call> = Vec::new();
        for line in raw.lines() {
            if let Some(p) = line.strip_prefix("@@CALL ") {
                calls.push(Call {
                    program: p.to_string(),
                    args: Vec::new(),
                });
            } else if let Some(a) = line.strip_prefix("@@ARG ") {
                calls.last_mut().unwrap().args.push(a.to_string());
            }
        }
        calls
    }

    /// Bytes of the n-th file uploaded with `scp`.
    pub fn upload(&self, n: usize) -> Vec<u8> {
        std::fs::read(self.dir.path().join(format!("upload-{n}"))).unwrap()
    }
}

impl Drop for FakeSsh {
    fn drop(&mut self) {
        std::env::set_var("PATH", &self.old_path);
        std::env::remove_var("FAKE_SSH_DIR");
    }
}

/// One HTTP request the fake meda received.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub line: String,
    pub body: String,
}

/// Fake meda API plus the cirun `/agent` poll. A VM is unknown (404) until
/// `POST /images/run` names it, then reports `running` with `vm_ip`.
/// `GET /images` answers `images_json`; `/agent` answers with no work.
pub struct FakeApi {
    pub base_url: String,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
    /// Once set, a started VM answers this many `GET /vms/<name>` and then
    /// 404s, as if it was deleted behind the agent's back.
    vanish_after: Arc<Mutex<Option<usize>>>,
    /// `POST /images/run`: how long each takes, and (now, max) in flight.
    run_delay: Arc<Mutex<std::time::Duration>>,
    runs: Arc<Mutex<(usize, usize)>>,
}

impl FakeApi {
    pub async fn start(vm_ip: &'static str, images_json: &'static str) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/api/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::<HttpRequest>::new()));
        let log = requests.clone();
        let started: Arc<Mutex<Vec<String>>> = Arc::default();
        let vanish_after: Arc<Mutex<Option<usize>>> = Arc::default();
        let vanish_all = vanish_after.clone();
        let run_delay: Arc<Mutex<std::time::Duration>> = Arc::default();
        let runs: Arc<Mutex<(usize, usize)>> = Arc::default();
        let (delay_all, runs_all) = (run_delay.clone(), runs.clone());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (log, started, vanish) = (log.clone(), started.clone(), vanish_all.clone());
                let (delay, runs) = (delay_all.clone(), runs_all.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = vec![0u8; 65536];
                    // Read headers, then the declared body length.
                    loop {
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(idx) = text.find("\r\n\r\n") {
                            let len = text[..idx]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() >= idx + 4 + len {
                                break;
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let line = text.lines().next().unwrap_or_default().to_string();
                    let body = text
                        .split_once("\r\n\r\n")
                        .map(|(_, b)| b.to_string())
                        .unwrap_or_default();
                    log.lock().unwrap().push(HttpRequest {
                        line: line.clone(),
                        body: body.clone(),
                    });
                    let path = line.split_whitespace().nth(1).unwrap_or_default();
                    let (status, resp) = if line.starts_with("POST ")
                        && path.ends_with("/images/run")
                    {
                        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                        {
                            let mut r = runs.lock().unwrap();
                            r.0 += 1;
                            r.1 = r.1.max(r.0);
                        }
                        let d = *delay.lock().unwrap();
                        tokio::time::sleep(d).await;
                        runs.lock().unwrap().0 -= 1;
                        started
                            .lock()
                            .unwrap()
                            .push(v["name"].as_str().unwrap_or_default().to_string());
                        (200, r#"{"success":true,"message":"ok"}"#.to_string())
                    } else if path.ends_with("/agent") {
                        (
                            200,
                            r#"{"runners_to_provision":[],"runners_to_delete":[]}"#.to_string(),
                        )
                    } else if line.starts_with("GET ") && path.ends_with("/images") {
                        (200, images_json.to_string())
                    } else if line.starts_with("GET ") && path.contains("/vms/") {
                        let name = path.rsplit('/').next().unwrap_or_default().to_string();
                        let alive = started.lock().unwrap().contains(&name)
                            && match vanish.lock().unwrap().as_mut() {
                                Some(0) => false,
                                Some(n) => {
                                    *n -= 1;
                                    true
                                }
                                None => true,
                            };
                        if alive {
                            (
                                200,
                                format!(r#"{{"name":"{name}","state":"running","ip":"{vm_ip}"}}"#),
                            )
                        } else {
                            (
                                404,
                                r#"{"error":"not found","code":"VM_NOT_FOUND"}"#.to_string(),
                            )
                        }
                    } else if line.starts_with("GET ") && path.ends_with("/vms") {
                        (200, r#"{"vms":[]}"#.to_string())
                    } else {
                        (200, r#"{"success":true}"#.to_string())
                    };
                    let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            base_url,
            requests,
            vanish_after,
            run_delay,
            runs,
        }
    }

    /// Make each `POST /images/run` take `d`.
    pub fn run_delay(&self, d: std::time::Duration) {
        *self.run_delay.lock().unwrap() = d;
    }

    /// Most `POST /images/run` requests in flight at once so far; resets.
    pub fn take_max_concurrent_runs(&self) -> usize {
        std::mem::take(&mut self.runs.lock().unwrap().1)
    }

    /// See [`FakeApi::vanish_after`].
    pub fn vanish_after(&self, gets: usize) {
        *self.vanish_after.lock().unwrap() = Some(gets);
    }

    pub fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

/// Path of meda's SSH key as the agent computes it.
pub fn meda_key_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    PathBuf::from(format!("{home}/.meda/ssh/id_ed25519"))
}

/// Decode the PowerShell inside `powershell ... -EncodedCommand <b64>`
/// (base64 of UTF-16LE), so tests can read what a Windows VM was asked to run.
pub fn decode_encoded_command(cmd: &str) -> String {
    let b64 = cmd
        .rsplit(' ')
        .next()
        .expect("encoded command has a payload");
    let bytes = base64_decode(b64);
    let units: Vec<u16> = bytes
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).unwrap()
}

/// The file a Windows VM ends up with at `C:\\cirun\\provision.ps1`: the
/// base64 the agent streamed on stdin of the n-th (1-based) ssh call.
pub fn uploaded_script(ssh: &FakeSsh, n: usize) -> Vec<u8> {
    let raw = std::fs::read_to_string(ssh.dir.path().join(format!("stdin-{n}"))).unwrap();
    let clean: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    base64_decode(&clean)
}

fn base64_decode(b64: &str) -> Vec<u8> {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits: u32 = 0;
    let mut nbits = 0;
    let mut bytes = Vec::new();
    for c in b64.bytes().filter(|c| *c != b'=') {
        let v = alphabet.iter().position(|a| *a == c).expect("base64 char") as u32;
        bits = (bits << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            bytes.push((bits >> nbits) as u8);
            bits &= (1 << nbits) - 1;
        }
    }
    bytes
}
