//! Keeps meda's API answering for the agent.
//!
//! Whether meda is "running" is decided by asking its API, never by matching
//! process names: a stray process whose command line contains "meda serve"
//! (an old instance shutting down, a shell, an editor) must not stop the
//! agent from starting the server it needs.

use log::{info, warn};
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How `ensure` found meda's API.
#[derive(Debug, PartialEq, Eq)]
pub enum Ensure {
    /// The API already answered; nothing was started.
    AlreadyServing,
    /// The agent started `meda serve` and the API now answers.
    Started,
}

pub struct MedaServe {
    binary: PathBuf,
    base_url: String,
    port: u16,
    log_dir: PathBuf,
    child: Option<Child>,
    http: reqwest::Client,
}

impl MedaServe {
    /// `base_url` is the API root the agent uses (e.g.
    /// `http://127.0.0.1:7777/api/v1`); `port` is what `meda serve` binds.
    pub fn new(binary: PathBuf, base_url: &str, port: u16, log_dir: PathBuf) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("reqwest client");
        Self {
            binary,
            base_url: base_url.trim_end_matches('/').to_string(),
            port,
            log_dir,
            child: None,
            http,
        }
    }

    /// True when meda's API answers `GET /vms` with success.
    pub async fn api_up(&self) -> bool {
        matches!(
            self.http.get(format!("{}/vms", self.base_url)).send().await,
            Ok(r) if r.status().is_success()
        )
    }

    /// Make meda's API answer: use one that already does, otherwise start
    /// `meda serve` and wait up to `wait` for it. A server this agent started
    /// that never answers is killed, so the next call starts a fresh one.
    pub async fn ensure(&mut self, wait: Duration) -> Result<Ensure, String> {
        if self.api_up().await {
            return Ok(Ensure::AlreadyServing);
        }
        if let Some(child) = self.child.as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                warn!("meda serve (pid {}) exited: {status}", child.id());
                self.child = None;
            }
        }
        if self.child.is_none() {
            self.child = Some(self.spawn()?);
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if self.api_up().await {
                return Ok(Ensure::Started);
            }
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    self.child = None;
                    return Err(format!(
                        "meda serve exited before its API answered ({status}); see {:?}",
                        self.log_dir
                    ));
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Err(format!(
            "meda API at {} did not answer within {}s; see {:?}",
            self.base_url,
            wait.as_secs(),
            self.log_dir
        ))
    }

    /// Probe every `interval` and restart meda whenever its API stops
    /// answering. Runs for the life of the agent.
    pub async fn supervise(mut self, interval: Duration, wait: Duration) {
        loop {
            tokio::time::sleep(interval).await;
            if self.api_up().await {
                continue;
            }
            warn!(
                "meda API at {} is not answering; restarting meda serve",
                self.base_url
            );
            match self.ensure(wait).await {
                Ok(how) => info!("meda API answering again ({how:?})"),
                Err(e) => warn!("meda restart failed: {e}"),
            }
        }
    }

    fn spawn(&self) -> Result<Child, String> {
        std::fs::create_dir_all(&self.log_dir)
            .map_err(|e| format!("create {:?}: {e}", self.log_dir))?;
        let open = |name: &str| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.log_dir.join(name))
                .map_err(|e| format!("open {name}: {e}"))
        };
        let child = Command::new(&self.binary)
            .arg("serve")
            .arg("--port")
            .arg(self.port.to_string())
            .stdin(Stdio::null())
            .stdout(open("meda-stdout.log")?)
            .stderr(open("meda-stderr.log")?)
            .spawn()
            .map_err(|e| format!("start {:?} serve: {e}", self.binary))?;
        info!(
            "started {:?} serve --port {} (pid {}), logs in {:?}",
            self.binary,
            self.port,
            child.id(),
            self.log_dir
        );
        Ok(child)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fake `meda` that, given `serve --port N`, serves `GET /api/v1/vms`
    /// on N (python3's http.server over a directory holding that file).
    fn serving_meda(dir: &std::path::Path) -> PathBuf {
        std::fs::create_dir_all(dir.join("root/api/v1")).unwrap();
        std::fs::write(dir.join("root/api/v1/vms"), "{\"vms\":[]}").unwrap();
        script(
            dir,
            "meda",
            &format!(
                "#!/bin/sh\ncd '{}' && exec python3 -m http.server \"$3\" --bind 127.0.0.1\n",
                dir.join("root").display()
            ),
        )
    }

    fn script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn serve_for(binary: PathBuf, port: u16, dir: &std::path::Path) -> MedaServe {
        MedaServe::new(
            binary,
            &format!("http://127.0.0.1:{port}/api/v1"),
            port,
            dir.join("logs"),
        )
    }

    #[tokio::test]
    async fn uses_an_answering_api_without_starting_meda() {
        let dir = tempfile::tempdir().unwrap();
        let api = crate::test_support::FakeApi::start("10.0.0.2", r#"{"images":[]}"#).await;
        let marker = dir.path().join("started");
        let bin = script(
            dir.path(),
            "meda",
            &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        );
        let mut serve = MedaServe::new(bin, &api.base_url, 1, dir.path().join("logs"));

        assert_eq!(
            serve.ensure(Duration::from_secs(5)).await,
            Ok(Ensure::AlreadyServing)
        );
        assert!(
            !marker.exists(),
            "meda must not be started when its API answers"
        );
    }

    /// The Box bug: a process whose command line contains "meda serve" was
    /// taken as a running server while nothing listened on the port.
    #[tokio::test]
    async fn starts_meda_when_the_api_is_down_even_if_a_meda_serve_process_exists() {
        let dir = tempfile::tempdir().unwrap();
        let decoy_dir = dir.path().join("decoy");
        std::fs::create_dir_all(&decoy_dir).unwrap();
        let decoy_bin = script(&decoy_dir, "meda", "#!/bin/sh\nexec sleep 30\n");
        let mut decoy = Command::new(&decoy_bin).arg("serve").spawn().unwrap();

        let port = free_port();
        let mut serve = serve_for(serving_meda(dir.path()), port, dir.path());
        let got = serve.ensure(Duration::from_secs(20)).await;
        let _ = decoy.kill();
        let _ = decoy.wait();

        assert_eq!(got, Ok(Ensure::Started));
        assert!(serve.api_up().await);
    }

    #[tokio::test]
    async fn restarts_meda_after_it_dies() {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let mut serve = serve_for(serving_meda(dir.path()), port, dir.path());
        assert_eq!(
            serve.ensure(Duration::from_secs(20)).await,
            Ok(Ensure::Started)
        );
        let first = serve.child.as_ref().unwrap().id();

        let child = serve.child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!serve.api_up().await);

        assert_eq!(
            serve.ensure(Duration::from_secs(20)).await,
            Ok(Ensure::Started)
        );
        assert_ne!(serve.child.as_ref().unwrap().id(), first);
    }

    #[tokio::test]
    async fn reports_a_meda_that_never_answers() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "meda", "#!/bin/sh\necho boom >&2\nexit 3\n");
        let mut serve = serve_for(bin, free_port(), dir.path());

        let err = serve.ensure(Duration::from_secs(5)).await.unwrap_err();
        assert!(err.contains("exited before its API answered"), "{err}");
        let stderr = std::fs::read_to_string(dir.path().join("logs/meda-stderr.log")).unwrap();
        assert!(stderr.contains("boom"), "{stderr}");
    }
}
