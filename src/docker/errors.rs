use std::fmt;
use std::io;
use std::time::Duration;

#[derive(Debug)]
pub enum DockerError {
    Io(io::Error),
    CommandFailed {
        code: Option<i32>,
        stderr: String,
    },
    /// `docker <command>` did not finish within `after` and was killed.
    TimedOut {
        command: String,
        after: Duration,
    },
}

impl fmt::Display for DockerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DockerError::Io(e) => write!(f, "docker io error: {e}"),
            DockerError::CommandFailed { code, stderr } => {
                write!(f, "docker command failed (code={code:?}): {stderr}")
            }
            DockerError::TimedOut { command, after } => write!(
                f,
                "docker {command} timed out after {}s and was killed",
                after.as_secs_f64()
            ),
        }
    }
}

impl std::error::Error for DockerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DockerError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for DockerError {
    fn from(e: io::Error) -> Self {
        DockerError::Io(e)
    }
}
