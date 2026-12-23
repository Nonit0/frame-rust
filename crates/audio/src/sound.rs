//! Scene ambient audio playback (`kind=Sound` objects in `scene.json`).
//!
//! Decodes `.mp3`, `.ogg`/Vorbis, `.wav`, and `.flac` tracks embedded in `.pkg` archives
//! via pure-Rust `rodio` (`symphonia` codecs) and streams them to the default Windows
//! WASAPI output device, pausing cleanly whenever the wallpaper pauses (fullscreen,
//! maximized window, Battery Saver, or lock screen).

use std::collections::HashMap;
use std::io::Cursor;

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

struct ActiveSoundLayer {
    player: Player,
    base_volume: f32,
    /// Set when another track must be queued once the current one ends.
    cycle: Option<TrackCycle>,
}

/// Picks what a layer plays next, and when.
struct TrackCycle {
    tracks: Vec<Vec<u8>>,
    /// Pause between plays in seconds; `(0.0, 0.0)` for looping layers with several tracks.
    delay_range: (f32, f32),
    /// Seconds left before the next play, once the current track has ended.
    wait: Option<f32>,
    rng: u64,
}

impl TrackCycle {
    fn new(tracks: Vec<Vec<u8>>, delay_range: (f32, f32), seed: u64) -> Self {
        Self {
            tracks,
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
        ((self.random() * self.tracks.len() as f32) as usize).min(self.tracks.len() - 1)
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

/// Whether `bytes` is a sound file `rodio` can read.
fn decodes(bytes: &[u8], layer: &str) -> bool {
    Decoder::new(Cursor::new(bytes.to_vec()))
        .inspect_err(|err| tracing::warn!(layer, error = %err, "skipping scene sound track"))
        .is_ok()
}

fn append_track(player: &Player, bytes: &[u8], repeat: bool, layer: &str) -> bool {
    match Decoder::new(Cursor::new(bytes.to_vec())) {
        Ok(src) if repeat => player.append(src.repeat_infinite()),
        Ok(src) => player.append(src),
        Err(err) => {
            tracing::warn!(layer, error = %err, "failed to decode scene sound track");
            return false;
        }
    }
    true
}

struct TriggerableSoundLayer {
    tracks: Vec<Vec<u8>>,
    base_volume: f32,
    next_track: usize,
}

/// Manages live playback of all `kind=Sound` layers in an active scene wallpaper.
///
/// Opens an OS audio output sink lazily only when at least one valid track is supplied.
pub struct SceneSoundPlayer {
    // Keep `_sink` alive for the lifetime of `layers` (dropping `_sink` stops output).
    _sink: Option<MixerDeviceSink>,
    layers: Vec<ActiveSoundLayer>,
    triggerable: HashMap<String, TriggerableSoundLayer>,
    one_shots: Vec<(Player, f32)>,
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
        let master = master_volume.clamp(0.0, 1.0);
        if specs.is_empty() {
            return Self {
                _sink: None,
                layers: Vec::new(),
                triggerable: HashMap::new(),
                one_shots: Vec::new(),
                master_volume: master,
                paused: start_paused,
                last_tick: Instant::now(),
            };
        }

        let mut sink_handle = match DeviceSinkBuilder::open_default_sink() {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(error = %err, "no audio output device available for scene sound layers");
                return Self {
                    _sink: None,
                    layers: Vec::new(),
                    triggerable: HashMap::new(),
                    one_shots: Vec::new(),
                    master_volume: master,
                    paused: start_paused,
                    last_tick: Instant::now(),
                };
            }
        };
        // Avoid printing rodio's default drop message to stderr on clean Ctrl-C exit.
        sink_handle.log_on_drop(false);

        let mut layers = Vec::new();
        let mut triggerable = HashMap::new();
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        for (idx, mut spec) in specs.into_iter().enumerate() {
            // A layer that picks among tracks must not lose to one broken track.
            if spec.tracks.len() > 1 {
                spec.tracks.retain(|bytes| decodes(bytes, &spec.name));
            }
            if spec.tracks.is_empty() {
                continue;
            }
            let base_volume = spec.volume.clamp(0.0, 1.0);
            if spec.start_silent {
                triggerable.insert(
                    spec.name,
                    TriggerableSoundLayer {
                        tracks: spec.tracks,
                        base_volume,
                        next_track: 0,
                    },
                );
                continue;
            }

            let player = Player::connect_new(sink_handle.mixer());
            player.set_volume(base_volume * master);
            if start_paused {
                player.pause();
            }

            // Looping one track is gapless; anything that has to choose goes through a cycle.
            let mut cycle = match spec.mode {
                SoundPlaybackMode::Random => Some(spec.delay_range),
                SoundPlaybackMode::Loop if spec.tracks.len() > 1 => Some((0.0, 0.0)),
                SoundPlaybackMode::Loop | SoundPlaybackMode::Single => None,
            }
            .map(|delay| {
                let layer_seed = (idx as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                TrackCycle::new(spec.tracks.clone(), delay, seed ^ layer_seed)
            });
            let first = cycle.as_mut().map_or(0, TrackCycle::pick);
            let repeat = cycle.is_none() && matches!(spec.mode, SoundPlaybackMode::Loop);

            if append_track(&player, &spec.tracks[first], repeat, &spec.name) {
                layers.push(ActiveSoundLayer {
                    player,
                    base_volume,
                    cycle,
                });
                triggerable.insert(
                    spec.name,
                    TriggerableSoundLayer {
                        tracks: spec.tracks,
                        base_volume,
                        next_track: 0,
                    },
                );
            }
        }

        if layers.is_empty() && triggerable.is_empty() {
            return Self {
                _sink: None,
                layers,
                triggerable,
                one_shots: Vec::new(),
                master_volume: master,
                paused: start_paused,
                last_tick: Instant::now(),
            };
        }

        Self {
            _sink: Some(sink_handle),
            layers,
            triggerable,
            one_shots: Vec::new(),
            master_volume: master,
            paused: start_paused,
            last_tick: Instant::now(),
        }
    }

    /// Plays a one-shot instance of a named `kind=Sound` layer (triggered by SceneScript `layer.play()`).
    pub fn trigger_layer(&mut self, name: &str) {
        if self.paused || self.master_volume <= 1e-4 {
            return;
        }
        let Some(ref sink) = self._sink else {
            return;
        };
        self.one_shots.retain(|(p, _)| !p.empty());
        let Some(entry) = self.triggerable.get_mut(name) else {
            return;
        };
        if entry.tracks.is_empty() {
            return;
        }
        let idx = entry.next_track % entry.tracks.len();
        entry.next_track = entry.next_track.wrapping_add(1);
        let bytes = entry.tracks[idx].clone();
        match Decoder::new(Cursor::new(bytes)) {
            Ok(src) => {
                let player = Player::connect_new(sink.mixer());
                player.set_volume(entry.base_volume * self.master_volume);
                player.append(src);
                self.one_shots.push((player, entry.base_volume));
            }
            Err(err) => {
                tracing::warn!(layer = %name, error = %err, "failed to decode triggered sound effect");
            }
        }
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
            if let Some(cycle) = &mut layer.cycle
                && layer.player.empty()
                && let Some(track) = cycle.advance(dt)
            {
                append_track(&layer.player, &cycle.tracks[track], false, "");
            }
        }
    }

    /// Number of actively playing/ready scene sound layers (ambient + triggerable).
    #[must_use]
    pub fn active_layer_count(&self) -> usize {
        self.layers.len() + self.triggerable.len().saturating_sub(self.layers.len())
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
            if paused {
                layer.player.pause();
            } else {
                layer.player.play();
            }
        }
        for (p, _) in &self.one_shots {
            if paused {
                p.pause();
            } else {
                p.play();
            }
        }
    }

    /// Updates master output volume (`0.0..=1.0`) across all sound layers.
    pub fn set_master_volume(&mut self, volume: f32) {
        self.master_volume = volume.clamp(0.0, 1.0);
        for layer in &self.layers {
            layer
                .player
                .set_volume(layer.base_volume * self.master_volume);
        }
        for (p, base_vol) in &self.one_shots {
            p.set_volume(*base_vol * self.master_volume);
        }
    }

    /// Stops all sound layers immediately.
    pub fn stop(&mut self) {
        for layer in &self.layers {
            layer.player.stop();
        }
        for (p, _) in &self.one_shots {
            p.stop();
        }
        self.layers.clear();
        self.one_shots.clear();
        self.triggerable.clear();
        self._sink = None;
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
        player.trigger_layer("jump");
        player.set_paused(true);
        player.stop();
        assert_eq!(player.active_layer_count(), 0);
    }

    #[test]
    fn random_layers_wait_between_plays_and_use_every_track() {
        let mut cycle = TrackCycle::new(vec![vec![0], vec![1], vec![2]], (13.0, 40.0), 7);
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
        let mut cycle = TrackCycle::new(vec![vec![0], vec![1]], (0.0, 0.0), 3);
        assert!((0..50).all(|_| cycle.advance(0.0).is_some()));
    }
}
