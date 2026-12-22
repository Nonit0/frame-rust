//! Win32 helpers for the processes the desktop manager starts: hidden consoles, kill-on-close
//! jobs, first-frame events and memory counters. `linux/process.rs` is the Linux counterpart.

use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::PCWSTR;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// File name of the wallpaper worker.
pub(crate) const WORKER_EXE_NAME: &str = "frame-tools.exe";

/// Whether one wallpaper can stretch over all monitors.
pub(crate) const fn can_span_monitors() -> bool {
    true
}

/// Spawn setting shared by every helper process.
pub(crate) trait BackgroundCommand {
    /// Runs the command without a console window.
    fn in_background(&mut self) -> &mut Self;
}

impl BackgroundCommand for Command {
    fn in_background(&mut self) -> &mut Self {
        self.creation_flags(CREATE_NO_WINDOW)
    }
}

/// Working set of a running child, in bytes.
pub(crate) fn process_memory_bytes(child: &Child) -> Option<usize> {
    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: The handle is a live child process handle and `pmc.cb` matches the struct size.
    unsafe {
        GetProcessMemoryInfo(
            HANDLE(child.as_raw_handle()),
            &mut pmc,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    }
    .is_ok()
    .then_some(pmc.WorkingSetSize)
}

/// RAII Win32 manual-reset named event used to detect when a newly spawned wallpaper worker
/// has painted its first frame so the previous worker can be retired with zero blank gap.
pub(crate) struct ReadyEvent {
    handle: HANDLE,
    name: String,
}

impl ReadyEvent {
    /// Creates the event; `id` only has to be unique among live events of this session.
    pub(crate) fn create(id: &str) -> Option<Self> {
        let name = format!("Local\\frame-rust-{id}");
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 string valid for the `CreateEventW` call.
        let handle =
            unsafe { CreateEventW(None, true, false, PCWSTR::from_raw(wide.as_ptr())) }.ok()?;
        Some(Self { handle, name })
    }

    /// Name to pass to the worker with `--ready-event`.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Returns `true` once the worker has signaled the event.
    pub(crate) fn is_signaled(&self) -> bool {
        // SAFETY: `self.handle` is a live kernel event handle owned until `Drop`.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for ReadyEvent {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: Releases the event handle owned by this RAII guard.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// RAII Win32 Job Object ensuring all spawned child processes terminate on drop.
pub(crate) struct WorkerJob(HANDLE);

impl WorkerJob {
    pub(crate) fn new_kill_on_close() -> Result<Self, String> {
        // SAFETY: `CreateJobObjectW(None, None)` creates an anonymous Job Object handle.
        let handle = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
            .map_err(|e| format!("CreateJobObjectW failed: {e}"))?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` matches `JobObjectExtendedLimitInformation` and `handle` is valid.
        let res = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if let Err(e) = res {
            // SAFETY: Roll back handle on setup error.
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(format!("SetInformationJobObject failed: {e}"));
        }
        Ok(Self(handle))
    }

    pub(crate) fn assign(&self, child: &Child) {
        let proc_handle = HANDLE(child.as_raw_handle());
        // SAFETY: Both handles are valid live Win32 kernel handles.
        unsafe {
            let _ = AssignProcessToJobObject(self.0, proc_handle);
        }
    }
}

impl Drop for WorkerJob {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Closing the Job Object triggers `KILL_ON_JOB_CLOSE` for all live workers.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}
