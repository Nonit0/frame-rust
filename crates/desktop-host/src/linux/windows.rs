//! Which windows cover the wallpaper on Wayland, for automatic pause and application rules.
//!
//! No Wayland protocol gives this to every client, so there are three sources: the
//! `wlr-foreign-toplevel-management` protocol (Sway, Hyprland, labwc, Wayfire, ...; `toplevels.rs`),
//! a KWin script (`kwin.rs`) and the GNOME Shell extension (`gnome.rs`). The last two send the text
//! that [`parse_report`] reads.

use crate::{MonitorInfo, PauseSignals, PixelRect};

/// Where a window is, as its source knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    /// Middle of the window in logical coordinates.
    Logical(i32, i32),
    /// Handles of the monitors showing the window.
    Monitors(Vec<isize>),
}

/// One window that is visible and either active or covering its monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowReport {
    pub active: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub place: Place,
    /// Lowercase executable name, or the last part of the application id.
    pub program: Option<String>,
}

/// Reads a report: one `<flags>\t<x>\t<y>\t<pid>\t<application id>` line per window, where the flags
/// are `a` (active), `m` (maximized) and `f` (full screen). Malformed lines are skipped.
pub(crate) fn parse_report(text: &str) -> Vec<WindowReport> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let flags = fields.next()?;
            let x = fields.next()?.parse().ok()?;
            let y = fields.next()?.parse().ok()?;
            let pid: i32 = fields.next()?.parse().ok()?;
            let app_id = fields.next().unwrap_or_default();
            Some(WindowReport {
                active: flags.contains('a'),
                maximized: flags.contains('m'),
                fullscreen: flags.contains('f'),
                place: Place::Logical(x, y),
                program: program_of_pid(pid).or_else(|| program_of_app_id(app_id)),
            })
        })
        .collect()
}

fn program_of_pid(pid: i32) -> Option<String> {
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let name = path.file_name()?.to_str()?;
    Some(name.trim_end_matches(" (deleted)").to_ascii_lowercase())
}

/// `org.mozilla.firefox` is the program `firefox` for application rules.
pub(crate) fn program_of_app_id(app_id: &str) -> Option<String> {
    let name = app_id.rsplit('.').next()?.to_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

/// Rectangle of `monitor` in logical coordinates.
fn logical_bounds(monitor: &MonitorInfo) -> PixelRect {
    let dpi = f64::from(monitor.dpi_x.max(1));
    let scale =
        |value: i32| (f64::from(value) * f64::from(crate::DEFAULT_DPI) / dpi).round() as i32;
    let bounds = monitor.bounds;
    PixelRect::new(
        scale(bounds.left),
        scale(bounds.top),
        scale(bounds.right),
        scale(bounds.bottom),
    )
}

fn monitors_of<'a>(
    place: &'a Place,
    monitors: &'a [MonitorInfo],
) -> impl Iterator<Item = &'a MonitorInfo> {
    monitors.iter().filter(move |monitor| match place {
        Place::Logical(x, y) => logical_bounds(monitor).contains_point(*x, *y),
        Place::Monitors(handles) => handles.contains(&monitor.handle),
    })
}

/// Turns the window list into the signals the pause policy evaluates.
pub(crate) fn pause_signals(windows: &[WindowReport], monitors: &[MonitorInfo]) -> PauseSignals {
    let mut signals = PauseSignals {
        session_locked: false,
        battery_saver_active: false,
        on_battery_power: false,
        exclusive_fullscreen: false,
        foreground_window: None,
        foreground_exe: None,
        maximized_monitors: Vec::new(),
    };
    for window in windows {
        if window.active {
            signals.foreground_exe.clone_from(&window.program);
            signals.foreground_window = monitors_of(&window.place, monitors).next().map(|m| {
                let rect = if window.fullscreen {
                    m.bounds
                } else {
                    PixelRect::new(0, 0, 0, 0)
                };
                (m.handle, rect)
            });
        }
        if window.maximized || window.fullscreen {
            for monitor in monitors_of(&window.place, monitors) {
                if !signals.maximized_monitors.contains(&monitor.handle) {
                    signals.maximized_monitors.push(monitor.handle);
                }
            }
        }
    }
    signals
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PausePolicy, PauseReason, evaluate_pause_states};

    fn monitor(name: &str, handle: isize, left: i32, dpi: u32) -> MonitorInfo {
        let bounds = PixelRect::new(left, 0, left + 1920, 1080);
        MonitorInfo {
            device_name: name.into(),
            handle,
            bounds,
            work_area: bounds,
            dpi_x: dpi,
            dpi_y: dpi,
            is_primary: left == 0,
        }
    }

    #[test]
    fn reports_are_parsed_and_bad_lines_skipped() {
        let windows =
            parse_report("am\t10\t20\t-1\torg.mozilla.firefox\nnonsense\nf\t5\t6\t-1\t\n");
        assert_eq!(windows.len(), 2);
        assert!(windows[0].active && windows[0].maximized && !windows[0].fullscreen);
        assert_eq!(windows[0].program.as_deref(), Some("firefox"));
        assert_eq!(windows[1].place, Place::Logical(5, 6));
        assert_eq!(windows[1].program, None);
    }

    #[test]
    fn a_maximized_window_pauses_only_its_monitor() {
        // Both at 200%: the second one starts at the logical position 960.
        let monitors = [monitor("A", 1, 0, 192), monitor("B", 2, 1920, 192)];
        let signals = pause_signals(&parse_report("m\t1200\t300\t-1\tx"), &monitors);
        assert_eq!(signals.maximized_monitors, [2]);
        let states = evaluate_pause_states(&monitors, &signals, &PausePolicy::default());
        assert_eq!(states[0].1, PauseReason::Active);
        assert_eq!(states[1].1, PauseReason::MaximizedWindow);
    }

    #[test]
    fn a_full_screen_window_pauses_with_only_that_rule_enabled() {
        let monitors = [monitor("A", 7, 0, 96)];
        let windows = [WindowReport {
            active: true,
            maximized: false,
            fullscreen: true,
            place: Place::Monitors(vec![7]),
            program: Some("mpv".into()),
        }];
        let signals = pause_signals(&windows, &monitors);
        let policy = PausePolicy {
            pause_on_maximized: false,
            ..PausePolicy::default()
        };
        let states = evaluate_pause_states(&monitors, &signals, &policy);
        assert_eq!(states[0].1, PauseReason::BorderlessFullscreen);
        assert_eq!(signals.foreground_exe.as_deref(), Some("mpv"));
    }
}
