//! Global shortcuts on X11: Ctrl+Alt+P (pause), Ctrl+Alt+M (mute) and Ctrl+Alt+N (next).
//!
//! Wayland lets no client grab keys, so registration fails there. Its desktops can bind keys to
//! `frame-ui --pause`, `--mute` and `--next` instead, which work through `instance.rs`.

use std::sync::{Arc, Mutex, PoisonError};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, GrabMode, ModMask, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::window::wake_ui;

/// Action bound to a global shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    /// Pause or resume the wallpaper.
    TogglePause,
    /// Mute or unmute the wallpaper.
    ToggleMute,
    /// Show the next wallpaper.
    NextWallpaper,
}

impl HotkeyAction {
    /// Command line flag that asks the running instance for this action.
    #[must_use]
    pub fn from_flag(flag: &str) -> Option<Self> {
        match flag {
            "--pause" => Some(Self::TogglePause),
            "--mute" => Some(Self::ToggleMute),
            "--next" => Some(Self::NextWallpaper),
            _ => None,
        }
    }

    pub(crate) const fn to_byte(self) -> u8 {
        match self {
            Self::TogglePause => b'p',
            Self::ToggleMute => b'm',
            Self::NextWallpaper => b'n',
        }
    }

    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        SHORTCUTS
            .iter()
            .find(|(letter, _)| *letter == byte)
            .map(|(_, action)| *action)
    }
}

/// Lowercase Latin keysyms are their ASCII codes.
const SHORTCUTS: [(u8, HotkeyAction); 3] = [
    (b'p', HotkeyAction::TogglePause),
    (b'm', HotkeyAction::ToggleMute),
    (b'n', HotkeyAction::NextWallpaper),
];

/// Active key grabs, released on drop.
pub struct GlobalHotkeys {
    connection: Arc<RustConnection>,
    /// Only there to receive the message that ends the thread.
    window: Window,
    worker: Option<std::thread::JoinHandle<()>>,
    queue: Arc<Mutex<Vec<HotkeyAction>>>,
}

impl GlobalHotkeys {
    /// Grabs the default shortcuts, leaving out those another program already has.
    pub fn register_default() -> Result<Self, String> {
        Self::register().map_err(|err| format!("global shortcuts are not available: {err}"))
    }

    fn register() -> Result<Self, Box<dyn std::error::Error>> {
        if crate::process::is_wayland() {
            return Err("Wayland does not support them".into());
        }
        let (connection, screen) = RustConnection::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id()?;
        connection.create_window(
            0,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )?;

        let mut keys = Vec::new();
        for (keycode, action) in shortcut_keycodes(&connection)? {
            let mut grabbed = true;
            // Caps Lock and Num Lock count as modifiers and must not get in the way.
            for locks in [
                ModMask::default(),
                ModMask::LOCK,
                ModMask::M2,
                ModMask::LOCK | ModMask::M2,
            ] {
                grabbed &= connection
                    .grab_key(
                        false,
                        root,
                        ModMask::CONTROL | ModMask::M1 | locks,
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )?
                    .check()
                    .is_ok();
            }
            if !grabbed {
                tracing::info!(?action, "global shortcut is taken by another program");
            }
            keys.push((keycode, action));
        }

        let connection = Arc::new(connection);
        let queue = Arc::new(Mutex::new(Vec::new()));
        let (events, sink) = (Arc::clone(&connection), Arc::clone(&queue));
        let worker = std::thread::Builder::new()
            .name("frame-ui-hotkeys".to_owned())
            .spawn(move || {
                while let Ok(event) = events.wait_for_event() {
                    match event {
                        Event::KeyPress(press) => {
                            if let Some((_, action)) =
                                keys.iter().find(|(keycode, _)| *keycode == press.detail)
                            {
                                sink.lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .push(*action);
                                wake_ui();
                            }
                        }
                        Event::ClientMessage(message) if message.window == window => break,
                        _ => {}
                    }
                }
            })?;
        Ok(Self {
            connection,
            window,
            worker: Some(worker),
            queue,
        })
    }

    /// Drains the shortcuts pressed since the last call.
    pub fn poll_actions(&mut self) -> Vec<HotkeyAction> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Finds the keys that type the shortcut letters in the current layout.
fn shortcut_keycodes(
    connection: &RustConnection,
) -> Result<Vec<(u8, HotkeyAction)>, Box<dyn std::error::Error>> {
    let setup = connection.setup();
    let first = setup.min_keycode;
    let mapping = connection
        .get_keyboard_mapping(first, setup.max_keycode - first + 1)?
        .reply()?;
    let per_key = usize::from(mapping.keysyms_per_keycode).max(1);
    Ok(SHORTCUTS
        .iter()
        .filter_map(|(letter, action)| {
            let index = mapping
                .keysyms
                .chunks(per_key)
                .position(|keysyms| keysyms.contains(&u32::from(*letter)))?;
            Some((first.checked_add(u8::try_from(index).ok()?)?, *action))
        })
        .collect())
}

impl Drop for GlobalHotkeys {
    fn drop(&mut self) {
        // An empty event mask delivers the message to the window's creator: our own thread.
        let stop = ClientMessageEvent::new(32, self.window, 1_u32, [0_u32; 5]);
        let sent = self
            .connection
            .send_event(false, self.window, EventMask::NO_EVENT, stop)
            .is_ok()
            && self.connection.flush().is_ok();
        if let Some(worker) = self.worker.take()
            && sent
        {
            let _ = worker.join();
        }
    }
}
