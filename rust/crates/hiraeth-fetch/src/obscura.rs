//! Thin client for the external Obscura stealth browser.
//!
//! Obscura is used only for the two manifest-declared scrape providers and for
//! allowlisted detail pages. It is an external process configured by
//! `OBSCURA_BIN`; the binary is never vendored or downloaded at runtime.
//!
//! **CDP seam.** This module deliberately implements the CLI transport only:
//!
//! ```text
//! $OBSCURA_BIN fetch <url> --dump html --stealth --timeout <seconds>
//! ```
//!
//! A future throughput/RSS phase may switch to `obscura serve --port <port>`
//! and speak CDP over its WebSocket endpoint. That transport should implement
//! the same `fetch_html` contract, reuse [`UrlPolicy`] for the initial URL, and
//! map failures onto [`ObscuraError`]. Do not add CDP code here until the CLI
//! canary shows it is needed; the CLI is the smallest auditable surface.
//!
//! Obscura applies its own private-network blocklist to the navigation and any
//! redirects; this client never passes `--allow-private-network`.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::policy::{PolicyError, UrlPolicy};

/// Default upper bound on the HTML this client will retain.
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 10 * 1024 * 1024;
/// Default navigation timeout passed to the CLI and enforced by the parent.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// How much stderr to retain for diagnostics; never included verbatim in a
/// client-facing message.
const MAX_STDERR_BYTES: u64 = 4096;

/// Why an Obscura invocation failed.
#[derive(Debug)]
pub enum ObscuraError {
    /// No `OBSCURA_BIN` was configured.
    NotConfigured,
    /// The configured binary does not exist.
    BinaryMissing(PathBuf),
    /// The process could not be started.
    Spawn { path: PathBuf, message: String },
    /// The navigation or process exceeded the timeout.
    Timeout { seconds: u64 },
    /// The process exited non-zero.
    Failed { status: Option<i32>, stderr: String },
    /// The process returned no HTML.
    Empty,
    /// HTML exceeded the configured cap.
    TooLarge { limit: u64 },
    /// The initial URL failed URL policy.
    Policy(PolicyError),
    /// Reading the process pipes failed.
    Io(String),
}

impl ObscuraError {
    /// Stable machine code for structured logs.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::NotConfigured => "obscura_not_configured",
            Self::BinaryMissing(_) => "obscura_binary_missing",
            Self::Spawn { .. } => "obscura_spawn_failed",
            Self::Timeout { .. } => "obscura_timeout",
            Self::Failed { .. } => "obscura_failed",
            Self::Empty => "obscura_empty",
            Self::TooLarge { .. } => "obscura_too_large",
            Self::Policy(_) => "obscura_policy_rejected",
            Self::Io(_) => "obscura_io_error",
        }
    }
}

impl fmt::Display for ObscuraError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured => formatter.write_str("OBSCURA_BIN is not configured"),
            Self::BinaryMissing(path) => {
                write!(formatter, "Obscura binary not found at {}", path.display())
            }
            Self::Spawn { path, message } => {
                write!(
                    formatter,
                    "could not start Obscura {}: {message}",
                    path.display()
                )
            }
            Self::Timeout { seconds } => {
                write!(formatter, "Obscura navigation timed out after {seconds}s")
            }
            Self::Failed { status, stderr } => {
                let status = status
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".to_string());
                if stderr.trim().is_empty() {
                    write!(formatter, "Obscura exited with status {status}")
                } else {
                    write!(
                        formatter,
                        "Obscura exited with status {status}: {}",
                        stderr.lines().next().unwrap_or("").trim()
                    )
                }
            }
            Self::Empty => formatter.write_str("Obscura returned an empty document"),
            Self::TooLarge { limit } => {
                write!(formatter, "Obscura output exceeds the {limit}-byte cap")
            }
            Self::Policy(error) => write!(formatter, "Obscura target rejected: {error}"),
            Self::Io(message) => write!(formatter, "Obscura pipe read failed: {message}"),
        }
    }
}

impl std::error::Error for ObscuraError {}

impl From<PolicyError> for ObscuraError {
    fn from(error: PolicyError) -> Self {
        Self::Policy(error)
    }
}

/// External-process client for `OBSCURA_BIN`.
#[derive(Debug, Clone)]
pub struct ObscuraClient {
    bin: PathBuf,
    max_output_bytes: u64,
    timeout: Duration,
}

impl ObscuraClient {
    /// Build a client for a specific binary path.
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Read `OBSCURA_BIN` from the environment.
    ///
    /// Returns `Ok(None)` when the variable is unset or empty. The path is not
    /// checked for existence here so `/ready` can report a missing binary while
    /// API providers keep working.
    pub fn from_env() -> Result<Option<Self>, ObscuraError> {
        match std::env::var_os("OBSCURA_BIN") {
            Some(value) if !value.is_empty() => Ok(Some(Self::new(PathBuf::from(value)))),
            _ => Ok(None),
        }
    }

    /// Override the retained-output cap.
    pub fn with_max_output_bytes(mut self, max_output_bytes: u64) -> Self {
        self.max_output_bytes = max_output_bytes.max(1);
        self
    }

    /// Override the parent-process timeout and CLI navigation timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    /// Configured binary path.
    pub fn bin(&self) -> &Path {
        &self.bin
    }

    /// Whether the configured binary exists as a regular file.
    pub fn is_available(&self) -> bool {
        self.bin.is_file()
    }

    /// Fetch a URL as HTML.
    ///
    /// `url` is validated against `policy` before the process is spawned.
    /// `max_bytes` is clamped to this client's retained-output cap.
    pub fn fetch_html(
        &self,
        policy: &UrlPolicy,
        url: &str,
        timeout: Duration,
        max_bytes: u64,
    ) -> Result<String, ObscuraError> {
        policy.validate(url)?;

        if !self.bin.is_file() {
            return Err(ObscuraError::BinaryMissing(self.bin.clone()));
        }

        let timeout = timeout.min(self.timeout).max(Duration::from_millis(1));
        let cap = max_bytes.min(self.max_output_bytes).max(1);
        let seconds = timeout.as_secs().max(1);

        let mut child = Command::new(&self.bin)
            .arg("fetch")
            .arg(url)
            .args(["--dump", "html", "--stealth", "--timeout"])
            .arg(seconds.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| ObscuraError::Spawn {
                path: self.bin.clone(),
                message: error.to_string(),
            })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_handle = thread::spawn(move || drain_limited(stdout, cap + 1));
        let stderr_handle = thread::spawn(move || drain_limited(stderr, MAX_STDERR_BYTES));

        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        timed_out = true;
                        break None;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ObscuraError::Io(error.to_string()));
                }
            }
        };

        let (stdout, stdout_total) = stdout_handle
            .join()
            .map_err(|_| ObscuraError::Io("stdout reader panicked".to_string()))?
            .map_err(|error| ObscuraError::Io(error.to_string()))?;
        let (stderr, _) = stderr_handle
            .join()
            .map_err(|_| ObscuraError::Io("stderr reader panicked".to_string()))?
            .map_err(|error| ObscuraError::Io(error.to_string()))?;

        if timed_out {
            return Err(ObscuraError::Timeout { seconds });
        }

        if let Some(status) = status
            && !status.success()
        {
            return Err(ObscuraError::Failed {
                status: status.code(),
                stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
            });
        }

        if stdout_total > cap {
            return Err(ObscuraError::TooLarge { limit: cap });
        }

        let text = String::from_utf8_lossy(&stdout).into_owned();
        if text.trim().is_empty() {
            return Err(ObscuraError::Empty);
        }
        Ok(text)
    }
}

fn drain_limited<R: Read>(reader: Option<R>, keep: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let Some(mut reader) = reader else {
        return Ok((Vec::new(), 0));
    };
    let keep = keep.min(usize::MAX as u64) as usize;
    let mut retained = Vec::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 8192];

    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if retained.len() < keep {
            let remaining = keep - retained.len();
            retained.extend_from_slice(&buffer[..read.min(remaining)]);
        }
    }

    Ok((retained, total))
}
