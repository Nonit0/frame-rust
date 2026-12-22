//! Single instance through a locked file, with a socket to bring the running one to the front or
//! to send it an action: a connection carries one [`HotkeyAction`] byte, or nothing to activate.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::fs::{FlockOperation, flock};

use crate::hotkeys::HotkeyAction;
use crate::process::runtime_dir;
use crate::window::wake_ui;

/// Held by the running instance; the lock goes away with the process.
pub struct SingleInstanceGuard {
    _lock: File,
    socket: PathBuf,
    activate: Arc<AtomicBool>,
    actions: Arc<Mutex<Vec<HotkeyAction>>>,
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
        let actions = Arc::new(Mutex::new(Vec::new()));
        let (on_connect, on_action) = (Arc::clone(&activate), Arc::clone(&actions));
        std::thread::Builder::new()
            .name("frame-ui-instance".to_owned())
            .spawn(move || {
                while let Ok((mut stream, _)) = listener.accept() {
                    let mut byte = [0_u8; 1];
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    match stream.read(&mut byte) {
                        Ok(0) | Err(_) => on_connect.store(true, Ordering::Release),
                        Ok(_) => {
                            if let Some(action) = HotkeyAction::from_byte(byte[0]) {
                                on_action
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .push(action);
                            }
                        }
                    }
                    wake_ui();
                }
            })
            .map_err(|err| format!("cannot watch for other instances: {err}"))?;
        Ok(Some(Self {
            _lock: lock,
            socket,
            activate,
            actions,
        }))
    }

    /// Asks the running instance for `action`.
    ///
    /// # Errors
    ///
    /// When no instance is running.
    pub fn send(action: HotkeyAction) -> Result<(), String> {
        Self::send_in(&runtime_dir(), action)
    }

    fn send_in(dir: &Path, action: HotkeyAction) -> Result<(), String> {
        UnixStream::connect(dir.join("ui.sock"))
            .and_then(|mut stream| stream.write_all(&[action.to_byte()]))
            .map_err(|err| format!("frame-rust is not running: {err}"))
    }

    /// Takes the actions other launches asked for.
    #[must_use]
    pub fn poll_actions(&self) -> Vec<HotkeyAction> {
        std::mem::take(&mut *self.actions.lock().unwrap_or_else(PoisonError::into_inner))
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
    use std::time::Instant;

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
        first.activate_event().store(false, Ordering::Release);
        for action in [HotkeyAction::ToggleMute, HotkeyAction::NextWallpaper] {
            SingleInstanceGuard::send_in(&dir, action).expect("running instance");
        }
        let mut received = Vec::new();
        while received.len() < 2 {
            assert!(Instant::now() < deadline, "actions not received");
            received.extend(first.poll_actions());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            received,
            [HotkeyAction::ToggleMute, HotkeyAction::NextWallpaper]
        );
        assert!(!first.activate_event().load(Ordering::Acquire));
        drop(first);
        assert!(SingleInstanceGuard::send_in(&dir, HotkeyAction::ToggleMute).is_err());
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
