//! Scene ambient audio playback (`kind=Sound` objects in `scene.json`).
//!
//! Decodes `.mp3`, `.ogg`/Vorbis, `.wav`, and `.flac` tracks embedded in `.pkg` archives
//! via pure-Rust `rodio` (`symphonia` codecs) and streams them to the default Windows
//! WASAPI output device, pausing cleanly whenever the wallpaper pauses (fullscreen,
//! maximized window, Battery Saver, or lock screen).

use std::io::Cursor;
use std::sync::Arc;
use std::time::Instant;

use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};

/// Wallpaper Engine `playbackmode` for a `kind=Sound` scene object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SoundPlaybackMode {
    /// Loop continuously (`"loop"`).
    #[default]
    Loop,
    /// Play a random track, pause for a random time, repeat (`"random"`).
    Random,
    /// Play once (`"single"`).
    Single,
}

impl SoundPlaybackMode {
    /// Parses a `scene.json` `playbackmode` string (`"loop"`, `"random"`, `"single"`).
    #[must_use]
    pub fn parse_str(raw: Option<&str>) -> Self {
        match raw.unwrap_or("loop").trim().to_ascii_lowercase().as_str() {
            "random" => Self::Random,
            "single" => Self::Single,
            _ => Self::Loop,
        }
    }
}

/// One sound layer's raw encoded audio payloads extracted from a scene `.pkg` or folder.
#[derive(Debug, Clone)]
pub struct SoundLayerSpec {
    /// Human-readable layer name (e.g. `"ChillLofi-Suburbs_1.mp3"`).
    pub name: String,
    /// Raw encoded audio file bytes (`.mp3`, `.ogg`, `.wav`, `.flac`).
    pub tracks: Vec<Vec<u8>>,
    /// Per-layer volume (`0.0..=1.0`).
    pub volume: f32,
    /// Playback repetition mode.
    pub mode: SoundPlaybackMode,
    /// When `true` (`"startsilent": true`), stay silent until explicitly triggered by SceneScript `layer.play()`.
    pub start_silent: bool,
    /// Shortest and longest pause in seconds between plays in [`SoundPlaybackMode::Random`].
    pub delay_range: (f32, f32),
}

/// Picks what a layer plays next, and when.
struct TrackCycle {
    track_count: usize,
    /// Pause between plays in seconds; `(0.0, 0.0)` for looping layers with several tracks.
    delay_range: (f32, f32),
    /// Seconds left before the next play, once the current track has ended.
    wait: Option<f32>,
    rng: u64,
}

impl TrackCycle {
    fn new(track_count: usize, delay_range: (f32, f32), seed: u64) -> Self {
        Self {
            track_count,
            delay_range,
            wait: None,
            rng: seed | 1,
        }
    }

    /// Uniform value in `[0, 1)` (xorshift64*).
    fn random(&mut self) -> f32 {
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        (self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f32 / (1u64 << 24) as f32
    }

    fn pick(&mut self) -> usize {
        ((self.random() * self.track_count as f32) as usize).min(self.track_count - 1)
    }

    /// Advances the pause by `dt` seconds after a track ended. Returns the track to play now.
    fn advance(&mut self, dt: f32) -> Option<usize> {
        let (min, max) = self.delay_range;
        let left = match self.wait {
            Some(left) => left - dt,
            None => min + self.random() * (max - min),
        };
        if left > 0.0 {
            self.wait = Some(left);
            return None;
        }
        self.wait = None;
        Some(self.pick())
    }
}

type Track = Arc<[u8]>;

/// Whether `bytes` is a sound file `rodio` can read.
fn decodes(bytes: &Track, layer: &str) -> bool {
    Decoder::new(Cursor::new(Arc::clone(bytes)))
        .inspect_err(|err| tracing::warn!(layer, error = %err, "skipping scene sound track"))
        .is_ok()
}

fn append_track(player: &Player, bytes: &Track, repeat: bool, layer: &str) -> bool {
    match Decoder::new(Cursor::new(Arc::clone(bytes))) {
        Ok(src) if repeat => player.append(src.repeat_infinite()),
        Ok(src) => player.append(src),
        Err(err) => {
            tracing::warn!(layer, error = %err, "failed to decode scene sound track");
            return false;
        }
    }
    true
}

/// What a script asks of a sound layer (`thisScene.getLayer("Music").play()`).
#[derive(Debug, Clone, PartialEq)]
pub struct SoundCommand {
    /// Name of the sound layer.
    pub layer: String,
    /// What to do with it.
    pub action: SoundAction,
}

/// Action of a [`SoundCommand`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SoundAction {
    /// Starts the layer, or resumes it when paused. A `single` layer plays once more, over what it
    /// is already playing.
    Play,
    /// Holds the layer where it is.
    Pause,
    /// Stops the layer; the next `Play` starts it over.
    Stop,
    /// Sets the volume of the layer (`0.0..=1.0`).
    Volume(f32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayerState {
    Playing,
    Paused,
    Stopped,
}

struct SoundLayer {
    name: String,
    tracks: Vec<Track>,
    volume: f32,
    mode: SoundPlaybackMode,
    delay_range: (f32, f32),
    seed: u64,
    state: LayerState,
    next_track: usize,
    /// One player, or one per overlapping play of a `single` layer.
    players: Vec<Player>,
    /// Set when another track must be queued once the current one ends.
    cycle: Option<TrackCycle>,
}

impl SoundLayer {
    /// Plays the layer from the start.
    fn begin(&mut self, sink: &MixerDeviceSink, master: f32, hold: bool) {
        self.players.retain(|p| !p.empty());
        // Looping one track is gapless; anything that has to choose goes through a cycle.
        self.cycle = match self.mode {
            SoundPlaybackMode::Random => Some(self.delay_range),
            SoundPlaybackMode::Loop if self.tracks.len() > 1 => Some((0.0, 0.0)),
            SoundPlaybackMode::Loop | SoundPlaybackMode::Single => None,
        }
        .map(|delay| TrackCycle::new(self.tracks.len(), delay, self.seed));
        let track = match &mut self.cycle {
            Some(cycle) => cycle.pick(),
            None => self.next_track % self.tracks.len(),
        };
        self.next_track = self.next_track.wrapping_add(1);
        let repeat = self.cycle.is_none() && self.mode == SoundPlaybackMode::Loop;
        let player = Player::connect_new(sink.mixer());
        player.set_volume(self.volume * master);
        if hold {
            player.pause();
        }
        if append_track(&player, &self.tracks[track], repeat, &self.name) {
            self.players.push(player);
            self.state = LayerState::Playing;
        }
    }

    fn halt(&mut self) {
        for player in self.players.drain(..) {
            player.stop();
        }
        self.cycle = None;
        self.state = LayerState::Stopped;
    }

    fn hold(&self, hold: bool) {
        for player in &self.players {
            if hold {
                player.pause();
            } else {
                player.play();
            }
        }
    }

    fn apply_volume(&self, master: f32) {
        for player in &self.players {
            player.set_volume(self.volume * master);
        }
    }
}

/// Manages live playback of all `kind=Sound` layers in an active scene wallpaper.
///
/// Opens an OS audio output sink lazily only when at least one valid track is supplied.
pub struct SceneSoundPlayer {
    // Dropped after `layers`, whose players write to it.
    layers: Vec<SoundLayer>,
    sink: Option<MixerDeviceSink>,
    master_volume: f32,
    paused: bool,
    last_tick: Instant,
}

impl SceneSoundPlayer {
    /// Starts playback for all valid `specs` at `master_volume` (`0.0..=1.0`).
    ///
    /// Returns an empty inert player (zero audio threads) if `specs` is empty or
    /// if the system has no available audio output device.
    #[must_use]
    pub fn start(specs: Vec<SoundLayerSpec>, master_volume: f32, start_paused: bool) -> Self {
        let mut this = Self {
            layers: Vec::new(),
            sink: None,
            master_volume: master_volume.clamp(0.0, 1.0),
            paused: start_paused,
            last_tick: Instant::now(),
        };
        if specs.is_empty() {
            return this;
        }
        let mut sink = match DeviceSinkBuilder::open_default_sink() {
            Ok(sink) => sink,
            Err(err) => {
                tracing::warn!(error = %err, "no audio output device available for scene sound layers");
                return this;
            }
        };
        // Avoid printing rodio's default drop message to stderr on clean Ctrl-C exit.
        sink.log_on_drop(false);

        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        for (idx, spec) in specs.into_iter().enumerate() {
            let mut tracks: Vec<Track> = spec.tracks.into_iter().map(Track::from).collect();
            // A layer that picks among tracks must not lose to one broken track.
            if tracks.len() > 1 {
                tracks.retain(|bytes| decodes(bytes, &spec.name));
            }
            if tracks.is_empty() {
                continue;
            }
            let mut layer = SoundLayer {
                name: spec.name,
                tracks,
                volume: spec.volume.clamp(0.0, 1.0),
                mode: spec.mode,
                delay_range: spec.delay_range,
                seed: seed ^ (idx as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                state: LayerState::Stopped,
                next_track: 0,
                players: Vec::new(),
                cycle: None,
            };
            if !spec.start_silent {
                layer.begin(&sink, this.master_volume, start_paused);
                if layer.players.is_empty() {
                    continue;
                }
            }
            this.layers.push(layer);
        }
        if !this.layers.is_empty() {
            this.sink = Some(sink);
        }
        this
    }

    /// Does what a script asked of a sound layer.
    pub fn run(&mut self, command: &SoundCommand) {
        let Some(sink) = &self.sink else {
            return;
        };
        let Some(layer) = self.layers.iter_mut().find(|l| l.name == command.layer) else {
            return;
        };
        match command.action {
            SoundAction::Play if layer.state == LayerState::Paused => {
                layer.state = LayerState::Playing;
                layer.hold(self.paused);
            }
            // A click sound asked for while nothing can be heard must not come out later.
            SoundAction::Play if layer.mode == SoundPlaybackMode::Single => {
                if !self.paused && self.master_volume > 1e-4 {
                    layer.begin(sink, self.master_volume, false);
                }
            }
            SoundAction::Play => {
                if layer.state == LayerState::Stopped {
                    layer.begin(sink, self.master_volume, self.paused);
                }
            }
            SoundAction::Pause => {
                if layer.state == LayerState::Playing {
                    layer.state = LayerState::Paused;
                    layer.hold(true);
                }
            }
            SoundAction::Stop => layer.halt(),
            SoundAction::Volume(volume) => {
                layer.volume = volume.clamp(0.0, 1.0);
                layer.apply_volume(self.master_volume);
            }
        }
    }

    /// Names of the layers that are playing, for `isPlaying()` in scripts.
    #[must_use]
    pub fn playing_layers(&self) -> Vec<&str> {
        self.layers
            .iter()
            .filter(|layer| {
                layer.state == LayerState::Playing
                    && (layer.cycle.is_some() || layer.players.iter().any(|p| !p.empty()))
            })
            .map(|layer| layer.name.as_str())
            .collect()
    }

    /// Starts the next track of `random` layers, and of looping layers with several tracks, once the
    /// current one has ended. Call it regularly; time spent paused does not count.
    pub fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;
        if self.paused {
            return;
        }
        for layer in &mut self.layers {
            if layer.state == LayerState::Playing
                && let Some(cycle) = &mut layer.cycle
                && let Some(player) = layer.players.first()
                && player.empty()
                && let Some(track) = cycle.advance(dt)
            {
                append_track(player, &layer.tracks[track], false, &layer.name);
            }
        }
    }

    /// Number of actively playing/ready scene sound layers (ambient + triggerable).
    #[must_use]
    pub const fn active_layer_count(&self) -> usize {
        self.layers.len()
    }

    /// Pauses or resumes all scene sound layers cleanly (no-op if state is unchanged).
    pub fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        if !paused {
            // The paused loop does not call `tick`: without this the whole pause would be
            // taken off the wait before the next random track.
            self.last_tick = Instant::now();
        }
        for layer in &self.layers {
            // Layers that a script paused stay paused.
            if layer.state == LayerState::Playing {
                layer.hold(paused);
            }
        }
    }

    /// Updates master output volume (`0.0..=1.0`) across all sound layers.
    pub fn set_master_volume(&mut self, volume: f32) {
        self.master_volume = volume.clamp(0.0, 1.0);
        for layer in &self.layers {
            layer.apply_volume(self.master_volume);
        }
    }

    /// Stops all sound layers immediately.
    pub fn stop(&mut self) {
        for layer in &mut self.layers {
            layer.halt();
        }
        self.layers.clear();
        self.sink = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_wav_bytes(samples: u32) -> Vec<u8> {
        let data_len = samples * 2;
        let riff_len = 36 + data_len;
        let mut out = Vec::with_capacity((44 + data_len) as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&44100u32.to_le_bytes()); // sample rate
        out.extend_from_slice(&(44100u32 * 2).to_le_bytes()); // byte rate
        out.extend_from_slice(&2u16.to_le_bytes()); // block align
        out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.resize((44 + data_len) as usize, 0);
        out
    }

    #[test]
    fn decodes_synthetic_wav_and_handles_pause_volume_lifecycle() {
        let wav = build_minimal_wav_bytes(4410);
        let decoded = Decoder::new(Cursor::new(wav.clone()));
        assert!(decoded.is_ok(), "minimal PCM WAV should decode cleanly");

        let spec = SoundLayerSpec {
            name: "test-ambient.wav".into(),
            tracks: vec![wav.clone()],
            volume: 0.5,
            mode: SoundPlaybackMode::Loop,
            start_silent: false,
            delay_range: (1.0, 5.0),
        };
        let sfx = SoundLayerSpec {
            name: "jump".into(),
            tracks: vec![wav],
            volume: 1.0,
            mode: SoundPlaybackMode::Single,
            start_silent: true,
            delay_range: (1.0, 5.0),
        };
        let mut player = SceneSoundPlayer::start(vec![spec, sfx], 0.0, true);
        player.set_master_volume(0.25);
        player.set_paused(false);
        player.run(&SoundCommand {
            layer: "jump".into(),
            action: SoundAction::Play,
        });
        player.set_paused(true);
        player.stop();
        assert_eq!(player.active_layer_count(), 0);
    }

    #[test]
    fn scripts_choose_which_music_layer_plays() {
        let music = |name: &str, start_silent| SoundLayerSpec {
            name: name.into(),
            tracks: vec![build_minimal_wav_bytes(44100)],
            volume: 1.0,
            mode: SoundPlaybackMode::Loop,
            start_silent,
            delay_range: (1.0, 5.0),
        };
        let mut player =
            SceneSoundPlayer::start(vec![music("a", false), music("b", true)], 0.0, false);
        if player.active_layer_count() == 0 {
            return; // No sound output on this machine.
        }
        let mut run = |layer: &str, action| {
            player.run(&SoundCommand {
                layer: layer.into(),
                action,
            });
            player.playing_layers().join(",")
        };
        assert_eq!(run("a", SoundAction::Play), "a");
        assert_eq!(run("b", SoundAction::Play), "a,b");
        assert_eq!(run("a", SoundAction::Stop), "b");
        assert_eq!(run("b", SoundAction::Pause), "");
        assert_eq!(run("b", SoundAction::Play), "b");
        assert_eq!(run("a", SoundAction::Play), "a,b");
        run("a", SoundAction::Pause);
        player.set_paused(true);
        player.set_paused(false);
        assert_eq!(player.playing_layers(), ["b"]);
    }

    #[test]
    fn random_layers_wait_between_plays_and_use_every_track() {
        let mut cycle = TrackCycle::new(3, (13.0, 40.0), 7);
        let mut played = [0usize; 3];
        let (mut elapsed, mut last) = (0.0f32, 0.0f32);
        while played.iter().sum::<usize>() < 60 {
            elapsed += 0.1;
            if let Some(track) = cycle.advance(0.1) {
                played[track] += 1;
                let pause = elapsed - last;
                assert!((12.9..=40.3).contains(&pause), "pause of {pause}s");
                last = elapsed;
            }
        }
        assert!(played.iter().all(|n| *n > 5), "{played:?}");
    }

    #[test]
    fn time_spent_paused_is_not_counted_against_the_next_track() {
        let mut player = SceneSoundPlayer::start(Vec::new(), 0.0, true);
        player.last_tick -= std::time::Duration::from_secs(60);
        player.set_paused(false);
        assert!(player.last_tick.elapsed().as_secs() < 1);
    }

    #[test]
    fn looping_layers_with_several_tracks_never_pause() {
        let mut cycle = TrackCycle::new(2, (0.0, 0.0), 3);
        assert!((0..50).all(|_| cycle.advance(0.0).is_some()));
    }
}
