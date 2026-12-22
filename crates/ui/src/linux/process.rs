//! Helpers for the processes the desktop manager starts: parent-death signals, process groups,
//! first-frame files and memory counters. `process.rs` is the Windows counterpart.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Mutex;

use rustix::process::{Pid, Signal, kill_process_group, set_parent_process_death_signal};

/// File name of the wallpaper worker.
pub(crate) const WORKER_EXE_NAME: &str = "frame-tools";

/// Whether the session is Wayland, as the wallpaper worker decides it.
pub(crate) fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty())
}

/// Whether one wallpaper can stretch over all monitors: a Wayland surface belongs to one.
pub(crate) fn can_span_monitors() -> bool {
    !is_wayland()
}

/// Spawn setting shared by every helper process.
pub(crate) trait BackgroundCommand {
    /// Puts the command in its own process group and ties its life to this process.
    fn in_background(&mut self) -> &mut Self;
}

impl BackgroundCommand for Command {
    fn in_background(&mut self) -> &mut Self {
        self.process_group(0);
        // SAFETY: The closure only makes one `prctl` call, which is async-signal-safe.
        unsafe {
            self.pre_exec(|| Ok(set_parent_process_death_signal(Some(Signal::KILL))?));
        }
        self
    }
}

/// Memory of a running child, in bytes, with shared pages split between their users.
pub(crate) fn process_memory_bytes(child: &Child) -> Option<usize> {
    let rollup = fs::read_to_string(format!("/proc/{}/smaps_rollup", child.id())).ok()?;
    parse_pss(&rollup)
}

fn parse_pss(rollup: &str) -> Option<usize> {
    let kib: usize = rollup
        .lines()
        .find_map(|line| line.strip_prefix("Pss:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    Some(kib * 1024)
}

/// Private per-user directory for sockets, locks and ready files.
pub(crate) fn runtime_dir() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(frame_scene::local_data_dir)
        .join("frame-rust");
    let _ = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir);
    dir
}

/// File a new worker creates once its first frame is on screen, so the previous worker can go
/// without a gap. Removed on drop.
pub(crate) struct ReadyEvent {
    path: String,
}

impl ReadyEvent {
    /// Reserves the file name; `id` only has to be unique among live events of this session.
    pub(crate) fn create(id: &str) -> Option<Self> {
        let path = runtime_dir().join(id).into_os_string().into_string().ok()?;
        let _ = fs::remove_file(&path);
        Some(Self { path })
    }

    /// Name to pass to the worker with `--ready-event`.
    pub(crate) fn name(&self) -> &str {
        &self.path
    }

    /// Returns `true` once the worker has signaled the event.
    pub(crate) fn is_signaled(&self) -> bool {
        fs::exists(&self.path).unwrap_or(false)
    }
}

impl Drop for ReadyEvent {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Kills the process groups of short-lived tools on drop, including what they started.
///
/// Wallpaper workers are not tracked here: the supervisor kills them itself, and a group id kept
/// for days could belong to someone else by then.
pub(crate) struct WorkerJob {
    groups: Mutex<Vec<Pid>>,
}

impl WorkerJob {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "creating the Windows job object can fail"
    )]
    pub(crate) fn new_kill_on_close() -> Result<Self, String> {
        Ok(Self {
            groups: Mutex::new(Vec::new()),
        })
    }

    /// Tracks a child started with [`BackgroundCommand::in_background`].
    pub(crate) fn assign(&self, child: &Child) {
        if let (Some(pid), Ok(mut groups)) = (Pid::from_raw(child.id() as i32), self.groups.lock())
        {
            groups.push(pid);
        }
    }
}

impl Drop for WorkerJob {
    fn drop(&mut self) {
        if let Ok(groups) = self.groups.get_mut() {
            for group in groups.drain(..) {
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn reads_the_proportional_set_size() {
        let rollup = "55d0-7ffe ---p 00000000 00:00 0 [rollup]\nRss:  9000 kB\nPss:  1234 kB\n";
        assert_eq!(parse_pss(rollup), Some(1234 * 1024));
        assert_eq!(parse_pss(""), None);
    }

    #[test]
    fn dropping_a_job_kills_its_children() {
        let mut child = Command::new("sleep")
            .arg("60")
            .in_background()
            .spawn()
            .expect("spawn");
        let job = WorkerJob::new_kill_on_close().expect("job");
        job.assign(&child);
        drop(job);
        assert_eq!(child.wait().expect("wait").signal(), Some(9));
    }
}
