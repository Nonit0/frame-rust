//! GNOME Shell backend: the D-Bus client of the `frame-rust` Shell extension.
//!
//! The extension owns `io.github.frame_rust.Wallpaper` on the session bus. It places the
//! wallpaper windows and reports the global cursor, which a Wayland client cannot read itself.
//! [`connect_gnome_backend`] verifies that the extension is present with a matching protocol
//! version, then calls `Register()` so the extension adopts only windows of this process and
//! sends `CursorMoved` / `MonitorsChanged` to it alone (unicast to this connection's unique
//! name). All of that happens before any window is mapped (an unadopted window would show up as
//! a normal application window). The same connection stays open for the backend's lifetime,
//! because the registration is tied to it; a background thread keeps the latest cursor report.
//!
//! The registration lives only as long as the extension instance. A second thread watches the
//! bus name's owner: when the extension comes back (disabled and enabled again, or the shell
//! restarted) it checks `Version` and calls `Register()` again, so the extension re-adopts the
//! windows that are already mapped; when it goes away the loss is logged once.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use zbus::blocking::fdo::DBusProxy;
use zbus::blocking::{Connection, Proxy};
use zbus::names::BusName;

use super::backend::{BackendKind, BackendMonitor, LogicalRect, ShellBackend};
use super::windows::{WindowReport, parse_report};
use crate::{CursorSnapshot, DesktopHostError, MonitorInfo, Result};

/// Well-known bus name owned by the extension.
const BUS_NAME: &str = "io.github.frame_rust.Wallpaper";
/// Object path of the extension's service object.
const OBJECT_PATH: &str = "/io/github/frame_rust/Wallpaper";
/// Interface carrying `Version`, `Register`, `GetMonitors`, `CursorMoved`, `WindowsChanged`
/// and `MonitorsChanged`.
const INTERFACE: &str = "io.github.frame_rust.Wallpaper1";
/// Oldest protocol version this client accepts; version 2 added `WindowsChanged`.
const MIN_PROTOCOL_VERSION: u32 = 1;
/// Newest protocol version this client speaks.
const PROTOCOL_VERSION: u32 = 2;

/// A monitor's physical description paired with its logical stage rectangle.
///
/// The slice handed to [`cursor_snapshot_from_signal`] must be in the extension's monitor
/// order, because `CursorMoved` identifies the monitor by index.
#[derive(Debug, Clone)]
pub(crate) struct StageMonitor {
    /// Physical-pixel monitor description, as used by the renderer.
    pub info: MonitorInfo,
    /// The same monitor in logical stage coordinates.
    pub logical: LogicalRect,
}

/// `GetMonitors` row: connector, logical x, y, width, height, scale, primary.
type RawMonitor = (String, i32, i32, i32, i32, f64, bool);

/// Converts the `GetMonitors` reply into the backend-neutral layout, keeping the order.
fn parse_layout(raw: Vec<RawMonitor>) -> Vec<BackendMonitor> {
    raw.into_iter()
        .map(
            |(connector, x, y, width, height, _scale, primary)| BackendMonitor {
                connector,
                logical: LogicalRect {
                    x,
                    y,
                    width,
                    height,
                },
                primary,
            },
        )
        .collect()
}

/// Pairs each layout entry (in the extension's order) with the enumerated monitor of the same
/// connector. Entries with no matching monitor become `None`, never shifting later indices,
/// because `CursorMoved` identifies monitors by position.
#[must_use]
pub(crate) fn stage_monitors(
    layout: &[BackendMonitor],
    monitors: &[MonitorInfo],
) -> Vec<Option<StageMonitor>> {
    layout
        .iter()
        .map(|entry| {
            monitors
                .iter()
                .find(|monitor| monitor.device_name == entry.connector)
                .map(|info| StageMonitor {
                    info: info.clone(),
                    logical: entry.logical,
                })
        })
        .collect()
}

/// Marks the primary monitor from the extension's flag when `layout` names any of `monitors`;
/// otherwise leaves the enumeration's default (first output) alone.
pub(crate) fn apply_primary(monitors: &mut [MonitorInfo], layout: &[BackendMonitor]) {
    let known = |monitor: &MonitorInfo| layout.iter().any(|e| e.connector == monitor.device_name);
    if !monitors.iter().any(known) {
        return;
    }
    for monitor in monitors {
        monitor.is_primary = layout
            .iter()
            .any(|e| e.primary && e.connector == monitor.device_name);
    }
}

/// Converts a `CursorMoved(x, y, monitor_index)` report into a [`CursorSnapshot`].
///
/// Origins scaled per output overlap under mixed scales, so this never searches by containment:
/// the signal's monitor index selects the monitor. `normalized_xy` is the logical position inside
/// that monitor's logical rectangle, clamped to `[0, 1]`; `local_px` scales it to the monitor's
/// physical size; `screen_xy` is the raw stage position. `over_desktop` is always `true`: the
/// extension reports motion only, so occlusion is unknown. Returns `None` for an index outside
/// `monitors` or for a layout entry that matched no enumerated monitor.
#[must_use]
pub(crate) fn cursor_snapshot_from_signal(
    x: i32,
    y: i32,
    monitor_index: i32,
    monitors: &[Option<StageMonitor>],
) -> Option<CursorSnapshot> {
    let monitor = monitors
        .get(usize::try_from(monitor_index).ok()?)?
        .as_ref()?;
    let logical = monitor.logical;
    let axis = |position: i32, origin: i32, extent: i32| {
        (((position - origin) as f32) / extent.max(1) as f32).clamp(0.0, 1.0)
    };
    let normalized = (
        axis(x, logical.x, logical.width),
        axis(y, logical.y, logical.height),
    );
    let local = |norm: f32, physical: u32| {
        let last = physical.saturating_sub(1) as f32;
        (norm * physical as f32).round().min(last) as i32
    };
    Some(CursorSnapshot {
        monitor_device: monitor.info.device_name.clone(),
        screen_xy: (x, y),
        local_px: (
            local(normalized.0, monitor.info.bounds.width()),
            local(normalized.1, monitor.info.bounds.height()),
        ),
        normalized_xy: normalized,
        over_desktop: true,
    })
}

/// Latest `(x, y, monitor_index)` written by the signal thread.
type CursorSlot = Arc<Mutex<Option<(i32, i32, i32)>>>;

/// Latest window report, `None` until the extension sent one.
type WindowsSlot = Arc<Mutex<Option<Vec<WindowReport>>>>;

/// Client of the GNOME Shell extension; see the module docs.
///
/// Dropping it closes the bus connection, which ends the signal thread, and joins that thread.
pub(crate) struct GnomeShellBackend {
    cursor: CursorSlot,
    windows: WindowsSlot,
    layout_changed: Arc<AtomicBool>,
    connection: Connection,
    proxy: Proxy<'static>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    owner_watch: Option<JoinHandle<()>>,
}

impl ShellBackend for GnomeShellBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::GnomeShell
    }

    fn monitor_layout(&self) -> Result<Vec<BackendMonitor>> {
        let raw: Vec<RawMonitor> = self
            .proxy
            .call("GetMonitors", &())
            .map_err(|err| DesktopHostError::Wayland(format!("GetMonitors failed: {err}")))?;
        Ok(parse_layout(raw))
    }

    fn take_layout_changed(&self) -> bool {
        self.layout_changed.swap(false, Ordering::AcqRel)
    }

    fn latest_cursor(&self) -> Option<(i32, i32, i32)> {
        *self.cursor.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn windows(&self) -> Option<Vec<WindowReport>> {
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for GnomeShellBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Err(err) = self.connection.clone().close() {
            tracing::warn!(error = %err, "closing the GNOME extension D-Bus connection failed");
        }
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::warn!("the GNOME cursor signal thread panicked");
        }
        if let Some(watch) = self.owner_watch.take()
            && watch.join().is_err()
        {
            tracing::warn!("the GNOME extension owner watch thread panicked");
        }
    }
}

/// What the owner watch does after the extension's bus name changed hands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerAction {
    /// Nothing changed that matters (the name stayed unowned).
    Ignore,
    /// The extension went away: log it, once per outage.
    WarnGone,
    /// A (new) owner appeared: check the version and call `Register()` again.
    Reregister,
}

/// Tracks whether the extension currently owns its bus name.
#[derive(Debug, Clone, Copy)]
struct OwnerTracker {
    present: bool,
}

impl OwnerTracker {
    /// Starts in the given state (the name had an owner when the backend connected).
    const fn new(present: bool) -> Self {
        Self { present }
    }

    /// Feeds one owner notification (`owned` = the name has an owner now) and returns the action.
    ///
    /// A new owner always asks for a re-registration, also when it directly replaced the previous
    /// one (zbus coalesces a quick disable/enable into a single "owned" update).
    fn observe(&mut self, owned: bool) -> OwnerAction {
        match (self.present, owned) {
            (_, true) => {
                self.present = true;
                OwnerAction::Reregister
            }
            (true, false) => {
                self.present = false;
                OwnerAction::WarnGone
            }
            (false, false) => OwnerAction::Ignore,
        }
    }
}

/// Checks the protocol version of the current owner and calls `Register()` on `connection`.
///
/// Uses a fresh proxy, so no cached `Version` of a previous owner is trusted.
fn register_with_extension(connection: &Connection) -> std::result::Result<(), String> {
    let proxy =
        Proxy::new(connection, BUS_NAME, OBJECT_PATH, INTERFACE).map_err(|err| err.to_string())?;
    let version: u32 = proxy
        .get_property("Version")
        .map_err(|err| err.to_string())?;
    if !(MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&version) {
        return Err(format!(
            "extension protocol version {version}, expected {PROTOCOL_VERSION}"
        ));
    }
    proxy
        .call::<_, _, ()>("Register", &())
        .map_err(|err| err.to_string())
}

/// Logs why the extension could not be reached and returns the user-facing error.
fn missing(reason: &dyn std::fmt::Display) -> DesktopHostError {
    tracing::warn!(reason = %reason, "GNOME Shell extension is unavailable");
    DesktopHostError::GnomeExtensionMissing
}

/// Connects to the extension on the session bus.
///
/// Checks that [`BUS_NAME`] has an owner and that its `Version` property is supported, subscribes to
/// the extension's signals, then calls `Register()` on the same connection (subscribing first, so
/// no early unicast report is lost) and starts the thread that stores the latest cursor report.
///
/// # Errors
///
/// [`DesktopHostError::GnomeExtensionMissing`] when the session bus is unreachable, the name has
/// no owner, `Version` is not supported, or `Register()` fails.
pub(crate) fn connect_gnome_backend() -> Result<GnomeShellBackend> {
    let connection = Connection::session().map_err(|err| missing(&err))?;
    let bus_name = BusName::try_from(BUS_NAME).map_err(|err| missing(&err))?;
    let dbus = DBusProxy::new(&connection).map_err(|err| missing(&err))?;
    if !dbus.name_has_owner(bus_name).map_err(|err| missing(&err))? {
        return Err(missing(&format!(
            "{BUS_NAME} has no owner on the session bus"
        )));
    }
    let proxy =
        Proxy::new(&connection, BUS_NAME, OBJECT_PATH, INTERFACE).map_err(|err| missing(&err))?;
    let version: u32 = proxy.get_property("Version").map_err(|err| missing(&err))?;
    if !(MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&version) {
        return Err(missing(&format!(
            "extension protocol version {version}, expected {PROTOCOL_VERSION}"
        )));
    }
    let signals = proxy.receive_all_signals().map_err(|err| missing(&err))?;
    proxy
        .call::<_, _, ()>("Register", &())
        .map_err(|err| missing(&err))?;
    let owner_changes = proxy.receive_owner_changed().map_err(|err| missing(&err))?;
    let layout_changed = Arc::new(AtomicBool::new(false));

    let cursor: CursorSlot = Arc::new(Mutex::new(None));
    let windows: WindowsSlot = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let cursor = Arc::clone(&cursor);
        let windows = Arc::clone(&windows);
        let layout_changed = Arc::clone(&layout_changed);
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("frame-gnome-cursor".to_owned())
            .spawn(move || {
                for message in signals {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let header = message.header();
                    match header.member().map(|member| member.as_str()) {
                        Some("CursorMoved") => {
                            match message.body().deserialize::<(i32, i32, i32)>() {
                                Ok(report) => {
                                    *cursor.lock().unwrap_or_else(PoisonError::into_inner) =
                                        Some(report);
                                }
                                Err(err) => tracing::warn!(
                                    error = %err,
                                    "ignoring a malformed CursorMoved signal"
                                ),
                            }
                        }
                        Some("WindowsChanged") => {
                            if let Ok(text) = message.body().deserialize::<String>() {
                                *windows.lock().unwrap_or_else(PoisonError::into_inner) =
                                    Some(parse_report(&text));
                            }
                        }
                        Some("MonitorsChanged") => layout_changed.store(true, Ordering::Release),
                        _ => {}
                    }
                }
            })
            .map_err(|err| missing(&err))?
    };
    let owner_watch = {
        let connection = connection.clone();
        let layout_changed = Arc::clone(&layout_changed);
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("frame-gnome-owner".to_owned())
            .spawn(move || {
                let mut tracker = OwnerTracker::new(true);
                for owner in owner_changes {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    match tracker.observe(owner.is_some()) {
                        OwnerAction::Ignore => {}
                        OwnerAction::WarnGone => tracing::warn!(
                            "the GNOME Shell extension left the bus; wallpaper windows show as \
                             normal windows until it returns"
                        ),
                        OwnerAction::Reregister => match register_with_extension(&connection) {
                            Ok(()) => {
                                tracing::info!("registered again with the GNOME Shell extension");
                                // The layout may have changed while the extension was away.
                                layout_changed.store(true, Ordering::Release);
                            }
                            Err(err) => tracing::warn!(
                                error = %err,
                                "registering again with the GNOME Shell extension failed"
                            ),
                        },
                    }
                }
            })
            .map_err(|err| missing(&err))?
    };
    Ok(GnomeShellBackend {
        cursor,
        windows,
        layout_changed,
        connection,
        proxy,
        stop,
        worker: Some(worker),
        owner_watch: Some(owner_watch),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PixelRect;

    fn stage_monitor(
        name: &str,
        logical: (i32, i32, i32, i32),
        physical: (i32, i32, i32, i32),
    ) -> Option<StageMonitor> {
        let bounds = PixelRect::new(physical.0, physical.1, physical.2, physical.3);
        Some(StageMonitor {
            info: MonitorInfo {
                device_name: name.to_owned(),
                handle: 0,
                bounds,
                work_area: bounds,
                dpi_x: 96,
                dpi_y: 96,
                is_primary: false,
            },
            logical: LogicalRect {
                x: logical.0,
                y: logical.1,
                width: logical.2,
                height: logical.3,
            },
        })
    }

    #[test]
    fn owner_tracker_asks_for_registration_when_the_extension_returns() {
        let mut tracker = OwnerTracker::new(true);
        assert_eq!(tracker.observe(false), OwnerAction::WarnGone);
        assert_eq!(tracker.observe(true), OwnerAction::Reregister);
    }

    #[test]
    fn owner_tracker_warns_once_per_outage() {
        let mut tracker = OwnerTracker::new(true);
        assert_eq!(tracker.observe(false), OwnerAction::WarnGone);
        assert_eq!(tracker.observe(false), OwnerAction::Ignore);
        assert_eq!(tracker.observe(true), OwnerAction::Reregister);
        assert_eq!(tracker.observe(false), OwnerAction::WarnGone);
    }

    #[test]
    fn owner_tracker_reregisters_when_the_owner_is_replaced_directly() {
        let mut tracker = OwnerTracker::new(true);
        assert_eq!(tracker.observe(true), OwnerAction::Reregister);
    }

    #[test]
    fn owner_tracker_started_without_owner_ignores_a_missing_owner() {
        let mut tracker = OwnerTracker::new(false);
        assert_eq!(tracker.observe(false), OwnerAction::Ignore);
        assert_eq!(tracker.observe(true), OwnerAction::Reregister);
    }

    #[test]
    fn centre_of_a_single_monitor_is_half_half() {
        let monitors = [stage_monitor(
            "Meta-0",
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1080),
        )];
        let snapshot = cursor_snapshot_from_signal(960, 540, 0, &monitors).expect("snapshot");
        assert_eq!(snapshot.normalized_xy, (0.5, 0.5));
        assert_eq!(snapshot.local_px, (960, 540));
        assert_eq!(snapshot.screen_xy, (960, 540));
        assert_eq!(snapshot.monitor_device, "Meta-0");
        assert!(snapshot.over_desktop);
    }

    #[test]
    fn mixed_scale_layout_uses_the_signal_monitor_index() {
        // Monitor 0: 2x, logical 960x540 at the origin (physical 1920x1080).
        // Monitor 1: 1x, logical 1920x1080 at x=960 (physical origin 1920 = 960 * 2).
        let monitors = [
            stage_monitor("Meta-0", (0, 0, 960, 540), (0, 0, 1920, 1080)),
            stage_monitor("Meta-1", (960, 0, 1920, 1080), (1920, 0, 3840, 1080)),
        ];
        // Physical-origin containment would claim (1920, 540) for monitor 0's neighbour only by
        // accident; the index decides: logical (1920, 540) is the centre of monitor 1.
        let snapshot = cursor_snapshot_from_signal(1920, 540, 1, &monitors).expect("snapshot");
        assert_eq!(snapshot.monitor_device, "Meta-1");
        assert_eq!(snapshot.normalized_xy, (0.5, 0.5));
        assert_eq!(snapshot.local_px, (960, 540));
        assert_eq!(snapshot.screen_xy, (1920, 540));
        // The 2x monitor: logical (480, 270) is its centre, local pixels use the physical size.
        let snapshot = cursor_snapshot_from_signal(480, 270, 0, &monitors).expect("snapshot");
        assert_eq!(snapshot.normalized_xy, (0.5, 0.5));
        assert_eq!(snapshot.local_px, (960, 540));
    }

    #[test]
    fn positions_outside_the_monitor_are_clamped() {
        let monitors = [stage_monitor(
            "Meta-0",
            (100, 50, 200, 100),
            (100, 50, 300, 150),
        )];
        let snapshot = cursor_snapshot_from_signal(10_000, -10, 0, &monitors).expect("snapshot");
        assert_eq!(snapshot.normalized_xy, (1.0, 0.0));
        assert_eq!(snapshot.local_px, (199, 0));
    }

    fn monitor_info(name: &str, primary: bool) -> MonitorInfo {
        let bounds = PixelRect::new(0, 0, 1920, 1080);
        MonitorInfo {
            device_name: name.to_owned(),
            handle: 0,
            bounds,
            work_area: bounds,
            dpi_x: 96,
            dpi_y: 96,
            is_primary: primary,
        }
    }

    fn layout_entry(connector: &str, x: i32, primary: bool) -> BackendMonitor {
        BackendMonitor {
            connector: connector.to_owned(),
            logical: LogicalRect {
                x,
                y: 0,
                width: 1920,
                height: 1080,
            },
            primary,
        }
    }

    #[test]
    fn get_monitors_reply_keeps_the_extension_order() {
        let layout = parse_layout(vec![
            ("DP-2".to_owned(), 1920, 0, 1280, 720, 1.5, false),
            ("DP-1".to_owned(), 0, 0, 1920, 1080, 1.0, true),
        ]);
        assert_eq!(layout.len(), 2);
        assert_eq!(layout[0].connector, "DP-2");
        assert_eq!(layout[0].logical.x, 1920);
        assert_eq!(layout[0].logical.width, 1280);
        assert!(!layout[0].primary);
        assert!(layout[1].primary);
    }

    #[test]
    fn stage_list_follows_the_layout_order_and_keeps_unknown_slots() {
        let layout = [
            layout_entry("DP-2", 1920, false),
            layout_entry("Unknown-9", 3840, false),
            layout_entry("DP-1", 0, true),
        ];
        let monitors = [monitor_info("DP-1", true), monitor_info("DP-2", false)];
        let stage = stage_monitors(&layout, &monitors);
        assert_eq!(stage.len(), 3);
        assert_eq!(
            stage[0].as_ref().map(|m| m.info.device_name.as_str()),
            Some("DP-2")
        );
        assert!(stage[1].is_none());
        assert_eq!(stage[2].as_ref().map(|m| m.logical.x), Some(0));
        // The unmatched slot keeps index 2 pointing at DP-1.
        let snapshot = cursor_snapshot_from_signal(960, 540, 2, &stage).expect("snapshot");
        assert_eq!(snapshot.monitor_device, "DP-1");
        assert!(cursor_snapshot_from_signal(0, 0, 1, &stage).is_none());
    }

    #[test]
    fn extension_primary_flag_overrides_the_first_output_default() {
        let mut monitors = [monitor_info("DP-1", true), monitor_info("DP-2", false)];
        apply_primary(
            &mut monitors,
            &[
                layout_entry("DP-1", 0, false),
                layout_entry("DP-2", 1920, true),
            ],
        );
        assert!(!monitors[0].is_primary);
        assert!(monitors[1].is_primary);
    }

    #[test]
    fn primary_is_untouched_when_the_layout_matches_nothing() {
        let mut monitors = [monitor_info("DP-1", true)];
        apply_primary(&mut monitors, &[layout_entry("Other", 0, true)]);
        assert!(monitors[0].is_primary);
        apply_primary(&mut monitors, &[]);
        assert!(monitors[0].is_primary);
    }

    #[test]
    fn out_of_range_monitor_index_gives_none() {
        let monitors = [stage_monitor(
            "Meta-0",
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1080),
        )];
        assert!(cursor_snapshot_from_signal(0, 0, 1, &monitors).is_none());
        assert!(cursor_snapshot_from_signal(0, 0, -1, &monitors).is_none());
        assert!(cursor_snapshot_from_signal(0, 0, 0, &[]).is_none());
    }

    /// Manual check, run by `linux/scripts/run-dbus-tests.sh` inside a private
    /// `dbus-run-session` bus with no service: the name has no owner.
    #[test]
    #[ignore = "needs a private D-Bus session without the extension (see linux/scripts/run-dbus-tests.sh)"]
    fn missing_extension_is_reported_on_a_private_bus() {
        assert!(matches!(
            connect_gnome_backend(),
            Err(DesktopHostError::GnomeExtensionMissing)
        ));
    }

    /// Manual check against a mock service on a private bus that owns the name, reports
    /// `Version = 1`, accepts `Register()` and then emits `CursorMoved(1920, 540, 1)` repeatedly,
    /// unicast to the registered sender only.
    #[test]
    #[ignore = "needs a private D-Bus session with the mock service (see linux/scripts/run-dbus-tests.sh)"]
    fn receives_cursor_reports_from_the_service() {
        let backend = crate::linux::backend::create_backend(BackendKind::GnomeShell)
            .expect("connect to the mock service");
        assert_eq!(backend.kind(), BackendKind::GnomeShell);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while backend.latest_cursor().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(backend.latest_cursor(), Some((1920, 540, 1)));
        let started = std::time::Instant::now();
        drop(backend);
        let elapsed = started.elapsed();
        println!("drop took {elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(2), "drop hung");
    }

    /// Manual check: the mock refuses `Register()`, so the client must report the extension as
    /// unusable.
    #[test]
    #[ignore = "needs a private D-Bus session with a mock that refuses Register (see linux/scripts/run-dbus-tests.sh)"]
    fn register_failure_is_reported() {
        assert!(matches!(
            connect_gnome_backend(),
            Err(DesktopHostError::GnomeExtensionMissing)
        ));
    }

    /// Manual check: the mock reports `Version = 2`, so the client must refuse it.
    #[test]
    #[ignore = "needs a private D-Bus session with a version-2 mock service (see linux/scripts/run-dbus-tests.sh)"]
    fn wrong_protocol_version_is_rejected() {
        assert!(matches!(
            connect_gnome_backend(),
            Err(DesktopHostError::GnomeExtensionMissing)
        ));
    }
}
