//! Window list of KWin, which offers no Wayland protocol for it.
//!
//! KWin runs a small script (`kwin_windows.js`) that calls [`Receiver::report`] over D-Bus whenever
//! the active or covering windows change. The script is loaded for as long as [`KwinWindows`] lives.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use zbus::blocking::{Connection, connection};

use super::windows::{WindowReport, parse_report};

const SCRIPT: &str = include_str!("kwin_windows.js");
const OBJECT_PATH: &str = "/io/github/frame_rust/Windows";
const KWIN: &str = "org.kde.KWin";
const SCRIPTING_PATH: &str = "/Scripting";
const SCRIPTING: &str = "org.kde.kwin.Scripting";

type Windows = Arc<Mutex<Vec<WindowReport>>>;

struct Receiver {
    windows: Windows,
}

#[zbus::interface(name = "io.github.frame_rust.Windows1")]
impl Receiver {
    fn report(&self, text: &str) {
        *self.windows.lock().unwrap_or_else(PoisonError::into_inner) = parse_report(text);
    }
}

/// A script running in KWin; unloaded on drop.
pub(crate) struct KwinWindows {
    connection: Connection,
    plugin: String,
    windows: Windows,
}

impl KwinWindows {
    /// Loads the script, or explains why KWin did not take it.
    pub(crate) fn start() -> Result<Self, String> {
        Self::load().map_err(|err| err.to_string())
    }

    fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let windows = Windows::default();
        let receiver = Receiver {
            windows: Arc::clone(&windows),
        };
        let connection = connection::Builder::session()?
            .serve_at(OBJECT_PATH, receiver)?
            .build()?;
        let service = connection.unique_name().ok_or("no bus name")?.to_string();
        let pid = std::process::id();
        let plugin = format!("frame-rust-{pid}");
        let file = script_file(pid);
        std::fs::write(
            &file,
            SCRIPT
                .replace("@SERVICE@", &service)
                .replace("@PID@", &pid.to_string()),
        )?;
        let running = Self {
            connection,
            plugin,
            windows,
        };
        let loaded = running.call(
            "loadScript",
            &(file.to_string_lossy().as_ref(), running.plugin.as_str()),
        );
        let started = loaded.and_then(|()| running.call("start", &()));
        // KWin reads the file when the script starts, which it may do after answering.
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let _ = std::fs::remove_file(file);
        });
        started?;
        Ok(running)
    }

    fn call<B>(&self, method: &str, body: &B) -> zbus::Result<()>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.connection
            .call_method(Some(KWIN), SCRIPTING_PATH, Some(SCRIPTING), method, body)
            .map(|_| ())
    }

    /// The windows of the latest report.
    pub(crate) fn report(&self) -> Vec<WindowReport> {
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for KwinWindows {
    fn drop(&mut self) {
        if let Err(err) = self.call("unloadScript", &self.plugin.as_str()) {
            tracing::debug!(error = %err, "could not unload the KWin script");
        }
        let _ = std::fs::remove_file(script_file(std::process::id()));
    }
}

fn script_file(pid: u32) -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!("frame-rust-kwin-{pid}.js"))
}
