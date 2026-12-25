//! Host process-group management (`kill`, `pgrep`, `ps`) for sandboxed tool teardown.
//!
//! A group whose remaining members are all zombies (`Z`) counts as `Gone`; probe failures return `Unknown`, never `Gone`.

use super::HostTools;
use rustix::{
    io::Errno,
    process::{Pid, Signal, kill_process_group},
};
use std::{
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::sleep};

#[derive(Clone, Debug)]
pub(super) struct Tools {
    pub kill: PathBuf,
    pub pgrep: PathBuf,
    pub ps: PathBuf,
    /// Uses direct `kill_process_group` syscalls instead of spawning `kill` unless custom `host_tools` are injected.
    pub use_direct_kill: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum KillOutcome {
    Signaled,
    Gone,
}

pub(super) fn find_tool(candidates: &[&str]) -> Option<PathBuf> {
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Group {
    Alive,
    Gone,
    Unknown,
}

pub(super) fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

pub(super) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

impl Tools {
    pub(super) fn from_host_tools(tools: HostTools) -> Self {
        Self {
            kill: tools.kill,
            pgrep: tools.pgrep,
            ps: tools.ps,
            use_direct_kill: false,
        }
    }

    pub(super) async fn kill_group(&self, pgid: u32) -> KillOutcome {
        if self.use_direct_kill {
            // Never signal pgid 0 (caller's group), 1 (all processes), or values that overflow i32.
            let Some(pid) = i32::try_from(pgid)
                .ok()
                .filter(|&raw| raw > 1)
                .and_then(Pid::from_raw)
            else {
                return KillOutcome::Signaled;
            };
            return match kill_process_group(pid, Signal::KILL) {
                Err(Errno::SRCH) => KillOutcome::Gone,
                Ok(()) | Err(_) => KillOutcome::Signaled,
            };
        }
        let _ = Command::new(&self.kill)
            .args(["-s", "KILL", "--", &format!("-{pgid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        KillOutcome::Signaled
    }

    /// Probes `pgid` via `pgrep -g` and `ps`: returns `Gone` on exit 1 or when all listed PIDs are zombies (`Z`)
    /// (Linux `pgrep` includes un-reaped zombies), `Alive` if any non-zombie remains, and `Unknown` on probe error.
    pub(super) async fn probe(&self, pgid: u32) -> Group {
        let listed = Command::new(&self.pgrep)
            .args(["-g", &pgid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await;
        let Ok(listed) = listed else {
            return Group::Unknown;
        };
        match listed.status.code() {
            Some(1) => Group::Gone,
            Some(0) => self.living(&String::from_utf8_lossy(&listed.stdout)).await,
            _ => Group::Unknown,
        }
    }

    /// Checks whether every PID listed by `pgrep` is a zombie; unparseable output keeps `Alive`.
    async fn living(&self, listed: &str) -> Group {
        let pids: Vec<&str> = listed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()))
            .collect();
        if pids.is_empty() {
            return Group::Alive;
        }
        let states = Command::new(&self.ps)
            .args(["-o", "stat=", "-p", &pids.join(",")])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await;
        let Ok(output) = states else {
            return Group::Unknown;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let states: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        match (output.status.code(), states.is_empty()) {
            // Exit 1 with empty stdout means all listed PIDs exited before `ps` inspected them.
            (Some(1), true) => Group::Gone,
            (Some(0 | 1), false) if states.iter().any(|state| !state.starts_with('Z')) => {
                Group::Alive
            }
            (Some(0 | 1), false) => Group::Gone,
            _ => Group::Unknown,
        }
    }

    /// Sends `SIGKILL` to `pgid` and repeats on `Group::Alive` until the group is `Gone` or `wait` elapses.
    /// Callers must keep the group leader unreaped while this runs so the kernel cannot recycle `pgid`.
    pub(super) async fn kill_until_gone(&self, pgid: u32, wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        if self.kill_group(pgid).await == KillOutcome::Gone {
            return true;
        }
        let mut pause = Duration::from_millis(5);
        loop {
            match self.probe(pgid).await {
                Group::Gone => return true,
                Group::Alive => {
                    if tokio::time::Instant::now() >= deadline {
                        return false;
                    }
                    if self.kill_group(pgid).await == KillOutcome::Gone {
                        return true;
                    }
                }
                Group::Unknown => {
                    if tokio::time::Instant::now() >= deadline {
                        return false;
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            sleep(pause.min(remaining)).await;
            pause = (pause * 2).min(Duration::from_millis(20));
        }
    }

    pub(super) async fn leader_command(&self, pgid: u32) -> Option<String> {
        let output = Command::new(&self.ps)
            .args(["-o", "command=", "-p", &pgid.to_string()])
            .stderr(Stdio::null())
            .output()
            .await
            .ok()?;
        (output.status.success() || output.stdout.is_empty())
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }
}
