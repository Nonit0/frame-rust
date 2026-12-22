//! Single instance through a locked file, with a socket to bring the running one to the front.

use std::fs::{self, File};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{FlockOperation, flock};

use crate::process::runtime_dir;
use crate::window::wake_ui;

/// Held by the running instance; the lock goes away with the process.
pub struct SingleInstanceGuard {
    _lock: File,
    socket: PathBuf,
    activate: Arc<AtomicBool>,
}

impl SingleInstanceGuard {
    /// Becomes the running instance, or asks it to show its window and returns `None`.
    pub fn acquire() -> Result<Option<Self>, String> {
        Self::acquire_in(&runtime_dir())
    }

    fn acquire_in(dir: &Path) -> Result<Option<Self>, String> {
        let socket = dir.join("ui.sock");
        let lock = File::create(dir.join("ui.lock"))
            .map_err(|err| format!("cannot create the instance lock: {err}"))?;
        if flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
            let _ = UnixStream::connect(&socket);
            return Ok(None);
        }
        // The lock is ours, so a socket still here was left by a crash.
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket)
            .map_err(|err| format!("cannot listen for other instances: {err}"))?;
        let activate = Arc::new(AtomicBool::new(false));
        let on_connect = Arc::clone(&activate);
        std::thread::Builder::new()
            .name("frame-ui-instance".to_owned())
            .spawn(move || {
                while listener.accept().is_ok() {
                    on_connect.store(true, Ordering::Release);
                    wake_ui();
                }
            })
            .map_err(|err| format!("cannot watch for other instances: {err}"))?;
        Ok(Some(Self {
            _lock: lock,
            socket,
            activate,
        }))
    }

    /// Set when another launch asked for the window.
    #[must_use]
    pub fn activate_event(&self) -> &AtomicBool {
        &self.activate
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn second_instance_activates_the_first() {
        let dir = std::env::temp_dir().join(format!("frame-ui-instance-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let first = SingleInstanceGuard::acquire_in(&dir)
            .expect("lock")
            .expect("first instance");
        assert!(
            SingleInstanceGuard::acquire_in(&dir)
                .expect("lock")
                .is_none()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !first.activate_event().load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "not activated");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(first);
        // A process forked by another test can hold a copy of the lock until it calls exec.
        while SingleInstanceGuard::acquire_in(&dir)
            .expect("lock")
            .is_none()
        {
            assert!(Instant::now() < deadline, "the lock was not released");
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
