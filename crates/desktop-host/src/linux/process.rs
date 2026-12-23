//! Process hygiene shared by every Linux wallpaper worker: priority, heap trimming and the
//! "first frame is on screen" signal the supervisor waits for.

use std::path::Path;

use rustix::process::{Pid, setpriority_process};

/// Nice value of a settled wallpaper worker, the counterpart of `BELOW_NORMAL_PRIORITY_CLASS`.
const BACKGROUND_NICE: i32 = 10;

/// Name of the thread that starts the programs the user opens from a wallpaper. It keeps its
/// priority, because they inherit it.
pub(crate) const LAUNCHER_THREAD: &str = "launcher";

/// Creates the file `name` so a supervisor watching that path knows that frame 1 is on screen.
///
/// Linux has no named kernel events; the supervisor passes an absolute path in a private runtime
/// directory. Anything else is ignored.
pub fn signal_named_event(name: &str) {
    let path = Path::new(name);
    if path.is_absolute()
        && let Err(err) = std::fs::write(path, b"")
    {
        tracing::warn!(path = %path.display(), error = %err, "could not signal the first frame");
    }
}

/// Returns freed heap pages to the kernel (glibc keeps them after loading a heavy scene).
pub fn trim_process_working_set() {
    #[cfg(target_env = "gnu")]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim` is a glibc function that takes its own locks and only releases
        // unused heap memory; it has no preconditions.
        unsafe { malloc_trim(0) };
    }
}

/// Same as [`trim_process_working_set`]: child processes manage their own heaps on Linux.
pub fn trim_process_tree_working_sets() {
    trim_process_working_set();
}

/// Lowers the priority of every thread of this process, so wallpapers yield to other programs.
pub fn lower_process_priority_below_normal() {
    lower_threads_of(std::process::id());
}

/// Lowers the priority of this process and all of its descendants.
pub fn lower_process_tree_priority_below_normal() {
    let mut pending = vec![std::process::id()];
    while let Some(pid) = pending.pop() {
        lower_threads_of(pid);
        pending.extend(children_of(pid));
    }
}

/// Lists the numeric entries of `/proc/<pid>/task`.
fn threads_of(pid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

/// Lists the direct children of `pid` (each thread records the ones it spawned).
fn children_of(pid: u32) -> Vec<u32> {
    threads_of(pid)
        .into_iter()
        .filter_map(|tid| std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/children")).ok())
        .flat_map(|list| {
            list.split_ascii_whitespace()
                .filter_map(|child| child.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect()
}

/// Sets the background nice value on each thread: Linux keeps it per thread, not per process.
fn lower_threads_of(pid: u32) {
    for tid in threads_of(pid) {
        let name = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/comm"));
        if name.is_ok_and(|name| name.trim_end() == LAUNCHER_THREAD) {
            continue;
        }
        let tid = i32::try_from(tid).ok().and_then(Pid::from_raw);
        let _ = setpriority_process(tid, BACKGROUND_NICE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_signal_creates_the_named_file_only_for_absolute_paths() {
        let path = std::env::temp_dir().join(format!("frame-rust-ready-{}", std::process::id()));
        signal_named_event(&path.to_string_lossy());
        assert!(path.is_file());
        std::fs::remove_file(&path).expect("remove");
        signal_named_event("frame-rust-relative-ready-name");
        assert!(!Path::new("frame-rust-relative-ready-name").exists());
    }

    #[test]
    fn spawned_children_are_listed() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn");
        let listed = children_of(std::process::id()).contains(&child.id());
        child.kill().expect("kill");
        child.wait().expect("wait");
        assert!(listed);
    }
}
