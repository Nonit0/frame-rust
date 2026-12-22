//! Linux audio: PulseAudio protocol (also spoken by PipeWire) and MPRIS media sessions.
//!
//! The types keep the names and signatures of their Windows counterparts, so the wallpaper
//! runners use either without platform code:
//!
//! - `pulse.rs`: the loopback capture and the detector for sound from other applications.
//! - `mpris.rs`: track metadata, cover art and transport controls over the session D-Bus.

mod mpris;
mod pulse;

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

pub use mpris::SmtcMediaMonitor;
pub use pulse::{OtherAudioMonitor, WasapiLoopbackCapture};

/// What a background thread was asked to do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Control {
    stop: bool,
    paused: bool,
    /// Set to end the current wait early, cleared by that wait.
    wake: bool,
}

/// Control block shared with a background thread.
#[derive(Debug, Default)]
struct Signal {
    control: Mutex<Control>,
    changed: Condvar,
}

impl Signal {
    fn update(&self, change: impl FnOnce(&mut Control)) {
        change(&mut self.control.lock().unwrap_or_else(PoisonError::into_inner));
        self.changed.notify_all();
    }

    fn get(&self) -> Control {
        *self.control.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits up to `timeout`, or less when the thread is stopped or woken.
    fn wait(&self, timeout: Duration) -> Control {
        let guard = self.control.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |control| !control.stop && !control.wake)
            .unwrap_or_else(PoisonError::into_inner);
        guard.wake = false;
        *guard
    }
}

/// A background thread that is stopped and joined on drop.
#[derive(Debug)]
struct Worker {
    signal: Arc<Signal>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn spawn(name: &str, run: impl FnOnce(&Signal) + Send + 'static) -> Self {
        let signal = Arc::new(Signal::default());
        let shared = Arc::clone(&signal);
        let thread = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || run(&shared))
            .map_err(|err| tracing::warn!(error = %err, "could not start the {name} thread"))
            .ok();
        Self { signal, thread }
    }

    fn stop(&mut self) {
        self.signal.update(|control| control.stop = true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_wakes_and_stops_without_waiting_for_the_timeout() {
        let started = std::time::Instant::now();
        let mut worker = Worker::spawn(
            "test",
            |signal| {
                while !signal.wait(Duration::from_secs(60)).stop {}
            },
        );
        worker.signal.update(|control| control.wake = true);
        worker.stop();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(worker.thread.is_none());
    }
}
