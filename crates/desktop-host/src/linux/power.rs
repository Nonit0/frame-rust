//! Battery, power-saver and lock-screen state, followed on background threads so that a slow
//! D-Bus service can never stall rendering.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator, connection};
use zbus::message::{Flags, Message, Type};

/// How often the battery is read. Plugging a charger in shows up within this time.
const POWER_INTERVAL: Duration = Duration::from_secs(5);
/// Longest wait for a D-Bus answer.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// Lock-screen services, by bus name, object path and interface. All of them offer `GetActive`
/// and emit `ActiveChanged(b)`.
const LOCKERS: [(&str, &str); 5] = [
    ("org.cinnamon.ScreenSaver", "/org/cinnamon/ScreenSaver"),
    ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver"),
    ("org.mate.ScreenSaver", "/org/mate/ScreenSaver"),
    ("org.xfce.ScreenSaver", "/org/xfce/ScreenSaver"),
    // Plasma and others.
    ("org.freedesktop.ScreenSaver", "/ScreenSaver"),
];

#[derive(Debug, Default)]
struct Shared {
    locked: AtomicBool,
    on_battery: AtomicBool,
    battery_saver: AtomicBool,
}

/// Follows battery and lock state until dropped.
pub(crate) struct PowerMonitor {
    shared: Arc<Shared>,
    session: Option<Connection>,
    /// Dropping it ends the battery thread at once.
    _stop_battery: mpsc::Sender<()>,
}

impl PowerMonitor {
    /// Starts following. A missing session bus only disables lock detection.
    pub(crate) fn start() -> Self {
        let shared = Arc::new(Shared::default());
        let (stop, stopped) = mpsc::channel::<()>();
        let battery = Arc::clone(&shared);
        spawn("frame-power", move || {
            loop {
                let on_battery = on_battery_power(Path::new("/sys/class/power_supply"));
                battery.on_battery.store(on_battery, Ordering::Relaxed);
                battery
                    .battery_saver
                    .store(on_battery && power_saver_profile(), Ordering::Relaxed);
                if stopped.recv_timeout(POWER_INTERVAL) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });
        let session = connection::Builder::session()
            .and_then(|builder| builder.method_timeout(CALL_TIMEOUT).build())
            .inspect_err(|err| {
                tracing::warn!(error = %err, "no session bus: lock-screen pause is off");
            })
            .ok();
        if let Some(conn) = session.clone() {
            let lock = Arc::clone(&shared);
            spawn("frame-lock", move || follow_lock(&conn, &lock.locked));
        }
        Self {
            shared,
            session,
            _stop_battery: stop,
        }
    }

    /// Whether the screen is locked.
    pub(crate) fn locked(&self) -> bool {
        self.shared.locked.load(Ordering::Relaxed)
    }

    /// Whether the computer runs on its battery.
    pub(crate) fn on_battery(&self) -> bool {
        self.shared.on_battery.load(Ordering::Relaxed)
    }

    /// Whether the power-saver profile is active while on battery.
    pub(crate) fn battery_saver(&self) -> bool {
        self.shared.battery_saver.load(Ordering::Relaxed)
    }
}

impl Drop for PowerMonitor {
    /// Closing the bus connection ends the lock thread's message loop.
    fn drop(&mut self) {
        if let Some(conn) = self.session.take() {
            let _ = conn.close();
        }
    }
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) {
    if let Err(err) = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
    {
        tracing::warn!(thread = name, error = %err, "could not start a power monitor thread");
    }
}

/// Returns `true` when a battery is discharging and no charger reports power.
fn on_battery_power(supplies: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(supplies) else {
        return false;
    };
    let mut discharging = false;
    for entry in entries.flatten() {
        let read = |file: &str| {
            std::fs::read_to_string(entry.path().join(file))
                .map(|text| text.trim().to_owned())
                .unwrap_or_default()
        };
        // Batteries of mice and headsets are `Device` scoped and say nothing about the computer.
        if read("scope") == "Device" {
            continue;
        }
        match read("type").as_str() {
            "Mains" | "USB" if read("online") == "1" => return false,
            "Battery" if read("status") == "Discharging" => discharging = true,
            _ => {}
        }
    }
    discharging
}

/// Asks power-profiles-daemon whether the power-saver profile is selected.
fn power_saver_profile() -> bool {
    let query = || -> zbus::Result<bool> {
        let conn = connection::Builder::system()?
            .method_timeout(CALL_TIMEOUT)
            .build()?;
        let reply = conn.call_method(
            Some("net.hadess.PowerProfiles"),
            "/net/hadess/PowerProfiles",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("net.hadess.PowerProfiles", "ActiveProfile"),
        )?;
        let value: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
        Ok(<&str>::try_from(&value)? == "power-saver")
    };
    query().unwrap_or(false)
}

/// Asks whether one lock service is active, without starting it when it is not running.
fn locker_active(conn: &Connection, name: &str, path: &str) -> zbus::Result<bool> {
    let message = Message::method_call(path, "GetActive")?
        .destination(name)?
        .interface(name)?
        .with_flags(Flags::NoAutoStart)?
        .build(&())?;
    let serial = message.primary_header().serial_num();
    let replies = MessageIterator::from(conn);
    conn.send(&message)?;
    for reply in replies {
        let reply = reply?;
        if reply.header().reply_serial() == Some(serial) {
            return match reply.message_type() {
                Type::MethodReturn => reply.body().deserialize(),
                _ => Ok(false),
            };
        }
    }
    Ok(false)
}

/// Keeps `locked` current until the connection closes.
fn follow_lock(conn: &Connection, locked: &AtomicBool) {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .member("ActiveChanged")
        .map(|rule| rule.build());
    // Subscribe before asking for the current state, so no change is lost in between.
    let signals = match rule.and_then(|rule| MessageIterator::for_match_rule(rule, conn, Some(16)))
    {
        Ok(signals) => signals,
        Err(err) => {
            tracing::warn!(error = %err, "cannot follow the lock screen");
            return;
        }
    };
    for (name, path) in LOCKERS {
        if locker_active(conn, name, path).unwrap_or(false) {
            locked.store(true, Ordering::Relaxed);
        }
    }
    for signal in signals {
        let Ok(signal) = signal else { return };
        let known = signal
            .header()
            .interface()
            .is_some_and(|interface| LOCKERS.iter().any(|(name, _)| interface.as_str() == *name));
        if known && let Ok(active) = signal.body().deserialize::<bool>() {
            locked.store(active, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a fake `/sys/class/power_supply` and evaluates it.
    fn on_battery(name: &str, supplies: &[(&str, &[(&str, &str)])]) -> bool {
        let root = std::env::temp_dir().join(format!("frame-power-{name}-{}", std::process::id()));
        for (supply, files) in supplies {
            let dir = root.join(supply);
            std::fs::create_dir_all(&dir).expect("create supply");
            for (file, text) in *files {
                std::fs::write(dir.join(file), format!("{text}\n")).expect("write supply");
            }
        }
        let result = on_battery_power(&root);
        std::fs::remove_dir_all(&root).expect("remove supplies");
        result
    }

    #[test]
    fn discharging_without_a_charger_is_battery_power() {
        let battery: &[(&str, &str)] = &[("type", "Battery"), ("status", "Discharging")];
        assert!(on_battery(
            "unplugged",
            &[
                ("BAT0", battery),
                ("AC", &[("type", "Mains"), ("online", "0")])
            ]
        ));
        assert!(!on_battery(
            "plugged",
            &[
                ("BAT0", battery),
                ("AC", &[("type", "Mains"), ("online", "1")])
            ]
        ));
    }

    #[test]
    fn peripheral_batteries_and_desktops_do_not_count() {
        assert!(!on_battery(
            "mouse",
            &[(
                "hidpp_battery_0",
                &[
                    ("type", "Battery"),
                    ("status", "Discharging"),
                    ("scope", "Device")
                ]
            )]
        ));
        assert!(!on_battery_power(Path::new("/nonexistent/power_supply")));
    }
}
