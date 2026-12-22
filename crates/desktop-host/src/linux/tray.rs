//! System tray icon through the freedesktop StatusNotifierItem protocol.
//!
//! Cinnamon, KDE, MATE, XFCE and GNOME with an AppIndicator extension show these items. The item
//! lives on its own D-Bus thread; menu choices are queued for [`SystemTrayIcon::poll_commands`].

use std::sync::{Arc, Mutex, PoisonError};

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
use ksni::{Icon, OfflineReason, ToolTip, Tray};

use crate::{DesktopHostError, Result, TrayCommand, TrayLabels};

/// Theme icon used when the caller has no image of its own.
const FALLBACK_ICON: &str = "preferences-desktop-wallpaper";

type Waker = Box<dyn Fn() + Send + Sync>;

/// Commands chosen in the menu, and what to call when one arrives.
#[derive(Default)]
struct Queue {
    commands: Mutex<Vec<TrayCommand>>,
    waker: Mutex<Option<Waker>>,
}

impl Queue {
    fn push(&self, command: TrayCommand) {
        self.commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(command);
        if let Some(wake) = &*self.waker.lock().unwrap_or_else(PoisonError::into_inner) {
            wake();
        }
    }
}

/// State the D-Bus thread reads to answer the panel.
struct Item {
    queue: Arc<Queue>,
    labels: TrayLabels,
    tooltip: String,
    icon: Option<Icon>,
    with_ui: bool,
    paused: bool,
    muted: bool,
}

impl Item {
    fn entry(label: &str, command: TrayCommand) -> MenuItem<Self> {
        StandardItem {
            // Underscores mark access keys in the menu protocol.
            label: label.replace('_', "__"),
            activate: Box::new(move |item: &mut Self| item.queue.push(command)),
            ..StandardItem::default()
        }
        .into()
    }
}

impl Tray for Item {
    fn id(&self) -> String {
        "frame-rust".into()
    }

    fn title(&self) -> String {
        "frame-rust".into()
    }

    fn icon_name(&self) -> String {
        if self.icon.is_some() {
            String::new()
        } else {
            FALLBACK_ICON.into()
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        self.icon.iter().cloned().collect()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: self.tooltip.clone(),
            ..ToolTip::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        if self.with_ui {
            self.queue.push(TrayCommand::OpenUi);
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let labels = &self.labels;
        let mut menu = Vec::new();
        if self.with_ui {
            menu.push(Self::entry(&labels.open_ui, TrayCommand::OpenUi));
            menu.push(MenuItem::Separator);
        }
        menu.push(Self::entry(
            if self.paused {
                &labels.resume
            } else {
                &labels.pause
            },
            TrayCommand::TogglePause,
        ));
        menu.push(
            CheckmarkItem {
                label: labels.mute.replace('_', "__"),
                checked: self.muted,
                activate: Box::new(|item: &mut Self| item.queue.push(TrayCommand::ToggleMute)),
                ..CheckmarkItem::default()
            }
            .into(),
        );
        if self.with_ui {
            menu.push(Self::entry(
                &labels.next_wallpaper,
                TrayCommand::NextWallpaper,
            ));
        }
        menu.push(Self::entry(&labels.reload, TrayCommand::Reload));
        menu.push(MenuItem::Separator);
        menu.push(Self::entry(&labels.exit, TrayCommand::Exit));
        menu
    }

    /// Keeps the item registered, so it shows up again after the panel restarts.
    fn watcher_offline(&self, _reason: OfflineReason) -> bool {
        true
    }
}

/// Tray icon, removed on drop.
pub struct SystemTrayIcon {
    handle: Handle<Item>,
    queue: Arc<Queue>,
}

impl SystemTrayIcon {
    /// Shows a tray icon for a wallpaper process without a window.
    pub fn new(tooltip: &str) -> Result<Self> {
        Self::spawn(tooltip, false, None, TrayLabels::default())
    }

    /// Shows a tray icon whose menu can open the user interface.
    pub fn new_with_ui(tooltip: &str) -> Result<Self> {
        Self::spawn(tooltip, true, None, TrayLabels::default())
    }

    /// Same as [`Self::new_with_ui`], drawn from PNG bytes when given.
    pub fn new_with_ui_and_icon(tooltip: &str, custom_icon_png: Option<&[u8]>) -> Result<Self> {
        Self::spawn(tooltip, true, custom_icon_png, TrayLabels::default())
    }

    /// Same as [`Self::new_with_ui_and_icon`], with localized menu labels.
    pub fn new_with_ui_and_icon_and_labels(
        tooltip: &str,
        custom_icon_png: Option<&[u8]>,
        labels: TrayLabels,
    ) -> Result<Self> {
        Self::spawn(tooltip, true, custom_icon_png, labels)
    }

    fn spawn(
        tooltip: &str,
        with_ui: bool,
        icon_png: Option<&[u8]>,
        labels: TrayLabels,
    ) -> Result<Self> {
        let queue = Arc::new(Queue::default());
        let item = Item {
            queue: Arc::clone(&queue),
            labels,
            tooltip: tooltip.to_owned(),
            icon: icon_png.and_then(decode_icon),
            with_ui,
            paused: false,
            muted: false,
        };
        // At login the program can start before the panel, which then picks the item up later.
        let handle = item
            .assume_sni_available(true)
            .spawn()
            .map_err(|err| DesktopHostError::Tray(err.to_string()))?;
        Ok(Self { handle, queue })
    }

    /// Calls `waker` from the D-Bus thread whenever a command is queued.
    pub fn set_waker(&mut self, waker: impl Fn() + Send + Sync + 'static) {
        *self
            .queue
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(waker));
    }

    /// Replaces the menu labels.
    pub fn set_labels(&mut self, labels: TrayLabels) {
        self.handle.update(|item| item.labels = labels);
    }

    /// Updates the menu state and the tooltip.
    pub fn update_status(&mut self, paused: bool, muted: bool, tooltip: &str) {
        self.handle.update(|item| {
            item.paused = paused;
            item.muted = muted;
            tooltip.clone_into(&mut item.tooltip);
        });
    }

    /// Drains queued tray commands.
    pub fn poll_commands(&mut self) -> Vec<TrayCommand> {
        std::mem::take(
            &mut *self
                .queue
                .commands
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

impl Drop for SystemTrayIcon {
    fn drop(&mut self) {
        self.handle.shutdown().wait();
    }
}

/// Decodes an 8-bit RGBA PNG into the big-endian ARGB the protocol wants.
fn decode_icon(bytes: &[u8]) -> Option<Icon> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut data = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut data).ok()?;
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    data.truncate(info.buffer_size());
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.rotate_right(1);
    }
    Some(Icon {
        width: i32::try_from(info.width).ok()?,
        height: i32::try_from(info.height).ok()?,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_pixels_become_argb() {
        let mut png_bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut png_bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&[1, 2, 3, 4]))
            .expect("encode");
        let icon = decode_icon(&png_bytes).expect("decode");
        assert_eq!((icon.width, icon.height), (1, 1));
        assert_eq!(icon.data, [4, 1, 2, 3]);
        assert!(decode_icon(b"not a png").is_none());
    }
}
