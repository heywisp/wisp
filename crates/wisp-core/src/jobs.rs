#[cfg(unix)]
pub mod exec;
pub mod keys;
pub mod read;
pub mod restored;
pub mod screen;
pub mod search;
#[cfg(unix)]
mod service;
pub mod state;
mod table;
pub mod wait;
pub mod write;

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use wisp_plugin_api::host::{self, JobEnd};
use wisp_protocol::{LostReason, ProcessEnd, StoppedBy};

use crate::call::exit_status;

#[cfg(unix)]
pub use service::{JobRef, Jobs, SEARCH_STOPPED, Scope};
#[cfg(unix)]
pub(crate) use service::{PrivateEnd, capture_private};
pub use state::{Cursor, Ended};
pub use table::{
    CallEnd, Carrier, Handle, Heard, Job, Kept, Processes, Restored, RestoredEnd, SHUTDOWN_LIMIT,
    SinkSlot, StopRefusal,
};

pub const REGEX_LIMIT: usize = 1024 * 1024;

pub const STRIPPED_ENV: [&str; 8] = [
    "BROWSER",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "VSCODE_GIT_ASKPASS_EXTRA_ARGS",
    "VSCODE_GIT_ASKPASS_MAIN",
    "VSCODE_GIT_ASKPASS_NODE",
    "VSCODE_GIT_IPC_HANDLE",
    "VSCODE_IPC_HOOK_CLI",
];

pub const PROMPT_DEFAULTS: [(&str, &str); 3] = [
    ("GCM_INTERACTIVE", "never"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("SSH_ASKPASS_REQUIRE", "never"),
];

pub(crate) fn apply_job_env(command: &mut tokio::process::Command) {
    remove_env(command, STRIPPED_ENV);
    command.envs(PROMPT_DEFAULTS);
}

pub(crate) fn mark_job(command: &mut tokio::process::Command) {
    command.env(wisp_protocol::WISP_JOB, "1");
}

static INHERITED: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();

pub fn set_inherited(vars: Vec<(String, String)>) {
    let _ = INHERITED.set(vars);
}

pub(crate) fn hidden_env() -> Vec<std::ffi::OsString> {
    let held = crate::session::held();
    INHERITED
        .get()
        .into_iter()
        .flatten()
        .filter(|(_, value)| held.mask_bytes(value.as_bytes()).is_some())
        .map(|(name, _)| std::ffi::OsString::from(name))
        .collect()
}

pub(crate) fn remove_env(
    command: &mut tokio::process::Command,
    names: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
) {
    for name in names {
        command.env_remove(name);
    }
}

pub(crate) fn private_command(
    program: impl AsRef<std::ffi::OsStr>,
    args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
    cwd: Option<&std::path::Path>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    apply_job_env(&mut command);
    mark_job(&mut command);
    command.args(args).kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    command.process_group(0);
    command
}

#[derive(Clone)]
pub(crate) struct GroupKill(Arc<AtomicI32>);

impl GroupKill {
    pub(crate) fn kill(&self) {
        let raw = self.0.swap(0, Ordering::AcqRel);
        #[cfg(unix)]
        if let Some(pid) = rustix::process::Pid::from_raw(raw) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        #[cfg(not(unix))]
        let _ = raw;
    }

    #[cfg(all(test, unix))]
    pub(crate) fn pgid(&self) -> Option<i32> {
        let raw = self.0.load(Ordering::Acquire);
        (raw > 1).then_some(raw)
    }
}

pub(crate) struct ProcessGroup {
    pub(crate) child: tokio::process::Child,
    kill: GroupKill,
}

impl ProcessGroup {
    pub(crate) fn new(child: tokio::process::Child) -> Self {
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 1)
            .unwrap_or(0);
        Self {
            child,
            kill: GroupKill(Arc::new(AtomicI32::new(pgid))),
        }
    }

    pub(crate) fn killer(&self) -> GroupKill {
        self.kill.clone()
    }

    pub(crate) fn kill(&mut self) {
        self.kill.kill();
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
        let _ = self.child.try_wait();
    }
}

pub fn job_end(end: &ProcessEnd) -> JobEnd {
    match end {
        ProcessEnd::Exited { exit } => JobEnd::Exited(exit_status(*exit)),
        ProcessEnd::Stopped { by } => JobEnd::Stopped(match by {
            StoppedBy::Model => host::StoppedBy::Model,
            StoppedBy::User => host::StoppedBy::User,
            StoppedBy::SessionEnded => host::StoppedBy::SessionEnded,
            StoppedBy::TimeLimit { after_ms } => host::StoppedBy::TimeLimit(*after_ms),
        }),
        ProcessEnd::Lost { reason } => JobEnd::Lost(match reason {
            LostReason::StoppedAtResume => host::LostReason::StoppedAtResume,
            LostReason::Gone => host::LostReason::Gone,
        }),
        ProcessEnd::Failed { message } => JobEnd::Failed(message.clone()),
    }
}

#[cfg(unix)]
pub fn doctor_rows() -> Vec<wisp_protocol::DoctorRow> {
    use crate::workspace::home_shown;
    let spawner = exec::HostSpawner::detect();
    let setsid = match (spawner.setsid(), exec::Spawner::isolation(&spawner)) {
        (Some(path), exec::Isolation::Session) => {
            format!(
                "{} (each command runs in its own session)",
                home_shown(path)
            )
        }
        _ => "not found: commands run in their own process group, and can still open the terminal"
            .to_owned(),
    };
    let ctty = if spawner.tty_launcher().is_some() {
        "yes: tty commands run in a terminal".to_owned()
    } else {
        "no: tty commands are refused; install util-linux setsid".to_owned()
    };
    let output = std::env::temp_dir().join("wisp-<session id>");
    vec![
        wisp_protocol::DoctorRow::text("setsid", setsid),
        wisp_protocol::DoctorRow::text("setsid --ctty", ctty),
        wisp_protocol::DoctorRow::text("tool output", home_shown(&output)),
    ]
}

#[cfg(test)]
mod tests;
