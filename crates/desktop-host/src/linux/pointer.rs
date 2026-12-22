//! Mouse input that reaches the wallpaper: the shared primary-button state and, on Wayland, the
//! `wl_pointer` events of the wallpaper surfaces.
//!
//! A Wayland client only sees the pointer over its own surfaces, so motion and clicks arrive
//! exactly while the bare desktop is under the pointer.

use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};

use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};

use super::wayland::WaylandState;

const LEFT_DOWN: u8 = 1;
const LEFT_PRESSED: u8 = 2;
/// Primary button state for [`poll_left_mouse_button`], which has no access to the host.
static LEFT_BUTTON: AtomicU8 = AtomicU8::new(0);
/// `BTN_LEFT` of `linux/input-event-codes.h`, the code `wl_pointer.button` carries.
const BTN_LEFT: u32 = 0x110;

/// Returns `(held, pressed since the last call)` for the primary mouse button.
#[must_use]
pub fn poll_left_mouse_button() -> (bool, bool) {
    let state = LEFT_BUTTON.fetch_and(!LEFT_PRESSED, Ordering::Relaxed);
    (state & LEFT_DOWN != 0, state & LEFT_PRESSED != 0)
}

/// Records a press of the primary button.
pub(super) fn left_pressed() {
    LEFT_BUTTON.fetch_or(LEFT_DOWN | LEFT_PRESSED, Ordering::Relaxed);
}

/// Records whether the primary button is held.
pub(super) fn set_left_held(held: bool) {
    if held {
        LEFT_BUTTON.fetch_or(LEFT_DOWN, Ordering::Relaxed);
    } else {
        LEFT_BUTTON.fetch_and(!LEFT_DOWN, Ordering::Relaxed);
    }
}

/// What `wl_pointer` reported about the wallpaper surfaces.
#[derive(Default)]
pub(crate) struct PointerState {
    pointer: Option<WlPointer>,
    /// Surface under the pointer and the logical position on it.
    over: Option<(ObjectId, f64, f64)>,
    /// Presses and releases of the primary button since the last [`Self::take_buttons`].
    buttons: Cell<(u32, u32)>,
}

impl PointerState {
    /// The wallpaper surface under the pointer, with the logical position on it.
    pub(crate) const fn over(&self) -> Option<&(ObjectId, f64, f64)> {
        self.over.as_ref()
    }

    /// Returns and clears the counted `(presses, releases)` of the primary button.
    pub(crate) const fn take_buttons(&self) -> (u32, u32) {
        self.buttons.replace((0, 0))
    }

    fn release_pointer(&mut self) {
        if let Some(pointer) = self.pointer.take()
            && pointer.version() >= 3
        {
            pointer.release();
        }
        self.over = None;
        set_left_held(false);
    }
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        (): &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };
        if !capabilities.contains(wl_seat::Capability::Pointer) {
            state.pointer.release_pointer();
        } else if state.pointer.pointer.is_none() {
            state.pointer.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _pointer: &WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let pointer = &mut state.pointer;
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => pointer.over = Some((surface.id(), surface_x, surface_y)),
            wl_pointer::Event::Leave { .. } => {
                pointer.over = None;
                set_left_held(false);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some((_, x, y)) = &mut pointer.over {
                    (*x, *y) = (surface_x, surface_y);
                }
            }
            wl_pointer::Event::Button {
                button: BTN_LEFT,
                state: WEnum::Value(button),
                ..
            } => {
                let (down, up) = pointer.buttons.get();
                if button == wl_pointer::ButtonState::Pressed {
                    left_pressed();
                    pointer.buttons.set((down + 1, up));
                } else {
                    set_left_held(false);
                    pointer.buttons.set((down, up + 1));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_counts_are_cleared_when_read() {
        let state = PointerState::default();
        state.buttons.set((2, 1));
        assert_eq!(state.take_buttons(), (2, 1));
        assert_eq!(state.take_buttons(), (0, 0));
    }
}
