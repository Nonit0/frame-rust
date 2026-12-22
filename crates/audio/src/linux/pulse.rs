//! Loopback capture and other-app detection over the PulseAudio protocol.
//!
//! PipeWire desktops serve the same protocol, so one client covers both. The protocol crate is
//! pure Rust; nothing is linked or loaded.

use std::ffi::{CStr, CString};
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pulseaudio::protocol::{
    self, AuthParams, AuthReply, ChannelMap, Command, CommandReply, CreateRecordStreamReply, Prop,
    Props, ProtocolError, RecordStreamParams, SampleFormat, SampleSpec, SetClientNameReply,
    SinkInputInfo, SinkInputInfoList, stream::BufferAttr,
};

use super::{Signal, Worker};
use crate::fft::{AudioSpectrumSnapshot, SpectrumAnalyzer};

/// Monitor of whatever output is the default, resolved by the server.
const DEFAULT_MONITOR: &CStr = c"@DEFAULT_MONITOR@";
const SAMPLE_RATE: u32 = 48_000;
/// Bytes of one stereo `f32` frame.
const FRAME_BYTES: usize = 8;
/// Bytes the server sends at a time: 1/60 s.
const FRAGMENT_BYTES: u32 = SAMPLE_RATE / 60 * FRAME_BYTES as u32;
/// Largest data block accepted from the server.
const MAX_BLOCK_BYTES: usize = 1 << 20;
/// Longest wait for data before the spectrum decays and stop requests are checked.
const READ_TIMEOUT: Duration = Duration::from_millis(100);
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const SESSION_POLL: Duration = Duration::from_millis(750);

/// A connection used by one thread, one request at a time.
struct Connection {
    socket: BufReader<UnixStream>,
    version: u16,
    sequence: u32,
}

impl Connection {
    fn open() -> Result<Self, ProtocolError> {
        let path = pulseaudio::socket_path_from_env().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no PulseAudio or PipeWire socket")
        })?;
        let socket = UnixStream::connect(path)?;
        socket.set_read_timeout(Some(REPLY_TIMEOUT))?;
        socket.set_write_timeout(Some(REPLY_TIMEOUT))?;
        let mut connection = Self {
            socket: BufReader::new(socket),
            version: protocol::MAX_VERSION,
            sequence: 0,
        };
        let cookie = pulseaudio::cookie_path_from_env()
            .and_then(|path| std::fs::read(path).ok())
            .unwrap_or_default();
        let reply: AuthReply = connection.request(&Command::Auth(AuthParams {
            version: protocol::MAX_VERSION,
            supports_shm: false,
            supports_memfd: false,
            cookie,
        }))?;
        connection.version = reply.version.min(protocol::MAX_VERSION);
        let mut props = Props::new();
        props.set(Prop::ApplicationName, c"frame-rust");
        if let Ok(pid) = CString::new(std::process::id().to_string()) {
            props.set(Prop::ApplicationProcessId, pid);
        }
        let _: SetClientNameReply = connection.request(&Command::SetClientName(props))?;
        Ok(connection)
    }

    fn request<R: CommandReply>(&mut self, command: &Command) -> Result<R, ProtocolError> {
        self.sequence = self.sequence.wrapping_add(1);
        protocol::write_command_message(
            self.socket.get_mut(),
            self.sequence,
            command,
            self.version,
        )?;
        Ok(protocol::read_reply_message(&mut self.socket, self.version)?.1)
    }

    /// Reads the next block of samples into `block`. `false` means nothing arrived in time.
    fn read_block(&mut self, block: &mut Vec<u8>) -> Result<bool, ProtocolError> {
        // Waiting on the buffer consumes nothing, so a timeout here never splits a message.
        match self.socket.fill_buf() {
            Ok([]) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(false);
            }
            Err(err) => return Err(err.into()),
        }
        let descriptor = protocol::read_descriptor(&mut self.socket)?;
        let length = descriptor.length as usize;
        if length > MAX_BLOCK_BYTES {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        block.resize(length, 0);
        self.socket.read_exact(block)?;
        // Control messages use channel -1. Reconnect when the stream was closed, skip the rest.
        if descriptor.channel == u32::MAX {
            let message = Command::read_tag_prefixed(&mut block.as_slice(), self.version);
            block.clear();
            if let Ok((_, Command::RecordStreamKilled(_))) = message {
                return Err(io::Error::from(io::ErrorKind::ConnectionReset).into());
            }
        }
        Ok(true)
    }
}

/// Captures what the default output plays and turns it into a spectrum.
///
/// Named after its Windows counterpart.
#[derive(Debug)]
pub struct WasapiLoopbackCapture {
    worker: Worker,
    spectrum: Arc<Mutex<AudioSpectrumSnapshot>>,
}

impl WasapiLoopbackCapture {
    /// Starts the capture thread. Without a sound server the spectrum stays silent and the
    /// thread keeps trying to connect.
    #[must_use]
    pub fn start() -> Self {
        let spectrum = Arc::new(Mutex::new(AudioSpectrumSnapshot::SILENT));
        let shared = Arc::clone(&spectrum);
        let worker = Worker::spawn("frame-loopback", move |signal| {
            let mut warned = false;
            while !signal.get().stop {
                if !signal.get().paused {
                    let result = capture(signal, &shared);
                    store(&shared, AudioSpectrumSnapshot::SILENT);
                    match result {
                        Ok(()) => warned = false,
                        Err(err) if !warned => {
                            warned = true;
                            tracing::warn!(error = %err, "audio capture stopped; retrying");
                        }
                        Err(_) => {}
                    }
                }
                signal.wait(RECONNECT_DELAY);
            }
        });
        Self { worker, spectrum }
    }

    /// Pauses or resumes the capture. While paused there is no stream on the server.
    pub fn set_paused(&self, paused: bool) {
        if self.worker.signal.get().paused != paused {
            self.worker.signal.update(|control| {
                control.paused = paused;
                control.wake = true;
            });
        }
    }

    /// Returns the most recent spectrum.
    #[must_use]
    pub fn snapshot(&self) -> AudioSpectrumSnapshot {
        *self.spectrum.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops the capture thread.
    pub fn stop(&mut self) {
        self.worker.stop();
    }
}

fn store(shared: &Mutex<AudioSpectrumSnapshot>, snapshot: AudioSpectrumSnapshot) {
    *shared.lock().unwrap_or_else(PoisonError::into_inner) = snapshot;
}

/// Records until the thread is paused or stopped.
fn capture(signal: &Signal, shared: &Mutex<AudioSpectrumSnapshot>) -> Result<(), ProtocolError> {
    let mut connection = Connection::open()?;
    let mut props = Props::new();
    props.set(Prop::MediaName, c"Wallpaper audio visualizer");
    let _: CreateRecordStreamReply =
        connection.request(&Command::CreateRecordStream(RecordStreamParams {
            sample_spec: SampleSpec {
                format: SampleFormat::Float32Le,
                channels: 2,
                sample_rate: SAMPLE_RATE,
            },
            channel_map: ChannelMap::stereo(),
            source_name: Some(DEFAULT_MONITOR.to_owned()),
            buffer_attr: BufferAttr {
                fragment_size: FRAGMENT_BYTES,
                ..Default::default()
            },
            props,
            ..Default::default()
        }))?;
    connection
        .socket
        .get_ref()
        .set_read_timeout(Some(READ_TIMEOUT))?;

    let mut analyzer = SpectrumAnalyzer::new(SAMPLE_RATE);
    let mut block = Vec::new();
    let mut samples = Vec::new();
    loop {
        let control = signal.get();
        if control.stop || control.paused {
            return Ok(());
        }
        if !connection.read_block(&mut block)? {
            store(shared, analyzer.decay_silence());
        } else if !block.is_empty() {
            samples.clear();
            samples.extend(
                block
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| f32::from_le_bytes(*bytes)),
            );
            analyzer.push_stereo(&samples);
            store(shared, analyzer.compute_snapshot());
        }
    }
}

/// Detects sound from other applications.
#[derive(Debug)]
pub struct OtherAudioMonitor {
    worker: Worker,
    playing: Arc<AtomicBool>,
}

impl OtherAudioMonitor {
    /// Starts polling the playback streams of the sound server.
    #[must_use]
    pub fn start() -> Self {
        Self::start_ignoring(Vec::new())
    }

    /// Like [`Self::start`], but streams of the `ignored` executables do not count.
    #[must_use]
    pub fn start_ignoring(ignored: Vec<String>) -> Self {
        let playing = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&playing);
        let worker = Worker::spawn("frame-other-audio", move |signal| {
            let own = std::env::current_exe()
                .ok()
                .and_then(|path| Some(path.file_name()?.to_str()?.to_string()));
            let ignored: Vec<String> = ignored.into_iter().chain(own).collect();
            let mut connection = None;
            while !signal.get().stop {
                let streams = match connection.as_mut() {
                    Some(connection) => list_streams(connection),
                    None => Connection::open().and_then(|new| list_streams(connection.insert(new))),
                };
                let active = match streams {
                    Ok(streams) => streams.iter().any(|stream| is_other_app(stream, &ignored)),
                    Err(_) => {
                        connection = None;
                        false
                    }
                };
                shared.store(active, Ordering::Release);
                signal.wait(if connection.is_some() {
                    SESSION_POLL
                } else {
                    RECONNECT_DELAY
                });
            }
        });
        Self { worker, playing }
    }

    /// Whether another application is playing sound.
    #[must_use]
    pub fn is_other_app_playing(&self) -> bool {
        self.playing.load(Ordering::Acquire)
    }

    /// Stops the background thread.
    pub fn stop(&mut self) {
        self.worker.stop();
    }
}

fn list_streams(connection: &mut Connection) -> Result<SinkInputInfoList, ProtocolError> {
    connection.request(&Command::GetSinkInputInfoList)
}

/// Whether `stream` is audible sound of a program that is neither this one nor in `ignored`.
fn is_other_app(stream: &SinkInputInfo, ignored: &[String]) -> bool {
    let prop = |prop| {
        stream
            .props
            .get(prop)
            .map(|value| String::from_utf8_lossy(value.strip_suffix(&[0]).unwrap_or(value)))
            .unwrap_or_default()
    };
    if stream.corked || stream.muted {
        return false;
    }
    // Notification sounds are too short to react to.
    if prop(Prop::MediaRole) == "event" {
        return false;
    }
    let binary = prop(Prop::ApplicationProcessBinary);
    let pid = prop(Prop::ApplicationProcessId);
    pid != std::process::id().to_string()
        && !ignored
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&binary))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(binary: &CStr, pid: &str) -> SinkInputInfo {
        let mut props = Props::new();
        props.set(Prop::ApplicationProcessBinary, binary);
        props.set(Prop::ApplicationProcessId, CString::new(pid).unwrap());
        SinkInputInfo {
            props,
            ..Default::default()
        }
    }

    #[test]
    fn only_audible_streams_of_other_programs_count() {
        let ignored = vec!["frame-tools".to_string()];
        assert!(is_other_app(&stream(c"firefox", "1"), &ignored));
        assert!(!is_other_app(&stream(c"Frame-Tools", "1"), &ignored));
        let own = std::process::id().to_string();
        assert!(!is_other_app(&stream(c"firefox", &own), &ignored));

        let mut corked = stream(c"firefox", "1");
        corked.corked = true;
        assert!(!is_other_app(&corked, &ignored));
        let mut muted = stream(c"firefox", "1");
        muted.muted = true;
        assert!(!is_other_app(&muted, &ignored));
        let mut event = stream(c"cinnamon", "1");
        event.props.set(Prop::MediaRole, c"event");
        assert!(!is_other_app(&event, &ignored));
    }

    #[test]
    fn capture_starts_and_stops_with_or_without_a_sound_server() {
        let mut capture = WasapiLoopbackCapture::start();
        capture.set_paused(true);
        assert!(capture.snapshot().peak.is_finite());
        capture.stop();
        assert!(capture.snapshot().is_silent());
    }
}
