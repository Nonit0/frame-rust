//! Media session monitor over MPRIS, the D-Bus interface of Linux media players.
//!
//! <https://specifications.freedesktop.org/mpris-spec/latest/>

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, connection, fdo::DBusProxy};
use zbus::zvariant::{OwnedValue, Value};

use super::Worker;
use crate::media::{
    MediaMetadataSnapshot, MediaPlaybackState, MediaSourceFilter, MediaTransportCommand,
};

const BUS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// Players that stop answering must not hold up the others for long.
const CALL_TIMEOUT: Duration = Duration::from_millis(1500);
const POLL_PLAYING: Duration = Duration::from_millis(500);
const POLL_IDLE: Duration = Duration::from_millis(1000);
/// Largest cover image read from disk.
const MAX_ARTWORK_BYTES: u64 = 4 * 1024 * 1024;
const MAX_QUEUED_COMMANDS: usize = 8;

#[derive(Debug)]
struct Shared {
    /// Bumped when metadata, state or artwork change.
    revision: AtomicU64,
    /// Bumped when the position or duration change.
    timeline_revision: AtomicU64,
    /// Latest snapshot and when its position was read.
    latest: Mutex<(MediaMetadataSnapshot, Instant)>,
    commands: Mutex<VecDeque<MediaTransportCommand>>,
}

/// Follows the active media player.
///
/// Named after its Windows counterpart.
#[derive(Debug)]
pub struct SmtcMediaMonitor {
    worker: Worker,
    shared: Arc<Shared>,
}

impl SmtcMediaMonitor {
    /// Follows any player, without artwork.
    #[must_use]
    pub fn start() -> Self {
        Self::start_with_options(MediaSourceFilter::All, false, false)
    }

    /// Starts the monitor with a source filter, optional artwork and browser exclusion.
    ///
    /// Artwork is only read from local files. Players that publish a web address instead, such
    /// as Spotify, are shown without a cover, because the monitor never uses the network.
    #[must_use]
    pub fn start_with_options(
        source_filter: MediaSourceFilter,
        fetch_artwork: bool,
        exclude_browsers: bool,
    ) -> Self {
        let shared = Arc::new(Shared {
            revision: AtomicU64::new(0),
            timeline_revision: AtomicU64::new(0),
            latest: Mutex::new((MediaMetadataSnapshot::default(), Instant::now())),
            commands: Mutex::new(VecDeque::new()),
        });
        let state = Arc::clone(&shared);
        let worker = Worker::spawn("frame-mpris", move |signal| {
            let mut bus: Option<Connection> = None;
            let mut artwork = Artwork::default();
            while !signal.get().stop {
                if bus.is_none() {
                    bus = connection::Builder::session()
                        .and_then(|builder| builder.method_timeout(CALL_TIMEOUT).build())
                        .map_err(|err| tracing::debug!(error = %err, "no session bus"))
                        .ok();
                }
                let player = bus.as_ref().and_then(|bus| {
                    let names = player_names(bus)
                        .map_err(|err| tracing::debug!(error = %err, "cannot list players"))
                        .ok()?;
                    let players = names
                        .iter()
                        .filter(|name| {
                            source_filter.matches_with_options(app_id(name), exclude_browsers)
                        })
                        .filter_map(|name| Player::read(bus, name));
                    pick_active(players)
                });
                if bus.as_ref().is_some_and(|bus| !is_alive(bus)) {
                    bus = None;
                }
                let commands = std::mem::take(
                    &mut *state
                        .commands
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                );
                if let (Some(bus), Some(player)) = (&bus, &player) {
                    for command in &commands {
                        player.send(bus, *command);
                    }
                }
                let mut snapshot = player.map_or_else(MediaMetadataSnapshot::default, |player| {
                    if fetch_artwork {
                        artwork.update(player.art_url.as_deref());
                    }
                    player.snapshot
                });
                if snapshot.has_track_info() {
                    snapshot.thumbnail_bytes.clone_from(&artwork.bytes);
                } else {
                    artwork.update(None);
                }
                snapshot.thumbnail_rev = artwork.revision;
                let playing = snapshot.state == MediaPlaybackState::Playing;
                state.publish(snapshot);
                // After a command, read the new state soon.
                signal.wait(if !commands.is_empty() {
                    Duration::from_millis(150)
                } else if playing {
                    POLL_PLAYING
                } else {
                    POLL_IDLE
                });
            }
        });
        Self { worker, shared }
    }

    /// Queues a transport command for the active player.
    pub fn send_transport(&self, command: MediaTransportCommand) {
        {
            let mut commands = self
                .shared
                .commands
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if commands.len() < MAX_QUEUED_COMMANDS {
                commands.push_back(command);
            }
        }
        self.worker.signal.update(|control| control.wake = true);
    }

    /// Returns the snapshot when metadata, state or artwork changed since `last_rev`.
    #[must_use]
    pub fn snapshot_if_changed(&self, last_rev: &mut u64) -> Option<MediaMetadataSnapshot> {
        changed(&self.shared.revision, last_rev).then(|| self.latest())
    }

    /// Returns `(position, duration)` in seconds when the timeline changed since `last_rev`.
    #[must_use]
    pub fn timeline_if_changed(&self, last_rev: &mut u64) -> Option<(f64, f64)> {
        changed(&self.shared.timeline_revision, last_rev).then(|| {
            let snapshot = self.latest();
            (snapshot.position_sec, snapshot.duration_sec)
        })
    }

    /// Returns the latest snapshot, with the position advanced while playing.
    #[must_use]
    pub fn latest(&self) -> MediaMetadataSnapshot {
        let (mut snapshot, read_at) = {
            let latest = self
                .shared
                .latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            latest.clone()
        };
        if snapshot.state == MediaPlaybackState::Playing {
            snapshot.position_sec += read_at.elapsed().as_secs_f64();
            if snapshot.duration_sec > 0.0 {
                snapshot.position_sec = snapshot.position_sec.min(snapshot.duration_sec);
            }
        }
        snapshot
    }

    /// Stops the background thread.
    pub fn stop(&mut self) {
        self.worker.stop();
    }
}

fn changed(revision: &AtomicU64, last_rev: &mut u64) -> bool {
    let current = revision.load(Ordering::Acquire);
    std::mem::replace(last_rev, current) != current
}

impl Shared {
    fn publish(&self, snapshot: MediaMetadataSnapshot) {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        let first = self.revision.load(Ordering::Acquire) == 0;
        let metadata = first || snapshot.metadata_or_state_differs(&latest.0);
        let timeline = first
            || snapshot.position_sec != latest.0.position_sec
            || snapshot.duration_sec != latest.0.duration_sec;
        if !metadata && !timeline {
            return;
        }
        *latest = (snapshot, Instant::now());
        drop(latest);
        if metadata {
            self.revision.fetch_add(1, Ordering::Release);
        }
        if timeline {
            self.timeline_revision.fetch_add(1, Ordering::Release);
        }
    }
}

/// Cover image of the current track, reread only when its address changes.
#[derive(Debug, Default)]
struct Artwork {
    url: Option<String>,
    bytes: Option<Arc<[u8]>>,
    revision: u64,
}

impl Artwork {
    fn update(&mut self, url: Option<&str>) {
        if self.url.as_deref() == url {
            return;
        }
        let path = url.and_then(local_path);
        let bytes = path.as_ref().and_then(|path| {
            let mut bytes = Vec::new();
            // Opening a FIFO or device could block forever.
            if !path.metadata().ok()?.is_file() {
                return None;
            }
            std::fs::File::open(path)
                .ok()?
                .take(MAX_ARTWORK_BYTES + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            (!bytes.is_empty() && bytes.len() as u64 <= MAX_ARTWORK_BYTES).then(|| Arc::from(bytes))
        });
        // Browsers announce the file shortly before writing it: try again on the next poll.
        self.url = if path.is_some() && bytes.is_none() {
            None
        } else {
            url.map(str::to_string)
        };
        if self.bytes != bytes {
            self.bytes = bytes;
            self.revision += 1;
        }
    }
}

/// Decodes a `file://` address. Any other kind returns `None`.
fn local_path(url: &str) -> Option<PathBuf> {
    let path = url.strip_prefix("file://")?;
    let path = path.strip_prefix("localhost").unwrap_or(path).as_bytes();
    if path.first() != Some(&b'/') {
        return None;
    }
    let mut decoded = Vec::with_capacity(path.len());
    let mut at = 0;
    while at < path.len() {
        let escaped = (path[at] == b'%')
            .then(|| path.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        decoded.push(escaped.unwrap_or(path[at]));
        at += if escaped.is_some() { 3 } else { 1 };
    }
    Some(std::ffi::OsString::from_vec(decoded).into())
}

/// Bus name without the MPRIS prefix, for example `vlc` or `firefox.instance_1_42`.
fn app_id(name: &str) -> &str {
    name.strip_prefix(BUS_PREFIX).unwrap_or(name)
}

fn player_names(bus: &Connection) -> zbus::Result<Vec<String>> {
    let mut names: Vec<String> = DBusProxy::new(bus)?
        .list_names()?
        .into_iter()
        .map(|name| name.to_string())
        .filter(|name| name.starts_with(BUS_PREFIX))
        .collect();
    names.sort_unstable();
    Ok(names)
}

fn is_alive(bus: &Connection) -> bool {
    DBusProxy::new(bus).is_ok_and(|proxy| proxy.get_id().is_ok())
}

/// Prefers the player that is playing, then a paused one with a track.
fn pick_active(players: impl Iterator<Item = Player>) -> Option<Player> {
    let mut fallback: Option<Player> = None;
    for player in players {
        match player.snapshot.state {
            MediaPlaybackState::Playing => return Some(player),
            MediaPlaybackState::Paused
                if fallback
                    .as_ref()
                    .is_none_or(|other| other.snapshot.state != MediaPlaybackState::Paused) =>
            {
                fallback = Some(player);
            }
            _ => fallback = fallback.or(Some(player)),
        }
    }
    fallback
}

/// State of one player.
#[derive(Debug)]
struct Player {
    name: String,
    art_url: Option<String>,
    snapshot: MediaMetadataSnapshot,
}

impl Player {
    fn read(bus: &Connection, name: &str) -> Option<Self> {
        let reply = bus
            .call_method(
                Some(name),
                OBJECT_PATH,
                Some(PROPERTIES_INTERFACE),
                "GetAll",
                &PLAYER_INTERFACE,
            )
            .ok()?;
        let properties: HashMap<String, OwnedValue> = reply.body().deserialize().ok()?;
        Some(Self::from_properties(name, properties))
    }

    fn from_properties(name: &str, mut properties: HashMap<String, OwnedValue>) -> Self {
        let state = match properties.get("PlaybackStatus").and_then(|v| text(v)) {
            Some("Playing") => MediaPlaybackState::Playing,
            Some("Paused") => MediaPlaybackState::Paused,
            _ => MediaPlaybackState::Stopped,
        };
        let position = properties.get("Position").and_then(|v| micros(v));
        let metadata: HashMap<String, OwnedValue> = properties
            .remove("Metadata")
            .and_then(|value| value.try_into().ok())
            .unwrap_or_default();
        let field = |key: &str| {
            metadata
                .get(key)
                .and_then(|v| text(v))
                .unwrap_or_default()
                .to_string()
        };
        Self {
            name: name.to_string(),
            art_url: Some(field("mpris:artUrl")).filter(|url| !url.is_empty()),
            snapshot: MediaMetadataSnapshot {
                title: field("xesam:title"),
                artist: field("xesam:artist"),
                album_title: field("xesam:album"),
                album_artist: field("xesam:albumArtist"),
                source_app_id: app_id(name).to_string(),
                state,
                position_sec: position.unwrap_or_default(),
                duration_sec: metadata
                    .get("mpris:length")
                    .and_then(|v| micros(v))
                    .unwrap_or_default(),
                ..Default::default()
            },
        }
    }

    fn send(&self, bus: &Connection, command: MediaTransportCommand) {
        let method = match command {
            MediaTransportCommand::Previous => "Previous",
            MediaTransportCommand::PlayPause => "PlayPause",
            MediaTransportCommand::Next => "Next",
        };
        if let Err(err) = bus.call_method(
            Some(self.name.as_str()),
            OBJECT_PATH,
            Some(PLAYER_INTERFACE),
            method,
            &(),
        ) {
            tracing::debug!(error = %err, method, "the media player rejected a command");
        }
    }
}

/// Text of a string, or the first string of a list (`xesam:artist` is one).
fn text<'a>(value: &'a Value<'_>) -> Option<&'a str> {
    match value {
        Value::Str(text) => Some(text.as_str()),
        Value::Array(list) => list.iter().find_map(text),
        Value::Value(inner) => text(inner),
        _ => None,
    }
}

/// Seconds from a microsecond count. The type is `x`, but some players send others.
fn micros(value: &Value<'_>) -> Option<f64> {
    let micros = match value {
        Value::I64(n) => *n as f64,
        Value::U64(n) => *n as f64,
        Value::I32(n) => f64::from(*n),
        Value::U32(n) => f64::from(*n),
        Value::F64(n) => *n,
        Value::Value(inner) => return self::micros(inner),
        _ => return None,
    };
    (micros.is_finite() && micros > 0.0).then_some(micros / 1e6)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(value: Value<'_>) -> OwnedValue {
        value.try_to_owned().unwrap()
    }

    fn player(name: &str, status: &str) -> Player {
        let metadata = HashMap::from([
            ("xesam:title", Value::from("Track")),
            ("xesam:artist", Value::from(vec!["First", "Second"])),
            ("mpris:length", Value::from(180_000_000_i64)),
            ("mpris:artUrl", Value::from("file:///tmp/a%20b.png")),
        ]);
        Player::from_properties(
            &format!("{BUS_PREFIX}{name}"),
            HashMap::from([
                ("PlaybackStatus".to_string(), owned(Value::from(status))),
                ("Position".to_string(), owned(Value::from(1_500_000_i64))),
                ("Metadata".to_string(), owned(Value::from(metadata))),
            ]),
        )
    }

    #[test]
    fn properties_become_a_snapshot() {
        let player = player("vlc", "Playing");
        assert_eq!(player.art_url.as_deref(), Some("file:///tmp/a%20b.png"));
        let snapshot = player.snapshot;
        assert_eq!(snapshot.title, "Track");
        assert_eq!(snapshot.artist, "First");
        assert_eq!(snapshot.source_app_id, "vlc");
        assert_eq!(snapshot.friendly_source_name(), "VLC");
        assert_eq!(snapshot.state, MediaPlaybackState::Playing);
        assert!((snapshot.position_sec - 1.5).abs() < 1e-9);
        assert!((snapshot.duration_sec - 180.0).abs() < 1e-9);
    }

    #[test]
    fn a_playing_player_wins_over_paused_and_stopped_ones() {
        let pick = |list: Vec<Player>| pick_active(list.into_iter()).map(|p| p.name);
        assert_eq!(pick(Vec::new()), None);
        assert_eq!(
            pick(vec![player("a", "Paused"), player("b", "Playing")]),
            Some(format!("{BUS_PREFIX}b"))
        );
        assert_eq!(
            pick(vec![player("a", "Stopped"), player("b", "Paused")]),
            Some(format!("{BUS_PREFIX}b"))
        );
    }

    #[test]
    fn only_local_artwork_is_read() {
        assert_eq!(
            local_path("file:///tmp/a%20b%2"),
            Some(PathBuf::from("/tmp/a b%2"))
        );
        assert_eq!(local_path("https://example.com/cover.jpg"), None);
        assert_eq!(local_path("file://host/share.png"), None);

        let file = std::env::temp_dir().join(format!("frame-art-{}.png", std::process::id()));
        let url = format!("file://{}", file.display());
        let mut artwork = Artwork::default();
        artwork.update(Some(&url));
        assert_eq!((artwork.bytes.is_none(), artwork.revision), (true, 0));
        std::fs::write(&file, b"image").unwrap();
        artwork.update(Some(&url));
        assert_eq!(artwork.bytes.as_deref(), Some(&b"image"[..]));
        assert_eq!(artwork.revision, 1);
        artwork.update(None);
        assert_eq!((artwork.bytes.is_none(), artwork.revision), (true, 2));
        std::fs::remove_file(&file).unwrap();
    }
}
