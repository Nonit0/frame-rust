//! GTK 3 top-level window of the desktop manager, hosting its WebKitGTK view.
//!
//! GTK is initialized when the first window opens, so a start hidden in the tray stays small.
//! Until then the main loop sleeps on a condition variable; afterwards it sleeps in GLib.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use wry::WebViewBuilderExtUnix;

use crate::accent::{WindowsAccentPalette, accent_from_rgb};
use crate::i18n::tr_or;
use crate::protocol::APP_LOGO_PNG;

const MIN_WINDOW_WIDTH: i32 = 960;
const MIN_WINDOW_HEIGHT: i32 = 640;
/// Name shared by `WM_CLASS`, the desktop entry and the icon.
const APP_ID: &str = "frame-rust";

/// What the window currently shows, for the web view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSyncEvent {
    /// The window is minimized.
    Minimized,
    /// The window is visible with this client size.
    VisibleSized(u32, u32),
}

#[derive(Default)]
struct WindowFlags {
    close_requested: Cell<bool>,
    minimized: Cell<bool>,
}

/// Top-level window; destroyed on drop.
pub struct UiWindow {
    window: gtk::Window,
    container: gtk::Box,
    flags: Rc<WindowFlags>,
}

impl UiWindow {
    /// Creates and shows a window with a dark title bar.
    pub fn new(title: &str, width: i32, height: i32) -> Result<Self, String> {
        init_gtk()?;
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title(title);
        window.set_default_size(width, height);
        window.set_size_request(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT);
        window.set_position(gtk::WindowPosition::Center);
        window.set_icon(load_icon(APP_LOGO_PNG).as_ref());

        let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
        window.add(&container);

        let flags = Rc::new(WindowFlags::default());
        let on_close = Rc::clone(&flags);
        window.connect_delete_event(move |_, _| {
            on_close.close_requested.set(true);
            glib::Propagation::Stop
        });
        let on_state = Rc::clone(&flags);
        window.connect_window_state_event(move |_, event| {
            on_state.minimized.set(
                event
                    .new_window_state()
                    .contains(gtk::gdk::WindowState::ICONIFIED),
            );
            glib::Propagation::Proceed
        });
        window.show_all();
        Ok(Self {
            window,
            container,
            flags,
        })
    }

    /// Builds `builder`'s web view filling this window.
    pub fn build_webview(&self, builder: wry::WebViewBuilder<'_>) -> wry::Result<wry::WebView> {
        builder.build_gtk(&self.container)
    }

    /// Owner for modal dialogs.
    #[must_use]
    pub fn dialog_owner(&self) -> gtk::Window {
        self.window.clone()
    }

    /// GTK lays the web view out by itself.
    pub fn set_live_resize_handler(&self, _handler: Box<dyn Fn(u32, u32)>) {}

    /// Counterpart of [`Self::set_live_resize_handler`].
    pub fn clear_live_resize_handler(&self) {}

    /// Client size in pixels.
    #[must_use]
    pub fn client_size(&self) -> (u32, u32) {
        let (width, height) = self.window.size();
        (width.max(1) as u32, height.max(1) as u32)
    }

    /// Returns `true` while the window is minimized.
    #[must_use]
    pub fn is_minimized(&self) -> bool {
        self.flags.minimized.get()
    }

    /// Restores the window if needed and asks for the focus.
    pub fn focus(&self) {
        self.window.deiconify();
        self.window.present_with_time(gtk::current_event_time());
    }

    /// Handles pending events.
    pub fn pump_messages(&self) {
        pump_thread_messages();
    }

    /// Returns `true` once after the user asked to close the window.
    #[must_use]
    pub fn take_close_requested(&self) -> bool {
        self.flags.close_requested.replace(false)
    }

    /// Current state for the web view.
    #[must_use]
    pub fn current_sync_state(&self) -> WindowSyncEvent {
        if self.is_minimized() {
            WindowSyncEvent::Minimized
        } else {
            let (width, height) = self.client_size();
            WindowSyncEvent::VisibleSized(width, height)
        }
    }
}

impl Drop for UiWindow {
    fn drop(&mut self) {
        // SAFETY: No other code keeps using the window; GTK releases its children.
        unsafe { self.window.destroy() };
        pump_thread_messages();
    }
}

fn init_gtk() -> Result<(), String> {
    if gtk::is_initialized_main_thread() {
        return Ok(());
    }
    glib::set_prgname(Some(APP_ID));
    glib::set_application_name("frame-rust");
    gtk::init().map_err(|err| format!("GTK could not start: {err}"))?;
    gtk::gdk::set_program_class(APP_ID);
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(true);
    }
    Ok(())
}

fn load_icon(png: &[u8]) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    let loader = gtk::gdk_pixbuf::PixbufLoader::new();
    loader.write(png).ok()?;
    loader.close().ok()?;
    loader.pixbuf()
}

/// Set by [`wake_ui`] until the main loop has seen it.
static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Ends the current or next wait of the main loop. May be called from any thread.
pub(crate) fn wake_ui() {
    *WAKE.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
    WAKE.1.notify_all();
    glib::MainContext::default().wakeup();
}

/// Handles pending GTK events, if GTK is running.
pub fn pump_thread_messages() {
    if gtk::is_initialized_main_thread() {
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
    }
}

/// Sleeps until there are GTK events, [`wake_ui`] is called or `timeout_ms` has passed. Returns
/// `true` when `activate` was set meanwhile, and clears it.
pub fn wait_for_ui_messages_or_event(timeout_ms: u32, activate: Option<&AtomicBool>) -> bool {
    let activated = || activate.is_some_and(|flag| flag.swap(false, Ordering::AcqRel));
    if activated() {
        return true;
    }
    let timeout = Duration::from_millis(timeout_ms.into());
    let mut woken = WAKE.0.lock().unwrap_or_else(PoisonError::into_inner);
    if !*woken {
        if gtk::is_initialized_main_thread() {
            drop(woken);
            let expired = Rc::new(Cell::new(false));
            let on_timeout = Rc::clone(&expired);
            let source = glib::timeout_add_local_once(timeout, move || on_timeout.set(true));
            glib::MainContext::default().iteration(true);
            if !expired.get() {
                source.remove();
            }
            woken = WAKE.0.lock().unwrap_or_else(PoisonError::into_inner);
        } else {
            woken = WAKE
                .1
                .wait_timeout_while(woken, timeout, |woken| !*woken)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
    *woken = false;
    drop(woken);
    activated()
}

/// File types offered when importing a wallpaper. Windows programs are left out.
const FILTERS: [(&str, &str, &[&str]); 6] = [
    (
        "dialog.filter.all",
        "All Supported Wallpapers",
        &[
            "*.mp4", "*.mkv", "*.webm", "*.mov", "*.avi", "*.gif", "*.png", "*.jpg", "*.jpeg",
            "*.webp", "*.bmp", "*.html", "*.htm", "*.pkg", "*.json", "*.zip", "*.7z",
        ],
    ),
    (
        "dialog.filter.video",
        "Video & GIF (*.mp4, *.mkv, *.webm, *.gif)",
        &["*.mp4", "*.mkv", "*.webm", "*.mov", "*.avi", "*.gif"],
    ),
    (
        "dialog.filter.images",
        "Images (*.png, *.jpg, *.webp)",
        &["*.png", "*.jpg", "*.jpeg", "*.webp", "*.bmp"],
    ),
    (
        "dialog.filter.scene",
        "Wallpaper Engine Scene (project.json, *.pkg)",
        &["project.json", "*.pkg", "scene.json"],
    ),
    (
        "dialog.filter.live2d",
        "Live2D Cubism Model (*.model3.json)",
        &["*.model3.json"],
    ),
    (
        "dialog.filter.archives",
        "Wallpaper & Live2D Archives (*.zip, *.7z)",
        &["*.zip", "*.7z"],
    ),
];

fn run_dialog(
    owner: Option<gtk::Window>,
    title: &str,
    action: gtk::FileChooserAction,
    filters: Vec<gtk::FileFilter>,
    folder: Option<&Path>,
) -> Option<PathBuf> {
    init_gtk().ok()?;
    let dialog = gtk::FileChooserNative::new(Some(title), owner.as_ref(), action, None, None);
    for filter in filters {
        dialog.add_filter(filter);
    }
    if let Some(folder) = folder {
        dialog.set_current_folder(folder);
    }
    let accepted = dialog.run() == gtk::ResponseType::Accept;
    let chosen = accepted.then(|| dialog.filename()).flatten();
    dialog.destroy();
    chosen
}

fn file_filter(
    language: &str,
    (key, fallback, patterns): &(&str, &str, &[&str]),
) -> gtk::FileFilter {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(tr_or(language, key, fallback)));
    for pattern in *patterns {
        filter.add_pattern(pattern);
        filter.add_pattern(&pattern.to_ascii_uppercase());
    }
    filter
}

/// Asks for a picture or a video, starting at the pictures folder.
#[must_use]
pub fn pick_media_dialog(owner: Option<gtk::Window>, language: &str) -> Option<PathBuf> {
    let media: [(&str, &str, &[&str]); 2] = [
        (
            "dialog.filter.media",
            "Images and videos",
            &[
                "*.png", "*.jpg", "*.jpeg", "*.webp", "*.gif", "*.mp4", "*.webm",
            ],
        ),
        ("dialog.filter.anyFile", "All files", &["*"]),
    ];
    run_dialog(
        owner,
        tr_or(language, "dialog.chooseMedia", "Choose an image or video"),
        gtk::FileChooserAction::Open,
        media
            .iter()
            .map(|spec| file_filter(language, spec))
            .collect(),
        gtk::glib::user_special_dir(gtk::glib::UserDirectory::Pictures).as_deref(),
    )
}

/// Asks for a wallpaper file.
#[must_use]
pub fn pick_wallpaper_file_dialog(owner: Option<gtk::Window>, language: &str) -> Option<PathBuf> {
    let filters = FILTERS
        .iter()
        .map(|spec| file_filter(language, spec))
        .collect();
    run_dialog(
        owner,
        tr_or(language, "dialog.importFileTitle", "Import Wallpaper File"),
        gtk::FileChooserAction::Open,
        filters,
        None,
    )
}

/// Asks for any file, starting at the installed applications.
#[must_use]
pub fn pick_file_dialog(owner: Option<gtk::Window>, title: &str) -> Option<PathBuf> {
    let applications = Path::new("/usr/share/applications");
    run_dialog(
        owner,
        title,
        gtk::FileChooserAction::Open,
        Vec::new(),
        applications.is_dir().then_some(applications),
    )
}

/// Asks for a folder.
#[must_use]
pub fn pick_folder_dialog(owner: Option<gtk::Window>, title: &str) -> Option<PathBuf> {
    run_dialog(
        owner,
        title,
        gtk::FileChooserAction::SelectFolder,
        Vec::new(),
        None,
    )
}

/// Palette from the selection color of the GTK theme, or the default one before GTK runs.
#[must_use]
pub fn read_windows_accent_palette() -> WindowsAccentPalette {
    if !gtk::is_initialized_main_thread() {
        return WindowsAccentPalette::default();
    }
    gtk::Entry::new()
        .style_context()
        .lookup_color("theme_selected_bg_color")
        .and_then(|color| {
            let scale = |component: f64| (component * 255.0) as f32;
            accent_from_rgb(
                scale(color.red()),
                scale(color.green()),
                scale(color.blue()),
            )
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_or_an_activation_ends_the_wait() {
        let activate = AtomicBool::new(false);
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            wake_ui();
        });
        let started = std::time::Instant::now();
        assert!(!wait_for_ui_messages_or_event(10_000, Some(&activate)));
        assert!(started.elapsed() < Duration::from_secs(5));
        activate.store(true, Ordering::Release);
        assert!(wait_for_ui_messages_or_event(10_000, Some(&activate)));
        assert!(!wait_for_ui_messages_or_event(1, Some(&activate)));
    }
}
